// The varlink code generator produces non-standard names (e.g. `Call_Foo`,
// `Foo_Args`).  Suppress the relevant lints for these modules only.
#[allow(
    non_snake_case,
    non_camel_case_types,
    dead_code,
    unused_imports,
    clippy::too_many_arguments
)]
pub mod aileron_Inference {
    include!(concat!(env!("OUT_DIR"), "/aileron.Inference.rs"));
}

#[allow(
    non_snake_case,
    non_camel_case_types,
    dead_code,
    unused_imports,
    clippy::too_many_arguments
)]
pub mod aileron_Models {
    include!(concat!(env!("OUT_DIR"), "/aileron.Models.rs"));

    /// Return the final repository component and optional tag of an OCI image ref.
    pub fn image_name_and_tag(image_ref: &str) -> (&str, Option<&str>) {
        let reference = image_ref
            .split_once('@')
            .map_or(image_ref, |(name, _)| name);
        let image = reference.rsplit('/').next().unwrap_or(reference);
        image
            .rsplit_once(':')
            .map_or((image, None), |(name, tag)| (name, Some(tag)))
    }
}

#[allow(non_snake_case, non_camel_case_types, dead_code, unused_imports)]
pub mod aileron_Permissions {
    include!(concat!(env!("OUT_DIR"), "/aileron.Permissions.rs"));
}

#[allow(non_snake_case, non_camel_case_types, dead_code, unused_imports)]
pub mod aileron_Sessions {
    include!(concat!(env!("OUT_DIR"), "/aileron.Sessions.rs"));
}

pub use aileron_Inference as inference;
pub use aileron_Models as models;
pub use aileron_Permissions as permissions;
pub use aileron_Sessions as sessions;

pub const SUPPORTED_USE_CASES: &[&str] = &[
    "language.summarize",
    "language.translate",
    "language.rephrase",
    "language.classify",
    "language.extract",
    "language.analyze",
    "language.embed",
    "speech.transcribe",
    "speech.translate",
    "speech.synthesize",
    "vision.describe",
    "vision.detect",
    "vision.segment",
    "vision.depth",
    "vision.ocr",
];

#[cfg(test)]
mod tests {
    use crate::inference;
    use hegel::TestCase;
    use hegel::generators as gs;

    #[test]
    fn image_tag_excludes_registry_port_and_digest() {
        let parts = crate::models::image_name_and_tag;
        assert_eq!(parts("localhost:5000/r/img@sha256:ab"), ("img", None));
        assert_eq!(
            parts("localhost:5000/r/img:cpu@sha256:ab"),
            ("img", Some("cpu"))
        );
    }

    #[test]
    fn generation_api_has_only_original_method_names() {
        let interface = include_str!("../varlink/aileron.Inference.varlink");
        for name in [
            "StreamResponse",
            "StreamRespondGuided",
            "StreamSubmitToolResultsGuided",
        ] {
            assert_eq!(interface.matches(&format!("method {name}(")).count(), 1);
            assert!(!interface.contains(&format!("method {name}2(")));
        }
        let value = serde_json::json!({"event": {
            "kind": "completed", "finish_reason": "stop",
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
        }});
        let response: inference::StreamResponse_Reply =
            serde_json::from_value(value.clone()).unwrap();
        let guided: inference::StreamRespondGuided_Reply =
            serde_json::from_value(value.clone()).unwrap();
        let continuation: inference::StreamSubmitToolResultsGuided_Reply =
            serde_json::from_value(value).unwrap();
        for event in [response.event, guided.event, continuation.event] {
            assert_eq!(event.kind, "completed");
            assert_eq!(event.finish_reason.as_deref(), Some("stop"));
            assert_eq!(event.usage.unwrap().total_tokens, Some(15));
        }
    }

    #[test]
    fn catalog_profile_info_accepts_missing_license() {
        let profile: crate::aileron_Models::CatalogProfileInfo =
            serde_json::from_value(serde_json::json!({
                "profile_id": "old-daemon-profile",
                "model_id": "old-daemon-model",
                "llmfit_model_id": "",
                "runtime_id": "llm-vision-whisper",
                "tier": "balanced",
                "disk_size_gb": 1.0,
                "min_ram_gb": 1.0,
                "recommended_ram_gb": 1.0,
                "min_vram_gb": 0.0,
                "fit_score": 0.0,
                "use_case_fit_scores": [],
                "fit_level": "recommended",
                "recommended": true,
                "installing": false,
                "recommendation_reason": "test",
                "use_cases": ["language.extract"]
            }))
            .expect("missing optional catalog fields should decode from older daemons");

        assert_eq!(profile.spdx_license, None);
        assert!(profile.llmfit_provider.is_none());
        assert!(profile.supported_languages.is_none());
        assert!(profile.score_components.is_none());
    }

    #[hegel::test]
    fn catalog_profile_info_decodes_optional_license(tc: TestCase) {
        let include_license = tc.draw(gs::booleans());
        let license = tc.draw(gs::sampled_from(vec![
            "MIT".to_string(),
            "Apache-2.0".to_string(),
            "GPL-3.0-or-later".to_string(),
        ]));
        let mut value = serde_json::json!({
            "profile_id": "profile",
            "model_id": "model",
            "llmfit_model_id": "",
            "llmfit_provider": "",
            "parameter_count": "",
            "quantization": "",
            "context_length": 0,
            "release_date": "",
            "capabilities": [],
            "supported_languages": ["en"],
            "runtime_id": "llm-vision-whisper",
            "tier": "balanced",
            "disk_size_gb": 1.0,
            "min_ram_gb": 1.0,
            "recommended_ram_gb": 1.0,
            "min_vram_gb": 0.0,
            "fit_score": 0.0,
            "use_case_fit_scores": [],
            "fit_level": "recommended",
            "run_mode": "",
            "inference_runtime": "",
            "memory_required_gb": 0.0,
            "memory_available_gb": 0.0,
            "utilization_pct": 0.0,
            "estimated_tps": 0.0,
            "best_quant": "",
            "effective_context_length": 0,
            "fit_notes": [],
            "score_components": {
                "quality": 0.0,
                "speed": 0.0,
                "fit": 0.0,
                "context": 0.0
            },
            "recommended": true,
            "installing": false,
            "recommendation_reason": "test",
            "use_cases": ["language.extract"]
        });
        if include_license {
            value["spdx_license"] = serde_json::Value::String(license.clone());
        }

        let profile: crate::aileron_Models::CatalogProfileInfo =
            serde_json::from_value(value).expect("catalog profile should decode");

        assert_eq!(
            profile.spdx_license.as_deref(),
            include_license.then_some(license.as_str())
        );
        assert_eq!(profile.supported_languages, Some(vec!["en".to_string()]));
    }
}
