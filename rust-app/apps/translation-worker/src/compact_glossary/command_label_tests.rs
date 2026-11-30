use super::*;

#[test]
fn locates_the_exact_command_label_in_spanish_instructions() {
    for (text, label) in [
        (
            r#"Descargar del enlace del Drive, ejecutar "MINI KeyBoard.exe" en \Release, asignar tecla por tecla y Download (bajar al teclado)."#,
            "Download",
        ),
        ("Abre el botón «Upload».", "Upload"),
        (
            r#"Ejecutar "config.exe", configurar el perfil y Apply (aplicar al dispositivo)."#,
            "Apply",
        ),
    ] {
        let start = text.find(label).unwrap();
        assert_eq!(
            command_label_range(text),
            Some(start..start + label.len()),
            "{text}"
        );
    }
}

#[test]
fn leaves_spanish_verbs_as_translatable_text() {
    for text in [
        "Descargar el archivo.",
        "Hay que descargar el archivo.",
        r#"Ejecutar "config.exe" y Descargar (bajar al teclado)."#,
        r#"Ejecutar "config.exe" y descargar (bajar al teclado)."#,
        r#"Ejecutar "config.exe" y Descargarlo (bajar al teclado)."#,
        r#"Ejecutar "config.exe" y descargarlo (bajar al teclado)."#,
    ] {
        assert_eq!(command_label_range(text), None, "{text}");
    }
}

#[test]
fn requires_command_context_in_the_same_sentence() {
    for text in [
        "Caminar al parque y Download (bajar al teclado).",
        r#"Ejecutar "config.exe". Luego habla con Marta (amiga de Ana)."#,
        r#"Ejecutar "config.exe". Caminar al parque y Download (bajar al teclado)."#,
    ] {
        assert_eq!(command_label_range(text), None, "{text}");
    }
}

#[test]
fn excludes_empty_or_descriptive_parentheses_and_existing_technical_literals() {
    for text in [
        r#"Ejecutar "config.exe" y Download ()."#,
        r#"Ejecutar "config.exe" y Download (una opción del menú)."#,
        r#"Ejecutar "Download.exe" y configurar el perfil."#,
        r#"Ejecutar "config.exe" y visitar https://example.org/Download (bajar al teclado)."#,
        "SAVE",
    ] {
        assert_eq!(command_label_range(text), None, "{text}");
    }
}

#[test]
fn locates_only_the_translated_label_in_the_sentence_with_the_matching_executable() {
    for text in [
        r#"Запустить "MINI KeyBoard.exe" в \Release, назначить клавишу и Скачать (скачать на клавиатуру)."#,
        r#"Скачать архив. Запустить "MINI KeyBoard.exe" в \Release, назначить клавишу и Скачать (скачать на клавиатуру)."#,
        r#"Проверить режим и Скачать (скачать на клавиатуру). Запустить "MINI KeyBoard.exe" в \Release, назначить клавишу и Скачать (скачать на клавиатуру)."#,
    ] {
        let label = "Скачать";
        let start = text.rfind(label).unwrap();
        assert_eq!(
            localized_label_range(text, "MINI KeyBoard.exe", "Download"),
            Some(start..start + label.len()),
            "{text}"
        );
    }
}

#[test]
fn requires_one_exact_executable_before_the_comma_in_the_same_sentence() {
    for text in [
        r#"Запустить "MINI KeyBoard.exe" в \Release. Назначить клавишу и Скачать (скачать на клавиатуру)."#,
        r#"Запустить "config.exe" в \Release, назначить клавишу и Скачать (скачать на клавиатуру)."#,
        r#"Запустить "MINI Keyboard.exe" в \Release, назначить клавишу и Скачать (скачать на клавиатуру)."#,
        r#"Запустить "MINI KeyBoard.exe" и "MINI KeyBoard.exe", назначить клавишу и Скачать (скачать на клавиатуру)."#,
        r#"Запустить "MINI KeyBoard.exe" и Скачать (скачать на клавиатуру)."#,
        r#"Проверить настройки, назначить клавишу и Скачать (скачать на клавиатуру из "MINI KeyBoard.exe")."#,
    ] {
        assert_eq!(
            localized_label_range(text, "MINI KeyBoard.exe", "Download"),
            None,
            "{text}"
        );
    }
}

#[test]
fn rejects_ambiguous_labels_lowercase_verbs_and_unrelated_explanations() {
    for text in [
        r#"Запустить "MINI KeyBoard.exe", выбрать режим и Скачать (скачать на клавиатуру) и Скачать (скачать на клавиатуру)."#,
        r#"Запустить "MINI KeyBoard.exe", назначить клавишу и скачать (скачать на клавиатуру)."#,
        r#"Запустить "MINI KeyBoard.exe", назначить клавишу и Скачать (вниз к клавиатуре)."#,
        r#"Запустить "MINI KeyBoard.exe", назначить клавишу и Скачать (Марта)."#,
    ] {
        assert_eq!(
            localized_label_range(text, "MINI KeyBoard.exe", "Download"),
            None,
            "{text}"
        );
    }
}
