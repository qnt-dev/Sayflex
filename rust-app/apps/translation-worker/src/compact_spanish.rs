use rust_protocol::TranslationLanguage;
use rust_translation_engine::protected_values_match;
use std::ops::Range;

pub(super) fn repair_screen_translation(
    original: &str,
    translated: &str,
    source: TranslationLanguage,
    target: TranslationLanguage,
    original_block: Option<&str>,
) -> Option<String> {
    if source != TranslationLanguage::Spanish || target != TranslationLanguage::Russian {
        return None;
    }
    let price = repair_price_emphasis(original, translated, source, target, original_block);
    let cursor =
        repair_cursor_translation(original, price.as_deref().unwrap_or(translated)).or(price);
    let assignment =
        keyboard_assignment_translation(original, cursor.as_deref().unwrap_or(translated))
            .or(cursor);
    let launch =
        repair_program_launch(original, assignment.as_deref().unwrap_or(translated)).or(assignment);
    rotary_translation(
        original,
        launch.as_deref().unwrap_or(translated),
        source,
        target,
    )
    .or(launch)
}

fn repair_price_emphasis(
    spanish: &str,
    russian: &str,
    source: TranslationLanguage,
    target: TranslationLanguage,
    original_block: Option<&str>,
) -> Option<String> {
    // Applying an approved glossary sentence can split a block before decoding.
    // Use the full source for appraisal context and the fragment for alignment.
    let context = original_block.unwrap_or(spanish);
    let (source_phrase, calque, replacement) =
        rust_translation_engine::compact_screen_appraisal_candidate(
            context, russian, source, target,
        )?;
    let originals = rust_translation_engine::compact_sentence_ranges(spanish);
    let translations = rust_translation_engine::compact_sentence_ranges(russian);
    if originals.len() != translations.len() {
        return None;
    }
    let index = originals
        .iter()
        .position(|span| &spanish[span.clone()] == source_phrase)?;
    let target = &translations[index];
    if &russian[target.clone()] != calque || inside_quote(&russian[..target.start]) {
        return None;
    }
    let context_sentences = original_block.map(rust_translation_engine::compact_sentence_ranges);
    let context_sentences = context_sentences.as_deref().unwrap_or(&originals);
    let context_index = context_sentences
        .iter()
        .position(|span| &context[span.clone()] == source_phrase)?;
    if inside_quote(&context[..context_sentences[context_index].start]) {
        return None;
    }
    if originals.len() > 1 || context_index > 0 {
        // After a quantity, “más” can refer to additional items. Require a short
        // appraisal when the surrounding sentences are available.
        let previous = context_sentences.get(context_index.checked_sub(1)?)?;
        let appraisal = context[previous.clone()].strip_suffix('.')?.to_lowercase();
        let appraisal = appraisal.strip_suffix(", parece").unwrap_or(&appraisal);
        if !matches!(
            appraisal,
            "bien" | "está bien" | "muy bien" | "excelente" | "me gusta" | "vale la pena"
        ) {
            return None;
        }
    }
    let mut corrected = russian.to_owned();
    corrected.replace_range(target.clone(), replacement);
    protected_values_match(russian, &corrected).then_some(corrected)
}

