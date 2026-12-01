use std::{ops::Range, sync::Arc};

use image::{GrayImage, Luma, RgbImage, imageops};
use rust_protocol::{OcrLanguagePolicy, OcrLine};

use super::{
    CancellationToken, ModelFamily, OcrError, PpOcrAdapter, confidence_milli, is_latin_family,
    preferred_model_families, words_with_spans,
};

impl PpOcrAdapter {
    pub(super) fn reread_emphatic_case(
        &self,
        rgb: &RgbImage,
        policy: &OcrLanguagePolicy,
        lines: &mut [OcrLine],
        cancellation: &CancellationToken,
    ) -> Result<(), OcrError> {
        if let OcrLanguagePolicy::Prefer(languages) = policy
            && !preferred_model_families(languages)
                .iter()
                .any(|(_, f)| is_latin_family(*f))
        {
            return Ok(());
        }
        let mut attempts = 0;
        for line in lines {
            if cancellation.is_cancelled() {
                return Err(OcrError::Cancelled);
            }
            if line.ocr_readings_disagree {
                continue;
            }
            let Some(span) = nominated_word(&line.text) else {
                continue;
            };
            let token = &line.text[span.clone()];
            let Some(patch) = native_word(rgb, line, token) else {
                continue;
            };
            // Detect the isolated native word once. Both recognizers receive the
            // same pixels, without their neighbours or the full-page batch.
            attempts += 1;
            let expected = token.to_ascii_uppercase();
            match self.verify_latin_token(&patch, &expected, cancellation) {
                Ok(Some(confidence)) => {
                    line.text.replace_range(span, &expected);
                    line.confidence_milli = line.confidence_milli.min(confidence);
                }
                Err(OcrError::Cancelled) => return Err(OcrError::Cancelled),
                Ok(None) | Err(_) => {}
            }
            if attempts == 2 {
                break;
            }
        }
        Ok(())
    }

    pub(super) fn verify_latin_token(
        &self,
        patch: &RgbImage,
        expected: &str,
        cancellation: &CancellationToken,
    ) -> Result<Option<u16>, OcrError> {
        Ok(self
            .read_confirmed_latin_token(patch, cancellation)?
            .filter(|(text, _)| text == expected)
            .map(|(_, confidence)| confidence))
    }

    pub(super) fn read_confirmed_latin_token(
        &self,
        patch: &RgbImage,
        cancellation: &CancellationToken,
    ) -> Result<Option<(String, u16)>, OcrError> {
        let crops = self.detect_lines(patch, cancellation)?;
        let [crop] = crops.as_slice() else {
            return Ok(None);
        };
        self.read_latin_agreement(Arc::clone(&crop.image), cancellation)
    }

    pub(super) fn read_latin_agreement(
        &self,
        image: Arc<RgbImage>,
        cancellation: &CancellationToken,
    ) -> Result<Option<(String, u16)>, OcrError> {
        let mut agreed = None;
        let mut certainty = 1000;
        for family in [ModelFamily::English, ModelFamily::Latin] {
            if cancellation.is_cancelled() {
                return Err(OcrError::Cancelled);
            }
            let reading = self.read_images(family, vec![Arc::clone(&image)], cancellation)?;
            let [(text, score)] = reading.as_slice() else {
                return Ok(None);
            };
            let score = confidence_milli(Some(*score));
            if score < 980 || agreed.as_ref().is_some_and(|earlier| earlier != text) {
                return Ok(None);
            }
            agreed.get_or_insert_with(|| text.clone());
            certainty = certainty.min(score);
        }
        Ok(agreed.map(|text| (text, certainty)))
    }
}

fn nominated_word(text: &str) -> Option<Range<usize>> {
    if !text.is_ascii()
        || text.contains(['/', '\\', '`', '"', '\'', '{', '}', '[', ']', '=', '<', '>'])
    {
        return None;
    }
    let mut candidate = None;
    let mut prose_words = 0;
    for (span, token) in words_with_spans(text) {
        if token.len() >= 2 && token.bytes().all(|b| b.is_ascii_lowercase()) {
            prose_words += 1;
        }
        let Some(body) = token.strip_suffix('!') else {
            continue;
        };
        let Some(i) = body.find('i') else { continue };
        if !(5..=16).contains(&body.len())
            || i < 2
            || i + 2 >= body.len()
            || !body[..i]
                .bytes()
                .chain(body[i + 1..].bytes())
                .all(|b| b.is_ascii_uppercase())
        {
            continue;
        }
        if candidate.is_some()
            || text
                .split_whitespace()
                .filter(|w| w.eq_ignore_ascii_case(token))
                .count()
                != 1
        {
            return None;
        }
        candidate = Some(span);
    }
    candidate.filter(|_| prose_words >= 2)
}

