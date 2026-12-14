use std::collections::HashMap;
use std::sync::OnceLock;

use crate::hardware::Variant;
use crate::manifests::GgufDownload;
use llmfit_core::{
    Capability, LlmModel, ModelDatabase, ModelFit, ModelFormat, RunMode, SystemSpecs,
};

mod artifact_fit;
pub(crate) use artifact_fit::{ArtifactFit, task_score};

pub const VITS_RUNTIME_ID: &str = "tts-vits";
pub const SUPPORTED_LANGUAGES_OPTION: &str = "SUPPORTED_LANGUAGES";

static DATABASE: OnceLock<ModelDatabase> = OnceLock::new();

pub fn find(model_id: &str) -> Option<&'static LlmModel> {
    let database = DATABASE.get_or_init(ModelDatabase::embedded);
    let models = database.get_all_models();
    models
        .iter()
        .find(|model| model.name == model_id)
        .or_else(|| {
            let model_slug = canonical_slug(model_id);
            models
                .iter()
                .find(|model| canonical_slug(&model.name) == model_slug)
        })
}

pub fn all() -> &'static [LlmModel] {
    let database = DATABASE.get_or_init(ModelDatabase::embedded);
    database.get_all_models().as_slice()
}

pub(crate) fn pipeline_tag(model: &LlmModel) -> Option<&'static str> {
    DATABASE
        .get_or_init(ModelDatabase::embedded)
        .pipeline_tag(&model.name)
}

pub fn detect_system(memory_limit: &str) -> SystemSpecs {
    let mut system = SystemSpecs::detect();
    if let Ok(bytes) = crate::container::parse_memory_limit(memory_limit) {
        system.available_ram_gb = system.available_ram_gb.min(bytes as f64 / 1_073_741_824.0);
    }
    system
}

pub fn fit_score(model: &LlmModel, system: &SystemSpecs) -> f64 {
    ModelFit::analyze(model, system).score
}

pub fn is_supported_vits_tts(model: &LlmModel) -> bool {
    model.format == ModelFormat::Safetensors
        && model
            .architecture
            .as_deref()
            .is_some_and(|architecture| architecture.eq_ignore_ascii_case("vits"))
        && Capability::infer(model).contains(&Capability::Tts)
}

pub(crate) struct WhisperSnapshot<'a> {
    pub variant: &'a str,
    pub estimated_bytes: u64,
}

pub(crate) fn whisper_snapshot(model: &LlmModel) -> Option<WhisperSnapshot<'_>> {
    let variant = model.name.strip_prefix("openai/whisper-")?;
    if model.architecture.as_deref() != Some("whisper")
        || pipeline_tag(model) != Some("automatic-speech-recognition")
    {
        return None;
    }
    let estimated_bytes = match variant {
        "medium" => 539_212_467,
        "large-v3" => 1_081_140_203,
        "large-v3-turbo" => 574_041_195,
        _ => return None,
    };
    Some(WhisperSnapshot {
        variant,
        estimated_bytes,
    })
}

pub fn supported_languages_option(model: &LlmModel) -> Option<String> {
    let mut languages = model
        .languages
        .iter()
        .map(|language| language.trim().to_ascii_lowercase())
        .filter(|language| !language.is_empty())
        .collect::<Vec<_>>();
    languages.sort();
    languages.dedup();
    (!languages.is_empty()).then(|| languages.join(","))
}

pub(crate) struct StartupFitInputs {
    model: &'static LlmModel,
    download: GgufDownload,
    system: SystemSpecs,
}

impl StartupFitInputs {
    pub fn from_profile(profile: &crate::profiles::Profile, memory_limit: &str) -> Option<Self> {
        let (id, quant) = profile.fit_metadata();
        if id.is_empty() {
            return None;
        }
        let model = find(&id)?;
        let bytes = profile.gguf_bytes();
        if model.format != ModelFormat::Gguf && bytes.is_none() {
            return None;
        }
        Some(Self {
            model,
            download: GgufDownload {
                bytes,
                quant,
                ..Default::default()
            },
            system: detect_system(memory_limit),
        })
    }

    pub fn apply(
        &self,
        options: &mut HashMap<String, String>,
        variant: Variant,
    ) -> Option<ArtifactFit> {
        apply_llama_runtime_options(self.model, options, &self.system, variant, &self.download)
    }
}

pub(crate) fn apply_llama_runtime_options(
    model: &LlmModel,
    runtime_options: &mut HashMap<String, String>,
    system: &SystemSpecs,
    variant: Variant,
    download: &GgufDownload,
) -> Option<ArtifactFit> {
    let fit = ArtifactFit::estimate(model, download, system, variant, runtime_options)?;
    aileron_runtime::llama_options::apply_fit_defaults(
        runtime_options,
        fit.usable_context,
        fit.run_mode == RunMode::CpuOnly,
    );
    Some(fit)
}

fn canonical_slug(name: &str) -> String {
    name.split('/')
        .next_back()
        .unwrap_or(name)
        .to_ascii_lowercase()
        .replace(['-', '_', '.'], "")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_metadata_by_name() {
        let model = find("brain-bzh/reve-positions").expect("metadata exists");

        assert_eq!(model.min_ram_gb, 1.0);
        assert_eq!(model.recommended_ram_gb, 2.0);
    }

    #[test]
    fn finds_metadata_by_canonical_slug() {
        let model = find("google/gemma-4-E4B-it").expect("deduplicated metadata exists");

        assert_eq!(canonical_slug(&model.name), "gemma4e4bit");
    }

    #[test]
    fn finds_supported_vits_tts_metadata() {
        let model = all()
            .iter()
            .find(|model| is_supported_vits_tts(model))
            .expect("llmfit should include a supported VITS model");

        assert_eq!(model.format, ModelFormat::Safetensors);
        assert!(
            model
                .architecture
                .as_deref()
                .is_some_and(|architecture| architecture.eq_ignore_ascii_case("vits"))
        );
        assert!(Capability::infer(model).contains(&Capability::Tts));
    }

    #[test]
    fn supported_languages_are_normalized_and_stable() {
        let model = all()
            .iter()
            .find(|model| is_supported_vits_tts(model) && !model.languages.is_empty())
            .expect("supported VITS language metadata exists");
        let option = supported_languages_option(model).expect("language option");
        let values = option.split(',').collect::<Vec<_>>();

        assert!(values.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(
            values
                .iter()
                .all(|value| *value == value.to_ascii_lowercase())
        );
    }
}