// The local pivot can render a command to run an executable as the noun
// "Бег". Require the same literal file immediately after both expressions.
fn repair_program_launch(spanish: &str, russian: &str) -> Option<String> {
    fn leading_executable<'a>(sentence: &'a str, instruction: &str) -> Option<&'a str> {
        let (start, end) = rust_app_core::text_values::technical_literal_spans(sentence)
            .into_iter()
            .next()?;
        let prefix = sentence[..start]
            .trim_end_matches(['"', '«', '“'])
            .trim_end();
        let filename = &sentence[start..end];
        (prefix.eq_ignore_ascii_case(instruction)
            && filename.to_ascii_lowercase().ends_with(".exe"))
        .then_some(filename)
    }

    let files: Vec<_> = rust_translation_engine::compact_sentence_ranges(spanish)
        .into_iter()
        .filter_map(|span| leading_executable(&spanish[span], "ejecutar"))
        .collect();
    if files.is_empty() {
        return None;
    }
    const NOUN: &str = "Бег";
    let mut result = None;
    for span in rust_translation_engine::compact_sentence_ranges(russian)
        .into_iter()
        .rev()
    {
        if let Some(file) = leading_executable(&russian[span.clone()], NOUN)
            && files.contains(&file)
        {
            result
                .get_or_insert_with(|| russian.to_owned())
                .replace_range(span.start..span.start + NOUN.len(), "Запустить");
        }
    }
    result.filter(|candidate| protected_values_match(russian, candidate))
}

// Correct only the known erroneous phrase in the result. Changing the English
// model input can change the wording of the neighboring program instructions.
fn keyboard_assignment_translation(spanish: &str, russian: &str) -> Option<String> {
    unquoted_assignment(spanish, &["asignar", "asigna"], "tecla por tecla")?;
    let verbs = ["назначить", "назначьте", "назначите"];
    let keys = unquoted_assignment(russian, &verbs, "клавишу по ключу").or_else(|| {
        unquoted_assignment(russian, &verbs, "клавишу").filter(|span| {
            let after = russian[span.end..].trim_start();
            after.is_empty()
                || after.starts_with(['.', ',', ';', '!', '?'])
                || after.starts_with("и ")
        })
    })?;
    let mut corrected = russian.to_owned();
    corrected.replace_range(keys, "каждую клавишу отдельно");
    protected_values_match(russian, &corrected).then_some(corrected)
}

fn unquoted_assignment(text: &str, verbs: &[&str], repeated: &str) -> Option<Range<usize>> {
    let mut hits = super::glossary::phrase_ranges(text, repeated);
    let span = hits.next()?;
    let instruction = text[..span.start].strip_suffix(' ')?;
    let verb = instruction
        .rsplit(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | ':'))
        .next()?;
    let before = &instruction[..instruction.len() - verb.len()];
    let after = &text[span.end..];
    let verb = verb.to_lowercase();
    if hits.next().is_some()
        || !verbs.contains(&verb.as_str())
        || !(after.is_empty()
            || after.starts_with(|c: char| {
                c.is_whitespace() || matches!(c, '.' | ',' | ';' | ':' | '!' | '?')
            }))
        || inside_quote(before)
        || rust_app_core::text_values::technical_literal_spans(text)
            .iter()
            .any(|&(start, end)| start < span.end && span.start < end)
    {
        return None;
    }
    Some(span)
}

fn inside_quote(before: &str) -> bool {
    ['"', '\'', '`']
        .iter()
        .any(|&mark| before.matches(mark).count() % 2 != 0)
        || before.rfind('«') > before.rfind('»')
        || before.rfind('“') > before.rfind('”')
}

pub(super) fn screen_model_input(
    text: &str,
    source: TranslationLanguage,
    target: TranslationLanguage,
    original_block: Option<&str>,
) -> Option<String> {
    if source != TranslationLanguage::Spanish
        || !matches!(
            target,
            TranslationLanguage::English | TranslationLanguage::Russian
        )
    {
        return None;
    }
    let contextual = original_block.and_then(|block| software_fragment_input(text, block));
    let input = contextual.as_deref().unwrap_or(text);
    let navigation = navigation_model_input(input);
    let input = navigation.as_deref().unwrap_or(input);
    software_shorthand(input)
        .and_then(|term| expand_software(input, term.end))
        .or(navigation)
        .or(contextual)
}

struct CursorDirective {
    input: String,
    moves_pointer: bool,
}

const CURSOR_DIRECTION: &str = " para bajar ";