fn native_word(rgb: &RgbImage, line: &OcrLine, token: &str) -> Option<RgbImage> {
    let b = line.bounds;
    let x = u32::try_from(b.x).ok()?;
    let y = u32::try_from(b.y).ok()?;
    let right = x.checked_add(b.width)?;
    let bottom = y.checked_add(b.height)?;
    let points = line.quad?.points.map(|p| (p.x, p.y));
    if !(8..=32).contains(&b.height)
        || !(30..=1024).contains(&b.width)
        || right > rgb.width()
        || bottom > rgb.height()
        || points
            != [
                (b.x, b.y),
                (right as i32, b.y),
                (right as i32, bottom as i32),
                (b.x, bottom as i32),
            ]
    {
        return None;
    }
    let row = imageops::crop_imm(rgb, x, y, b.width, b.height).to_image();
    let word = word_interval(&row, token)?;
    let word_width = word.end - word.start;
    let ink = imageops::crop_imm(&row, word.start, 0, word_width, b.height);
    let mut patch = RgbImage::from_pixel(word_width + 52, b.height + 32, *row.get_pixel(0, 0));
    imageops::replace(&mut patch, &*ink, 26, 16);
    Some(patch)
}

pub(super) fn runs(span: Range<u32>, mut marked: impl FnMut(u32) -> bool) -> Vec<Range<u32>> {
    let mut groups = Vec::new();
    let mut pixels = span.peekable();
    while let Some(x) = pixels.next() {
        if marked(x) {
            let mut end = x + 1;
            while pixels.next_if(|&p| marked(p)).is_some() {
                end += 1;
            }
            groups.push(x..end);
        }
    }
    groups
}

