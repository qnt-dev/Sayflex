use super::*;

fn save(
    store: &mut glossary::GlossaryStore,
    source: &str,
    target: &str,
    pair: ScreenTranslationDirection,
    scope: &SourceContext,
) {
    store
        .save(
            rust_protocol::GlossaryEntryDraft {
                source_phrase: source.into(),
                approved_translation: target.into(),
                source_language: pair.source_language,
                target_language: pair.target_language,
                example: source.into(),
                context: scope.clone(),
                origin: GlossaryOrigin::Confirmed,
            },
            1,
        )
        .unwrap();
}

#[test]
fn provider_receives_only_original_rows_without_a_safe_exact_approval() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("glossary.json");
    let mut store = glossary::GlossaryStore::empty(path.clone());
    let mut plan = provider_plan();
    let ctx = context();
    let pair = ctx.direction.unwrap();
    plan.context = SourceContext {
        document_name: Some("current".into()),
        nearby_text: Some("private neighboring paragraph".into()),
        ..Default::default()
    };
    let outside = SourceContext {
        document_name: Some("other".into()),
        ..Default::default()
    };
    save(
        &mut store,
        "Pressure 25%",
        "Давление 25%",
        pair,
        &plan.context,
    );
    save(&mut store, "Rate 52%", "Ставка 25%", pair, &plan.context);
    save(&mut store, "Reading", "закрытая запись", pair, &outside);
    save(
        &mut store,
        "Open",
        "закрытая запись",
        ScreenTranslationDirection {
            target_language: TranslationLanguage::Spanish,
            ..pair
        },
        &plan.context,
    );
    // A better scope with different case shadows the global spelling.
    save(
        &mut store,
        "Status",
        "Общий статус",
        pair,
        &SourceContext::default(),
    );
    save(
        &mut store,
        "STATUS",
        "Статус документа",
        pair,
        &plan.context,
    );
    let (glossary, thread) = GlossaryActor::start(path).unwrap();
    let template = plan.blocks[0].clone();
    plan.blocks = [
        "Pressure 25%",
        "Rate 52%",
        "Reading",
        "Open",
        "Status",
        "Pressure 25% today",
    ]
    .into_iter()
    .enumerate()
    .map(|(i, source)| ScreenTextBlock {
        block_id: ScreenBlockId::from(i.to_string()),
        source_text: source.into(),
        ..template.clone()
    })
    .collect();
    let (events, received) = mpsc::channel();
    let writer = EventWriter { events };
    let mut published = HashMap::new();
    publish_approved_provider_blocks(&plan, &writer, ctx, &mut published, &glossary, &|| true)
        .unwrap();
    let mut routed = Vec::new();
    let rows = translate_provider_batches(
        &plan,
        &writer,
        ctx,
        &mut published,
        &|| true,
        16,
        |blocks, _| {
            routed.push(
                blocks
                    .iter()
                    .map(|block| block.source_text.clone())
                    .collect::<Vec<_>>(),
            );
            blocks
                .iter()
                .map(|block| {
                    let translated = match block.source_text.as_str() {
                        "Rate 52%" => "Ставка 52%",
                        "Pressure 25% today" => "Давление сегодня 25%",
                        _ => "ответ сервиса",
                    };
                    Routed::Translated {
                        provider: "fixture".into(),
                        text: translated.into(),
                        attempts: Vec::new(),
                    }
                })
                .collect()
        },
    )
    .unwrap()
    .unwrap();
    publish_screen_blocks(
        &writer,
        ctx,
        rows,
        TranslationBackendCapabilities::limited(),
        &mut published,
        &|| true,
    )
    .unwrap();
    assert_eq!(
        routed,
        [[
            "Rate 52%",
            "Reading",
            "Open",
            "Status",
            "Pressure 25% today"
        ]]
    );
    let messages: Vec<_> = received.try_iter().collect();
    assert_eq!(messages.len(), plan.blocks.len() + 1);
    assert!(
        matches!(&messages[0], TranslationWorkerEvent::ScreenBlockPartial { block_id, translated_text, direction: Some(actual), .. } if block_id.as_str() == "0" && translated_text == "Давление 25%" && actual == &pair)
    );
    assert!(
        matches!(messages.last(), Some(TranslationWorkerEvent::ScreenBlocksCompleted { blocks, .. }) if blocks[0].translated_text == "Давление 25%" && blocks[1].translated_text == "Ставка 52%")
    );
    glossary.shutdown();
    thread.join().unwrap();
}

#[test]
fn approved_provider_partial_keeps_detected_direction_on_local_fallback() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("glossary.json");
    let mut store = glossary::GlossaryStore::empty(path.clone());
    let mut plan = provider_plan();
    let spanish = TranslationLanguage::Spanish;
    let english = TranslationLanguage::English;
    let russian = TranslationLanguage::Russian;
    let pair = ScreenTranslationDirection {
        source_language: spanish,
        target_language: english,
    };
    let policy = TranslationLanguagePolicy {
        primary: english,
        secondary: russian,
    };
    let source = "Para configurar el teclado, seleccione una tecla y guarde los cambios.";
    let approved = "Select a key and save the changes to configure the keyboard.";
    plan.blocks[0].source_text = source.into();
    plan.blocks[1].source_text = "Siguiente paso.".into();
    assert_eq!(
        resolve_direction(&format!("{source}\nSiguiente paso."), None, None, policy).unwrap(),
        (spanish, english)
    );
    save(&mut store, source, approved, pair, &plan.context);
    let (glossary, glossary_thread) = GlossaryActor::start(path).unwrap();
    let (history, history_thread) =
        TranslationHistoryActor::start(tmp.path().join("history.json")).unwrap();
    let mut worker = WorkerState::new(history.clone()).unwrap();
    worker.installer = BundleInstaller::new(tmp.path().join("models"));
    worker.runtime = LlamaRuntimeManager::new(tmp.path().join("runtimes"));
    worker.selected_catalog_id = Some("firefox-ru-en-v3.1".into());
    worker.selected_tier = Some(TranslationTier::Compact);
    write_stub_compact_pack(&mut worker, "firefox-ru-en-v3.1");
    assert_eq!(
        worker.local_direction((spanish, english), false, None, policy),
        (english, russian)
    );
    // A snapshot that reaches local deterministically, without a usable cloud service.
    let mut snapshot = Providers::new(tmp.path().join("no-credentials")).snapshot();
    let (events, received) = mpsc::channel();
    let result = translate_blocks_request(
        &Arc::new(Mutex::new(worker)),
        Some(&mut snapshot),
        &EventWriter { events },
        RequestId::new(),
        1,
        plan.blocks,
        plan.context,
        None,
        None,
        policy,
        &glossary,
        || true,
    );
    let error = result.unwrap_err();
    let failure = &error.downcast_ref::<TranslationRequestFailure>().unwrap().0;
    assert_eq!(failure.kind, TranslationFailureKind::LocalModelMissing);
    assert_eq!(
        failure.required_catalog_id.as_deref(),
        Some("firefox-es-en-v3")
    );
    assert!(
        matches!(received.try_recv(), Ok(TranslationWorkerEvent::ScreenBlockPartial { block_id, translated_text, direction: Some(actual), .. }) if block_id.as_str() == "a" && translated_text == approved && actual == pair)
    );
    glossary.shutdown();
    glossary_thread.join().unwrap();
    history.shutdown();
    history_thread.join().unwrap();
}