fn cursor_directive(sentence: &str) -> Option<CursorDirective> {
    let stem = sentence.trim_end_matches(['.', '!', '?']);
    let punctuation = &sentence[stem.len()..];
    let (instruction, direction) = stem.split_once(CURSOR_DIRECTION)?;
    let (verb, device) = instruction.split_once(' ')?;
    if !matches!(
        device,
        "el cursor" | "el cursor con el ratón" | "el cursor con ratón"
    ) {
        return None;
    }
    let (move_verb, scroll_verb) = match verb.to_ascii_lowercase().as_str() {
        "usa" | "utiliza" => ("Mueve", "desplazarte"),
        "use" | "utilice" => ("Mueva", "desplazarse"),
        _ => return None,
    };
    if direction == "por la página" {
        return Some(CursorDirective {
            input: format!(
                "{instruction} para {scroll_verb} hacia abajo por la página{punctuation}"
            ),
            moves_pointer: false,
        });
    }
    let (article, destination) = if let Some(destination) = direction.strip_prefix("al ") {
        ("el", destination)
    } else if let Some(destination) = direction.strip_prefix("a la ") {
        ("la", destination)
    } else {
        direction.strip_prefix("hasta ")?.split_once(' ')?
    };
    // A complete interface destination avoids treating a following direct
    // object, such as a file to transfer, as part of the movement command.
    if !matches!(
        (article, destination),
        (
            "el",
            "teclado de la pantalla" | "teclado en pantalla" | "menú inferior" | "panel inferior"
        ) | ("la", "barra de herramientas" | "sección inferior")
    ) {
        return None;
    }
    Some(CursorDirective {
        input: format!(
            "{move_verb} {device} hacia abajo hasta {article} {destination}{punctuation}"
        ),
        moves_pointer: true,
    })
}

fn navigation_model_input(text: &str) -> Option<String> {
    if !text.contains(CURSOR_DIRECTION) {
        return None;
    }
    let mut result = None;
    for sentence in rust_translation_engine::compact_sentence_ranges(text)
        .into_iter()
        .rev()
    {
        let clause = text[sentence.clone()].trim_start();
        let start = sentence.end - clause.len();
        let clause = clause.trim_end();
        if !inside_quote(&text[..start])
            && let Some(directive) = cursor_directive(clause)
        {
            result
                .get_or_insert_with(|| text.to_owned())
                .replace_range(start..start + clause.len(), &directive.input);
        }
    }
    result.filter(|candidate| protected_values_match(text, candidate))
}

fn repair_cursor_translation(original: &str, russian: &str) -> Option<String> {
    if !original.contains(CURSOR_DIRECTION) {
        return None;
    }
    let originals = rust_translation_engine::compact_sentence_ranges(original);
    let translations = rust_translation_engine::compact_sentence_ranges(russian);
    if originals.len() != translations.len() {
        return None;
    }
    let mut result = None;
    for (source, target) in originals.into_iter().zip(translations).rev() {
        if inside_quote(&original[..source.start])
            || !cursor_directive(original[source].trim()).is_some_and(|rule| rule.moves_pointer)
        {
            continue;
        }
        let clause = russian[target.clone()].trim_start();
        let start = target.end - clause.len();
        for verb in ["Переместь курсор ", "Перемесьте курсор "] {
            if let Some(after) = clause.strip_prefix(verb) {
                let (command, after) = if let Some(after) = after.strip_prefix("с мышью ") {
                    ("Переместите курсор мышью ", after)
                } else {
                    ("Переместите курсор ", after)
                };
                let destination = [
                    ("вниз в нижнюю меню", "вниз к нижнему меню"),
                    ("вниз к клавиатуре экрана", "вниз к экранной клавиатуре"),
                ]
                .into_iter()
                .find_map(|(bad, fixed)| {
                    let tail = after.strip_prefix(bad)?;
                    (!tail.starts_with(char::is_alphanumeric)).then(|| format!("{fixed}{tail}"))
                })
                .unwrap_or_else(|| after.to_owned());
                result
                    .get_or_insert_with(|| russian.to_owned())
                    .replace_range(start..target.end, &format!("{command}{destination}"));
                break;
            }
        }
    }
    result.filter(|candidate| protected_values_match(russian, candidate))
}

