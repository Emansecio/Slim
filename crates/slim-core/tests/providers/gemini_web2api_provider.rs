use slim_core::provider::{
    gemini_web2api_model, is_gemini_web2api_model_id, parse_gemini_web2api_catalog,
    GeminiWeb2ApiAdapter, ProviderAdapter, ProviderKind, GEMINI_WEB2API_BASE_URL,
};

#[test]
fn gemini_web2api_chat_slug_is_accepted_even_if_absent_from_bundle() {
    assert!(is_gemini_web2api_model_id("gemini-4-hydrogen"));
    assert!(is_gemini_web2api_model_id("google/gemini-auto"));
    let adapter = GeminiWeb2ApiAdapter::new(
        GEMINI_WEB2API_BASE_URL,
        "gemini-4-hydrogen",
        "local-secret",
        None,
    )
    .expect("live slug")
    .with_system_prompt("skill-marker");
    assert_eq!(adapter.kind(), ProviderKind::GeminiWeb2Api);
    assert_eq!(adapter.wire_kind(), ProviderKind::OpenAiCompatible);
    assert_eq!(adapter.model(), "gemini-4-hydrogen");
    let request = adapter.build_request("hello");
    assert!(request.url.contains("/v1/chat/completions"));
    assert!(request.body.contains("skill-marker"));
}

#[test]
fn bundled_models_carry_web_context_and_output_limits() {
    let auto = gemini_web2api_model("gemini-auto").expect("bundled auto");
    assert_eq!(auto.context_window, 1_048_576);
    assert_eq!(auto.max_output_tokens, 65_536);
    assert_eq!(auto.reasoning_levels, &["low", "medium", "high"]);
}

#[test]
fn non_chat_gemini_web_ids_are_rejected() {
    for id in [
        "gemini-video",
        "gemini-music",
        "gemini-3.1-flash-image",
        "gemini-auto-deep-research",
        "gemini-carbon-task",
        "gemini-gif",
        "luna",
    ] {
        assert!(!is_gemini_web2api_model_id(id), "{id}");
    }
    assert!(GeminiWeb2ApiAdapter::new(GEMINI_WEB2API_BASE_URL, "gemini-video", "k", None).is_err());
}

#[test]
fn parse_catalog_keeps_only_chat_slugs() {
    let body = br#"{
        "object":"list",
        "data":[
            {"id":"gemini-video","display_name":"Video"},
            {"id":"gemini-auto","display_name":"Auto","context_length":1048576},
            {"id":"gemini-4-hydrogen","context_length":524288},
            {"id":"gemini-carbon-task","display_name":"Task"}
        ]
    }"#;

    let models = parse_gemini_web2api_catalog(body).expect("catalog");

    assert_eq!(
        models.iter().map(|model| model.id.as_str()).collect::<Vec<_>>(),
        vec!["gemini-auto", "gemini-4-hydrogen"]
    );
    assert_eq!(models[0].name, "Auto");
    assert_eq!(models[1].context_window, 524_288);
}

#[test]
fn catalog_effort_levels_reach_the_provider_wire() {
    let levels =
        slim_core::provider::gateway_reasoning_levels(ProviderKind::GeminiWeb2Api, "gemini-auto");
    assert_eq!(levels, &["low", "medium", "high"]);
    for effort in levels {
        let adapter =
            GeminiWeb2ApiAdapter::new(GEMINI_WEB2API_BASE_URL, "gemini-auto", "test-key", Some(effort))
                .expect("adapter");
        let request = adapter.build_request("hello");
        let body: serde_json::Value = serde_json::from_str(&request.body).unwrap();
        assert_eq!(&body["reasoning_effort"], effort, "{effort}");
    }
    assert!(slim_core::provider::gateway_reasoning_levels(
        ProviderKind::GeminiWeb2Api,
        "gemini-video"
    )
    .is_empty());
}