fn word_interval(image: &RgbImage, token: &str) -> Option<Range<u32>> {
    let (w, h) = image.dimensions();
    let paper = image.get_pixel(0, 0);
    let contrast = GrayImage::from_fn(w, h, |x, y| {
        Luma([image
            .get_pixel(x, y)
            .0
            .into_iter()
            .zip(paper.0)
            .map(|(a, b)| a.abs_diff(b))
            .max()
            .unwrap_or(0)])
    });
    let columns: Vec<_> = (0..w)
        .map(|x| (0..h).map(|y| contrast[(x, y)][0]).max().unwrap_or(0))
        .collect();
    if [0, h - 1]
        .iter()
        .any(|&y| (0..w).filter(|&x| contrast[(x, y)][0] > 20).count() > w as usize / 8)
    {
        return None;
    }
    let rows = runs(0..h, |y| (0..w).any(|x| contrast[(x, y)][0] >= 64));
    let height = rows.last()?.end - rows.first()?.start;
    let gap = height.div_ceil(4).max(3);
    let intervals = |threshold: u8| {
        let groups = runs(0..w, |x| columns[x as usize] >= threshold);
        let Some(first) = groups.first() else {
            return Vec::new();
        };
        let mut start = first.start.saturating_sub(gap);
        let mut end = first.end;
        let mut words = Vec::new();
        for group in &groups[1..] {
            if group.start - end >= gap {
                let cut = end + (group.start - end) / 2;
                words.push(start..cut);
                start = cut;
            }
            end = group.end;
        }
        words.push(start..(end + gap).min(w));
        words
    };
    let solid_words = intervals(64);
    let mut found = None;
    for word in intervals(32) {
        if !solid_words
            .iter()
            .any(|s| s.start.abs_diff(word.start) <= 1 && s.end.abs_diff(word.end) <= 1)
        {
            continue;
        }
        let signature = |threshold| {
            let glyphs = runs(word.clone(), |x| columns[x as usize] >= threshold);
            if glyphs.len() != token.len() {
                return None;
            }
            let mut caps = None;
            let mut stem = None;
            for (letter, glyph) in token.bytes().zip(glyphs).take(token.len() - 1) {
                let rows = runs(0..h, |y| {
                    glyph.clone().any(|x| contrast[(x, y)][0] >= threshold)
                });
                let (top, bottom) = (rows.first()?.start, rows.last()?.end);
                if bottom - top < 6 {
                    return None;
                }
                let (cap, base) = *caps.get_or_insert((top, bottom));
                if top.abs_diff(cap) > 1 || bottom.abs_diff(base) > 1 {
                    return None;
                }
                if letter == b'i' {
                    if glyph.end - glyph.start > (bottom - top).div_ceil(4) {
                        return None;
                    }
                    // Offset pieces of a dot and stem can occupy every row in
                    // projection. Require a single physically unbroken column.
                    let continuous = glyph
                        .clone()
                        .any(|x| (top..bottom).all(|y| contrast[(x, y)][0] >= threshold));
                    stem = Some((glyph, continuous));
                }
            }
            stem
        };
        let (Some((a, continuous)), Some((b, solid))) = (signature(110), signature(140)) else {
            continue;
        };
        if a.start.abs_diff(b.start) > 1 || a.end.abs_diff(b.end) > 1 || found.is_some() {
            return None;
        }
        // Count dotted lookalikes too: another uppercase token on this line
        // cannot supply pixel evidence for an intentionally dotted i.
        found = Some((word, continuous && solid));
    }
    found.and_then(|(range, unbroken)| unbroken.then_some(range))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;

    #[test]
    fn the_review_stem_and_its_real_dotted_control_have_different_evidence() {
        // Native review word, reduced to horizontal glyph spans at contrast 140;
        // the surrounding screen and its user's content are not fixture assets.
        let mut word = RgbImage::from_pixel(67, 15, Rgb([251; 3]));
        for (x1, x2) in [
            (2, 10),
            (12, 22),
            (23, 31),
            (32, 39),
            (40, 42),
            (43, 51),
            (53, 62),
            (63, 65),
        ] {
            for x in x1..x2 {
                for y in 3..12 {
                    if x < x1 + 2 || y == 3 || y == 11 {
                        word.put_pixel(x, y, Rgb([40; 3]));
                    }
                }
            }
        }
        let token = "AMAZiNG!";
        assert!(word_interval(&word, token).is_some());
        // A left-hand mark above a right-hand stem occupies all nine rows
        // collectively, but there is no connected vertical stroke.
        let mut slanted = word.clone();
        for y in 3..12 {
            for x in 38..42 {
                slanted.put_pixel(x, y, Rgb([251; 3]));
            }
            slanted.put_pixel(if y < 6 { 39 } else { 41 }, y, Rgb([40; 3]));
        }
        slanted.put_pixel(40, 11, Rgb([40; 3]));
        assert!((3..12).all(|y| (39..42).any(|x| slanted[(x, y)][0] == 40)));
        assert!(word_interval(&slanted, token).is_none());
        // The dotted lowercase i in the same source line has ink on y2..4
        // and y5..12. The one empty row must veto both model readings.
        for x in 40..42 {
            word.put_pixel(x, 2, Rgb([40; 3]));
            word.put_pixel(x, 4, Rgb([251; 3]));
        }
        assert!(word_interval(&word, token).is_none());
    }

    #[test]
    fn technical_context_and_ambiguous_prose_cannot_nominate_a_word() {
        let prose = "This looks AMAZiNG! I copied the .exe file";
        assert_eq!(&prose[nominated_word(prose).unwrap()], "AMAZiNG!");
        for text in [
            "The WiFi works perfectly!",
            "This looks AMAZING!",
            "This looks AMAZiNG.exe!",
            "Open C:\\Manual Files\\AMAZiNG! for help",
            "Read the /dir with/AMAZiNG! now",
            "This is `AMAZiNG!` code",
            "Open \"my AMAZiNG! file\" here",
            "This looks AMAZiNG! and CLEViER!",
            "The module ABiDEF_1! works",
        ] {
            assert!(nominated_word(text).is_none(), "{text}");
        }
    }
}