fn software_fragment_input(fragment: &str, original_block: &str) -> Option<String> {
    let mut locations = original_block.match_indices(fragment);
    let (start, _) = locations.next()?;
    if locations.next().is_some() {
        return None;
    }
    let term = software_shorthand(original_block)?;
    if term.start < start || term.end > start + fragment.len() {
        return None;
    }
    expand_software(fragment, term.end - start)
}

fn software_shorthand(text: &str) -> Option<Range<usize>> {
    let mut matches = super::glossary::phrase_ranges(text, "el soft");
    let term = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    let sentences = rust_translation_engine::compact_sentence_ranges(text);
    let index = sentences
        .iter()
        .position(|span| span.start <= term.start && term.end <= span.end)?;
    let sentence = &sentences[index];
    if text[sentence.clone()].contains([
        '"', '\'', '`', '“', '”', '«', '»', '/', '\\', '{', '}', '[', ']',
    ]) {
        return None;
    }
    let before = &text[sentence.start..term.start];
    let after = &text[term.end..sentence.end];
    let verb = before.split_whitespace().next_back().unwrap_or_default();
    let installed = matches!(
        verb.to_lowercase().as_str(),
        "instalé" | "instalar" | "actualicé" | "actualizar" | "desinstalé" | "desinstalar"
    ) && (after.starts_with(" para ") || matches!(after, "" | "." | "!" | "?"));
    // An assessment alone does not identify the subject. Look at up to two
    // neighboring sentences on either side for an instruction to run a program.
    let assessment = [" algo ", " muy ", " es ", " está ", " parece "]
        .into_iter()
        .any(|prefix| after.starts_with(prefix));
    let executable = || {
        let start = sentences[index.saturating_sub(2)].start;
        let end = sentences[(index + 2).min(sentences.len() - 1)].end;
        let context = &text[start..end];
        rust_app_core::text_values::technical_literal_spans(context)
            .into_iter()
            .any(|(start, end)| {
                context[start..end].to_ascii_lowercase().ends_with(".exe")
                    && context[..start]
                        .trim_end_matches(['"', '«', '“'])
                        .split_whitespace()
                        .next_back()
                        .is_some_and(|word| {
                            matches!(
                                word.to_lowercase().as_str(),
                                "ejecutar" | "abrir" | "iniciar"
                            )
                        })
            })
    };
    (installed || (assessment && executable())).then_some(term)
}

fn expand_software(text: &str, end: usize) -> Option<String> {
    let mut input = text.to_owned();
    input.insert_str(end, "ware");
    protected_values_match(text, &input).then_some(input)
}

/// Only the bad parenthesis changes. Running inference again on a different
/// description of the rotation can also change the noun and the press action.
pub(super) fn rotary_translation(
    text: &str,
    translated: &str,
    source: TranslationLanguage,
    target: TranslationLanguage,
) -> Option<String> {
    if (source, target) != (TranslationLanguage::Spanish, TranslationLanguage::Russian)
        || !text.contains("(gira sin fin)")
    {
        return None;
    }
    let (before, gloss, after) = single_parenthesis(text)?;
    let mut words = before.split_whitespace().rev();
    if gloss != "gira sin fin"
        || words.next() != Some("knob")
        || !words.next()?.eq_ignore_ascii_case("el")
        || !starts_with_action(
            after,
            &["también permite pulsarlo", "también se puede pulsar"],
        )
    {
        return None;
    }
    let (before, gloss, after) = single_parenthesis(translated)?;
    if !matches!(gloss, "разворот без конца" | "бесконечный пробег")
        || !matches!(
            before
                .split_whitespace()
                .next_back()?
                .to_lowercase()
                .as_str(),
            "ручка" | "ручку"
        )
        || !starts_with_action(after, &["также позволяет нажимать", "также можно нажать"])
    {
        return None;
    }
    let mut result = translated.to_owned();
    let start = before.len() + 1;
    result.replace_range(start..start + gloss.len(), "без ограничения угла поворота");
    protected_values_match(text, &result).then_some(result)
}

fn single_parenthesis(text: &str) -> Option<(&str, &str, &str)> {
    if text.contains(['"', '\'', '`', '“', '”', '«', '»', '{', '}', '[', ']']) {
        return None;
    }
    let (before, tail) = text.split_once('(')?;
    let (gloss, after) = tail.split_once(')')?;
    (!before.contains(')') && !gloss.contains('(') && !after.contains(['(', ')']))
        .then_some((before, gloss, after))
}

fn starts_with_action(text: &str, actions: &[&str]) -> bool {
    actions.iter().any(|action| {
        text.trim_start()
            .strip_prefix(*action)
            .is_some_and(|tail| !tail.starts_with(char::is_alphanumeric))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use TranslationLanguage::{English, Russian, Spanish};

    #[test]
    fn spanish_price_emphasis_repairs_the_attested_sentence_without_changing_its_neighbors() {
        let repair =
            |source, result| repair_screen_translation(source, result, Spanish, Russian, None);
        assert_eq!(
            repair("Y más por este precio.", "И больше по этой цене.").as_deref(),
            Some("Особенно за такую цену.")
        );
        let source = r#"bien, parece. Y más por este precio. Aunque el soft algo limitado. Las instrucciones, tal como explican en la descripción. Descargar del enlace del Drive, ejecutar "MINI KeyBoard.exe" en \Release, asignar tecla por tecla y Download (bajar al teclado). Recomiendo algo qi"#;
        let observed = r#"Ладно, похоже. И больше по этой цене. Хотя программное обеспечение несколько ограничено. Инструкции, как объяснено в описании. Загрузите с ссылки на диск, запустить "MINI KeyBoard.exe" в \Release, назначить каждую клавишу отдельно и Download (передать на клавиатуру). Я рекомендую что-то qi"#;
        assert_eq!(
            repair(source, observed),
            Some(observed.replacen("И больше по этой цене.", "Особенно за такую цену.", 1))
        );
        assert_eq!(
            repair(
                "Me gusta. Y más por este precio. Son 25 euros.",
                "Мне нравится.\nИ больше по этой цене.\nЭто 25 евро."
            )
            .as_deref(),
            Some("Мне нравится.\nОсобенно за такую цену.\nЭто 25 евро.")
        );
    }

    #[test]
    fn spanish_price_emphasis_keeps_literal_quantities_quotes_and_other_language_pairs() {
        let phrase = "Y más por este precio.";
        let literal = "И больше по этой цене.";
        for (source, result) in [
            ("Dos unidades y más por este precio.", literal),
            (
                "Recibes cuatro. Y más por este precio.",
                "Вы получите четыре. И больше по этой цене.",
            ),
            (
                "Cuesta 25 euros. Y más por este precio.",
                "Цена 25 евро. И больше по этой цене.",
            ),
            ("Y más por este precio si compras diez.", literal),
            ("¿Y más por este precio?", literal),
            ("«Y más por este precio.»", literal),
            (phrase, "«И больше по этой цене.»"),
            ("Bien. Y más por este precio.", literal),
            (
                "Bien. Y más por este precio.",
                "И больше по этой цене. Хорошо.",
            ),
            (
                "Y más por este precio. Y más por este precio.",
                "И больше по этой цене. И больше по этой цене.",
            ),
            (phrase, "И больше по этой цене за штуку."),
            (phrase, "Особенно за такую цену."),
        ] {
            assert!(
                repair_screen_translation(source, result, Spanish, Russian, None).is_none(),
                "{source} / {result}"
            );
        }
        assert!(repair_screen_translation(phrase, literal, English, Russian, None).is_none());
        assert!(repair_screen_translation(phrase, literal, Spanish, English, None).is_none());
    }

    #[test]
    fn screen_cursor_navigation_distinguishes_movement_scrolling_and_transfer() {
        for (source, normalized) in [
            (
                "Usa el cursor para bajar al teclado de la pantalla.",
                "Mueve el cursor hacia abajo hasta el teclado de la pantalla.",
            ),
            (
                "Utilice el cursor con el ratón para bajar al teclado en pantalla.",
                "Mueva el cursor con el ratón hacia abajo hasta el teclado en pantalla.",
            ),
            (
                "Pulsa Settings. Usa el cursor para bajar hasta el menú inferior. Pulsa Enter.",
                "Pulsa Settings. Mueve el cursor hacia abajo hasta el menú inferior. Pulsa Enter.",
            ),
            (
                "Usa el cursor para bajar por la página.",
                "Usa el cursor para desplazarte hacia abajo por la página.",
            ),
        ] {
            for target in [English, Russian] {
                assert_eq!(
                    screen_model_input(source, Spanish, target, None).as_deref(),
                    Some(normalized)
                );
            }
        }
        for source in [
            "Utiliza el cursor para bajar el archivo a la carpeta local.",
            "Utiliza el cursor para bajar al teclado el archivo de configuración.",
            "Ejecutar Profile.exe y Download (bajar al teclado).",
            "La instrucción dice: «Usa el cursor para bajar al teclado de la pantalla.»",
            "Abre «Ayuda. Usa el cursor para bajar al teclado de la pantalla. Cerrar».",
        ] {
            assert!(
                screen_model_input(source, Spanish, English, None).is_none(),
                "{source}"
            );
        }
        assert!(
            screen_model_input(
                "Usa el cursor para bajar al teclado de la pantalla.",
                English,
                Russian,
                None,
            )
            .is_none()
        );
    }

    #[test]
    fn screen_cursor_spelling_repair_keeps_neighboring_instructions() {
        let source =
            "Pulsa Settings. Usa el cursor para bajar al teclado en pantalla. Pulsa Enter.";
        let translation =
            "Открой Settings. Перемесьте курсор вниз к экранной клавиатуре. Нажмите Enter.";
        assert_eq!(
            repair_screen_translation(source, translation, Spanish, Russian, None).as_deref(),
            Some("Открой Settings. Переместите курсор вниз к экранной клавиатуре. Нажмите Enter.")
        );
        let ambiguous = "Pulsa Settings. Usa el cursor para bajar el archivo. Pulsa Enter.";
        assert!(
            repair_screen_translation(ambiguous, translation, Spanish, Russian, None).is_none()
        );
        assert!(
            repair_screen_translation(
                source,
                "Перемесьте курсор вниз к экранной клавиатуре.",
                Spanish,
                Russian,
                None,
            )
            .is_none()
        );
    }

    #[test]
    fn screen_cursor_mouse_and_menu_use_grammatical_destinations() {
        for (source, old, expected) in [
            (
                "Usa el cursor para bajar hasta el menú inferior.",
                "Переместь курсор вниз в нижнюю меню.",
                "Переместите курсор вниз к нижнему меню.",
            ),
            (
                "Utiliza el cursor con el ratón para bajar al teclado de la pantalla.",
                "Переместь курсор с мышью вниз к клавиатуре экрана.",
                "Переместите курсор мышью вниз к экранной клавиатуре.",
            ),
        ] {
            assert_eq!(
                repair_screen_translation(source, old, Spanish, Russian, None).as_deref(),
                Some(expected)
            );
        }
    }

    #[test]
    fn key_assignment_requires_matching_unquoted_distributive_instructions() {
        let source = "Para asignar tecla por tecla, abre el editor.";
        let bad_target = "Чтобы назначить клавишу по ключу, откройте редактор.";
        assert_eq!(
            repair_screen_translation(source, bad_target, Spanish, Russian, None).as_deref(),
            Some("Чтобы назначить каждую клавишу отдельно, откройте редактор.")
        );
        assert_eq!(
            repair_screen_translation(
                "Para configurar el teclado, selecciona la capa y asigna tecla por tecla.",
                "Чтобы настроить клавиатуру, выберите слой и назначите клавишу.",
                Spanish,
                Russian,
                None,
            )
            .as_deref(),
            Some("Чтобы настроить клавиатуру, выберите слой и назначите каждую клавишу отдельно.")
        );
        let instruction =
            r#"Запустить "Tools.exe" в \Release, назначить клавишу по ключу и Download."#;
        assert_eq!(
            repair_screen_translation(source, instruction, Spanish, Russian, None).as_deref(),
            Some(
                r#"Запустить "Tools.exe" в \Release, назначить каждую клавишу отдельно и Download."#
            )
        );
        for (source, russian) in [
            ("Asignar llave por llave.", bad_target),
            ("La app reasigna tecla por tecla.", bad_target),
            (
                "Asigna tecla por tecla y luego asignar tecla por tecla.",
                bad_target,
            ),
            ("Utilice un método de clave por clave.", bad_target),
            ("Asignar {0} al teclado.", bad_target),
            (
                "Introduce «asignar tecla por tecla» en el formulario.",
                bad_target,
            ),
            (source, "Введите «назначить клавишу по ключу» в форму."),
            (source, "Назначить клавишу F5."),
            (source, "Назначить клавишу и назначить клавишу."),
            (source, "Назначить каждую клавишу отдельно."),
        ] {
            assert!(
                repair_screen_translation(source, russian, Spanish, Russian, None).is_none(),
                "{source} / {russian}"
            );
        }
    }

    #[test]
    fn rotary_gloss_needs_one_unbounded_hand_control_in_source_and_translation() {
        let source =
            "El knob (gira sin fin) también permite pulsarlo, para 2 opciones: Mute, Pause.";
        let target =
            "Ручка (разворот без конца) также позволяет нажимать на нее, для 2 опций: Mute, Pause.";
        assert_eq!(
            rotary_translation(source, target, Spanish, Russian).as_deref(),
            Some(
                "Ручка (без ограничения угла поворота) также позволяет нажимать на нее, для 2 опций: Mute, Pause."
            )
        );
        let second = "El knob (gira sin fin) también se puede pulsar para confirmar.";
        let second_target = "На ручку (бесконечный пробег) также можно нажать для подтверждения.";
        assert_eq!(
            rotary_translation(second, second_target, Spanish, Russian).as_deref(),
            Some("На ручку (без ограничения угла поворота) также можно нажать для подтверждения.")
        );
        for input in [
            "El motor (gira sin fin) también se puede pulsar para confirmar.",
            "El knob (gira sin fin) no se puede pulsar para confirmar.",
            "El knob (gira sin fin). El botón también se puede pulsar para confirmar.",
            "El knob (tiene dos topes) también se puede pulsar para confirmar.",
            "Se cita «el knob (gira sin fin) también se puede pulsar».",
            "El {0} (gira sin fin) también se puede pulsar para confirmar.",
            "El knob (gira sin fin) también se puede pulsar. El knob (gira sin fin) también se puede pulsar.",
        ] {
            assert!(
                rotary_translation(input, second_target, Spanish, Russian).is_none(),
                "{input}"
            );
        }
        for output in [
            "Мотор (бесконечный пробег) также можно нажать для подтверждения.",
            "На ручку (вращается свободно) также можно нажать для подтверждения.",
            "На ручку (бесконечный пробег). Можно нажать кнопку для подтверждения.",
            "На ручку (бесконечный пробег) также можно нажать (еще раз).",
        ] {
            assert!(
                rotary_translation(second, output, Spanish, Russian).is_none(),
                "{output}"
            );
        }
        assert!(rotary_translation(source, second_target, Spanish, Russian).is_none());
        assert!(rotary_translation(second, second_target, English, Russian).is_none());
        assert!(rotary_translation(second, second_target, Spanish, English).is_none());
    }

    #[test]
    fn spanish_executable_instruction_does_not_translate_run_as_a_noun() {
        use TranslationLanguage::{Russian, Spanish};
        let source = r#"Aunque el soft algo limitado. Ejecutar "Tools 2.exe" en \Release."#;
        let translated = r#"Хотя ПО ограничено. Бег "Tools 2.exe" в \Release."#;
        assert_eq!(
            repair_screen_translation(source, translated, Spanish, Russian, None).as_deref(),
            Some(r#"Хотя ПО ограничено. Запустить "Tools 2.exe" в \Release."#)
        );
        for other in [
            r#"Describir el archivo "Tools 2.exe" en \Release."#,
            r#"Ejecutar "Other.exe" en \Release."#,
            r#"El título es «Ejecutar "Tools 2.exe" en \Release»."#,
        ] {
            assert!(repair_screen_translation(other, translated, Spanish, Russian, None).is_none());
        }
        assert!(
            repair_screen_translation(
                source,
                r#"Бег на дорожке. Указан "Tools 2.exe" в \Release."#,
                Spanish,
                Russian,
                None,
            )
            .is_none()
        );
    }

    #[test]
    fn spanish_screen_software_shorthand_needs_program_context_and_keeps_literals() {
        for (source, expected) in [
            (
                r#"Aunque el soft algo limitado. Ejecutar "Tools 2.exe" en \Release."#,
                r#"Aunque el software algo limitado. Ejecutar "Tools 2.exe" en \Release."#,
            ),
            (
                "Instalé el soft para configurar el teclado.",
                "Instalé el software para configurar el teclado.",
            ),
        ] {
            for target in [English, Russian] {
                let input = screen_model_input(source, Spanish, target, None).unwrap();
                assert_eq!(input, expected);
                assert!(protected_values_match(source, &input));
            }
        }
        for source in [
            "Aunque el soft algo limitado.",
            "El estilo soft es agradable.",
            "Instalé el soft rock para escuchar música.",
            r#"Aunque el soft rock es bueno. Ejecutar "Tools.exe"."#,
            r#"La cita dice «Aunque el soft algo limitado». Ejecutar "Tools.exe"."#,
            r#"Aunque el soft algo limitado. El archivo se llama "Tools.exe"."#,
            r#"Aunque el soft algo limitado. Otro tema. Nueva pregunta. Ejecutar "Tools.exe"."#,
            r#"Aunque {0} algo limitado. Ejecutar "Tools.exe"."#,
            "Instalé el software para configurar el teclado.",
            "Instalé el soft.exe para configurar el teclado.",
        ] {
            assert!(
                screen_model_input(source, Spanish, Russian, None).is_none(),
                "{source}"
            );
        }
        assert!(
            screen_model_input(
                "Instalé el soft para configurar el teclado.",
                English,
                Russian,
                None,
            )
            .is_none()
        );

        let fragment = "Aunque el soft algo limitado.";
        let program_block = r#"Aunque el soft algo limitado. Ejecutar "Tools 2.exe" en \Release."#;
        assert!(
            screen_model_input(
                "Aunque {0} algo limitado.",
                Spanish,
                Russian,
                Some(program_block),
            )
            .is_none()
        );
        for block in [
            format!("{program_block} {fragment}"),
            format!("{fragment} Otro tema. Nueva pregunta. Ejecutar \"Tools.exe\"."),
            format!("La cita dice «{fragment}» Ejecutar \"Tools.exe\"."),
        ] {
            assert!(screen_model_input(fragment, Spanish, Russian, Some(&block)).is_none());
        }
    }
}
