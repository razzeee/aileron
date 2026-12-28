use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

pub use aileron_varlink::SUPPORTED_USE_CASES;
use anyhow::{Context, Result, bail};
use llmfit_core::{Capability, LlmModel, ModelFormat, UseCase};
use serde::Deserialize;

use crate::hardware::Variant;
use crate::profiles::{Profile, RuntimeCandidate, RuntimeImage, RuntimeImageSource};

pub(crate) const LLAMA_RUNTIME_ID: &str = "llama-cpp";
pub(crate) const SYSTEMONE_RUNTIME_ID: &str = "systemone";

pub(crate) const WHISPER_RUNTIME_ID: &str = "whisper-cpp";
pub(crate) const COMBINED_RUNTIME_ID: &str = "llm-vision-whisper";
pub(crate) const WHISPER_USE_CASES: [&str; 2] = ["speech.transcribe", "speech.translate"];
pub(crate) const LLAMA_VISION_USE_CASES: [&str; 2] = ["vision.describe", "vision.ocr"];

pub(crate) fn decision_mode_matches_use_case(runtime_id: &str, use_case: &str) -> bool {
    (runtime_id == SYSTEMONE_RUNTIME_ID) == (use_case == "language.classify")
}

#[derive(Debug, Clone, Default)]
pub struct RuntimeManifestStore {
    runtimes: HashMap<String, RuntimeManifest>,
}

#[derive(Debug, Clone, Deserialize)]
struct RuntimeManifest {
    runtime_id: String,
    images: HashMap<String, String>,
    discovery: Option<Discovery>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum Discovery {
    Whisper(WhisperDiscovery),
    Llama {
        task_overrides: Vec<TaskOverride>,
    },
    Release {
        release: String,
        assets: Vec<ReleaseAsset>,
    },
}

#[derive(Debug, Clone, Deserialize)]
struct ReleaseAsset {
    name: String,
    profile_id: Option<String>,
    #[serde(default)]
    model_id: String,
    use_case: String,
    #[serde(default)]
    min_ram_gb: f64,
    #[serde(default)]
    specializations: Vec<String>,
    sha256: String,
    size_bytes: u64,
}

impl ReleaseAsset {
    fn manifest(&self, runtime: &str, release: &str) -> Result<ModelManifest> {
        let filename = match (runtime, self.use_case.as_str()) {
            ("vision-foundation", "vision.detect" | "vision.segment" | "vision.depth")
                if self.name.ends_with(".pt") =>
            {
                "model.pt"
            }
            (SYSTEMONE_RUNTIME_ID, "language.classify") if self.name.ends_with(".gguf") => {
                "model.gguf"
            }
            _ => bail!(
                "unsupported checkpoint {} for {runtime} task {}",
                self.name,
                self.use_case
            ),
        };
        if !valid_source_component(&self.name) || self.size_bytes == 0 {
            bail!("invalid checkpoint: {}", self.name);
        }
        let stem = filename_stem(&self.name);
        let profile_id = self.profile_id.clone().unwrap_or_else(|| {
            if runtime == SYSTEMONE_RUNTIME_ID {
                stem.to_ascii_lowercase().replace('_', "-")
            } else {
                stem.to_owned()
            }
        });
        validated_model_manifest(
            RawModelManifest {
                profile_id,
                model_id: self.model_id.clone(),
                runtime_id: runtime.into(),
                min_ram_gb: self.min_ram_gb,
                use_cases: vec![self.use_case.clone()],
                specializations: self.specializations.clone(),
                artifact: Some(ManifestArtifact {
                    role: "model".into(),
                    url: format!("{release}/{}", self.name),
                    filename: filename.into(),
                    sha256: self.sha256.clone(),
                    size_bytes: self.size_bytes,
                }),
                ..Default::default()
            },
            None,
        )
    }
}

#[derive(Debug, Clone, Deserialize)]
struct TaskOverride {
    models: Vec<String>,
    use_cases: Option<Vec<String>>,
    #[serde(default)]
    add_use_cases: Vec<String>,
    #[serde(default)]
    remove_use_cases: Vec<String>,
    gguf: Option<GgufSource>,
}

impl TaskOverride {
    fn explicit_tasks(&self) -> &[String] {
        self.use_cases.as_deref().unwrap_or(&self.add_use_cases)
    }

    fn removes(&self, task: &str) -> bool {
        self.remove_use_cases.iter().any(|removed| removed == task)
    }

    fn validate_tasks(&self) -> Result<()> {
        let has_deltas = !self.add_use_cases.is_empty() || !self.remove_use_cases.is_empty();
        if let Some(tasks) = &self.use_cases {
            if has_deltas {
                bail!("use_cases cannot be combined with add_use_cases or remove_use_cases");
            }
            if tasks.is_empty() {
                bail!("at least one use-case is required");
            }
        } else if !has_deltas && self.gguf.is_none() {
            bail!("task overrides require tasks or a GGUF source");
        }
        let mut seen = HashSet::new();
        for task in self.explicit_tasks().iter().chain(&self.remove_use_cases) {
            if !seen.insert(task) {
                bail!("duplicate or conflicting llama.cpp discovery task: {task}");
            }
            if !SUPPORTED_USE_CASES.contains(&task.as_str())
                || (!task.starts_with("language.")
                    && !LLAMA_VISION_USE_CASES.contains(&task.as_str()))
                || !decision_mode_matches_use_case(LLAMA_RUNTIME_ID, task)
            {
                bail!("unsupported llama.cpp discovery task: {task}");
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct GgufSource {
    pub repository: String,
    quantization: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct WhisperDiscovery {
    model_prefix: String,
    pub repository: String,
    filename: String,
    #[serde(flatten)]
    default: WhisperQuantization,
    #[serde(default)]
    quantization_overrides: Vec<WhisperOverride>,
    transcription_only_suffixes: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct WhisperOverride {
    variants: Vec<String>,
    #[serde(flatten)]
    encoding: WhisperQuantization,
}

#[derive(Debug, Clone, Deserialize)]
struct WhisperQuantization {
    quantization: String,
    bytes_per_weight: f64,
}

fn valid_source_component(s: &str) -> bool {
    valid_store_component(s)
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn validate_hf_repository(repository: &str) -> Result<()> {
    if !repository
        .split_once('/')
        .is_some_and(|(owner, repo)| valid_source_component(owner) && valid_source_component(repo))
    {
        bail!("discovery.repository must be a Hugging Face owner/repository");
    }
    Ok(())
}

impl WhisperDiscovery {
    fn encoding(&self, variant: &str) -> &WhisperQuantization {
        self.quantization_overrides
            .iter()
            .find(|group| group.variants.iter().any(|name| name == variant))
            .map_or(&self.default, |group| &group.encoding)
    }

    pub(crate) fn filename(&self, variant: &str) -> String {
        let quantization = &self.encoding(variant).quantization;
        self.filename
            .replace("{variant}", variant)
            .replace("{quantization}", &quantization.to_ascii_lowercase())
    }

    fn use_cases(&self, variant: &str) -> Vec<String> {
        if self
            .transcription_only_suffixes
            .iter()
            .any(|suffix| variant.ends_with(suffix))
        {
            vec!["speech.transcribe".into()]
        } else {
            WHISPER_USE_CASES.map(String::from).into()
        }
    }

    fn validate(&self) -> Result<()> {
        if !self
            .model_prefix
            .split_once('/')
            .is_some_and(|(owner, prefix)| {
                valid_store_component(owner) && valid_store_component(prefix)
            })
        {
            bail!("discovery.model_prefix must include the publisher and model prefix");
        }
        validate_hf_repository(&self.repository)?;
        let mut variants = HashSet::new();
        for group in &self.quantization_overrides {
            if group.variants.is_empty()
                || group
                    .variants
                    .iter()
                    .any(|variant| !valid_whisper_variant(variant) || !variants.insert(variant))
            {
                bail!("invalid or duplicate Whisper quantization override variant");
            }
        }
        for encoding in std::iter::once(&self.default).chain(
            self.quantization_overrides
                .iter()
                .map(|group| &group.encoding),
        ) {
            if !valid_source_component(&encoding.quantization) || encoding.bytes_per_weight <= 0.0 {
                bail!("invalid discovery quantization or bytes_per_weight");
            }
        }
        if !self.filename.contains("{variant}")
            || !valid_source_component(&self.filename("variant"))
        {
            bail!("invalid discovery filename pattern");
        }
        for suffix in &self.transcription_only_suffixes {
            validate_non_empty("discovery.transcription_only_suffixes[]", suffix)?;
        }
        Ok(())
    }
}

fn valid_whisper_variant(variant: &str) -> bool {
    !variant.is_empty()
        && variant
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
}

#[derive(Debug, Clone, Deserialize, serde::Serialize)]
pub struct ModelManifest {
    pub profile_id: String,
    pub model_id: String,
    #[serde(default)]
    pub llmfit_model_id: String,
    pub runtime_id: String,
    #[serde(default)]
    pub runtime_options: HashMap<String, String>,
    #[serde(default)]
    pub tier: String,
    #[serde(default)]
    pub disk_size_gb: f64,
    #[serde(default)]
    pub min_ram_gb: f64,
    #[serde(default)]
    pub runtime_images: Vec<RuntimeImage>,
    pub use_cases: Vec<String>,
    #[serde(default)]
    pub specializations: Vec<String>,
    #[serde(default)]
    pub artifacts: Vec<ManifestArtifact>,
}

#[derive(Debug, Clone, Deserialize, serde::Serialize)]
pub struct ManifestArtifact {
    #[serde(default)]
    pub role: String,
    pub url: String,
    #[serde(default)]
    pub filename: String,
    pub sha256: String,
    #[serde(default)]
    pub size_bytes: u64,
}

pub(crate) fn artifact_size_bytes(artifacts: &[ManifestArtifact]) -> Result<u64> {
    artifacts
        .iter()
        .try_fold(0u64, |sum, artifact| sum.checked_add(artifact.size_bytes))
        .filter(|sum| i64::try_from(*sum).is_ok())
        .context("combined artifact size exceeds the supported byte count")
}

impl ManifestArtifact {
    pub(crate) fn shard_name(&self) -> std::borrow::Cow<'_, str> {
        use aileron_runtime::gguf::ShardName;
        if !ShardName::requires_siblings(&self.filename)
            && let Some(source) = decoded_artifact_filename(&self.url)
            && ShardName::requires_siblings(&source)
        {
            return source;
        }
        std::borrow::Cow::Borrowed(&self.filename)
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
struct RawModelManifest {
    #[serde(default)]
    profile_id: String,
    #[serde(default)]
    model_id: String,
    #[serde(default)]
    llmfit_model_id: String,
    #[serde(default)]
    runtime_id: String,
    #[serde(default)]
    runtime_options: HashMap<String, String>,
    #[serde(default)]
    tier: String,
    #[serde(default)]
    disk_size_gb: f64,
    #[serde(default)]
    min_ram_gb: f64,
    #[serde(default)]
    runtime_images: Vec<RuntimeImage>,
    #[serde(default)]
    use_cases: Vec<String>,
    #[serde(default)]
    specializations: Vec<String>,
    #[serde(default)]
    artifact: Option<ManifestArtifact>,
    #[serde(default)]
    artifacts: Vec<ManifestArtifact>,
}

impl ModelManifest {
    pub fn into_profile(self, artifact_path: PathBuf) -> crate::profiles::Profile {
        crate::profiles::Profile {
            discovery_repo: None,
            gguf_quantization: GgufDownload::from_artifacts(&self.artifacts).and_then(|d| d.quant),
            profile_id: self.profile_id,
            model_id: self.model_id,
            llmfit_model_id: self.llmfit_model_id,
            runtime_id: self.runtime_id,
            runtime_options: self.runtime_options,
            artifact_path,
            runtime_images: self.runtime_images,
            runtime_image_source: RuntimeImageSource::LegacyHints,
            use_cases: self.use_cases,
            specializations: self.specializations,
            artifact_hashes: self
                .artifacts
                .into_iter()
                .map(|artifact| crate::profiles::ArtifactHash {
                    role: artifact.role,
                    filename: artifact.filename,
                    sha256: artifact.sha256,
                })
                .collect(),
            installed_at: chrono::Utc::now().to_rfc3339(),
            source: "user".to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct RuntimeManifestInfo {
    pub runtime_id: String,
    pub variants: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct CatalogProfileInfo {
    pub profile_id: String,
    pub gguf: Option<GgufDownload>,
    pub quantization_override: Option<String>,
    pub runtime_images: Vec<RuntimeImage>,
    pub model_id: String,
    pub llmfit_model_id: String,
    pub runtime_id: String,
    pub runtime_options: HashMap<String, String>,
    pub tier: String,
    pub disk_size_gb: f64,
    pub min_ram_gb: f64,
    pub use_cases: Vec<String>,
    pub specializations: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct GgufDownload {
    pub model_sha256: Option<String>,
    pub model_bytes: u64,
    pub missing_model_bytes: bool,
    pub known_companion_bytes: u64,
    pub quant: Option<String>,
    pub bytes: Option<u64>,
}

impl GgufDownload {
    pub(crate) fn from_artifacts(artifacts: &[ManifestArtifact]) -> Option<Self> {
        let model = artifacts.iter().find(|a| a.role == "model")?;
        let url = reqwest::Url::parse(&model.url).ok()?;
        let filename = url.path_segments()?.next_back()?;
        if !filename.to_ascii_lowercase().ends_with(".gguf") && !model.filename.ends_with(".gguf") {
            return None;
        }
        let quant = gguf_quantization(
            &percent_encoding::percent_decode_str(url.path()).decode_utf8_lossy(),
        )
        .or_else(|| gguf_quantization(&model.filename));
        let bytes = artifacts.iter().try_fold(0u64, |sum, artifact| {
            (artifact.size_bytes > 0)
                .then(|| sum.checked_add(artifact.size_bytes))
                .flatten()
        });
        let model_shard = aileron_runtime::gguf::ShardName::parse(&model.filename);
        let mut model_bytes = 0u64;
        let mut missing_model_bytes = false;
        let mut known_companion_bytes = 0u64;
        for artifact in artifacts {
            let is_model = artifact.filename == model.filename
                || model_shard.as_ref().is_some_and(|first| {
                    aileron_runtime::gguf::ShardName::parse(&artifact.filename).is_some_and(
                        |part| part.prefix == first.prefix && part.total == first.total,
                    )
                });
            if is_model {
                model_bytes = model_bytes.checked_add(artifact.size_bytes)?;
                missing_model_bytes |= artifact.size_bytes == 0;
            } else {
                known_companion_bytes = known_companion_bytes.checked_add(artifact.size_bytes)?;
            }
        }
        Some(Self {
            quant,
            bytes,
            model_sha256: Some(model.sha256.clone()),
            model_bytes,
            missing_model_bytes,
            known_companion_bytes,
        })
    }
}

fn is_artifact_quant(label: &str) -> bool {
    static CATALOG_QUANTS: std::sync::OnceLock<HashSet<String>> = std::sync::OnceLock::new();
    llmfit_core::models::quant_is_recognized(label)
        || llmfit_core::models::is_gguf_quant_label(
            label.trim_start_matches("UD-").trim_start_matches('I'),
        )
        || CATALOG_QUANTS
            .get_or_init(|| {
                crate::llmfit_metadata::all()
                    .iter()
                    .filter(|m| m.format == ModelFormat::Gguf)
                    .map(|m| m.quantization.to_ascii_uppercase())
                    .collect()
            })
            .contains(label)
}

pub(crate) fn gguf_quantization(filename: &str) -> Option<String> {
    let mut parts = filename.rsplit('/');
    let filename = parts.next()?;
    let stem = aileron_runtime::gguf::ShardName::model_stem(filename)
        .unwrap_or_default()
        .to_ascii_uppercase();
    for (start, _) in stem.char_indices() {
        if start > 0 && !matches!(stem.as_bytes()[start - 1], b'_' | b'-' | b'.') {
            continue;
        }
        let suffix = &stem[start..];
        if let Some(quant) = parse_quant_label(suffix) {
            return Some(quant);
        }
    }
    parts.find_map(|part| parse_quant_label(&part.to_ascii_uppercase()))
}

fn parse_quant_label(suffix: &str) -> Option<String> {
    let (prefix, suffix) = suffix
        .strip_prefix("UD-")
        .map_or(("", suffix), |q| ("UD-", q));
    // GGUF publishers use both Q4_K_M and Q4-K-M. Only fold
    // separators inside the label, leaving filename qualifiers alone.
    let mut components = suffix.split(['-', '.']);
    let mut label = components.next()?.to_string();
    for part in components.take_while(|p| {
        matches!(
            *p,
            "0" | "1" | "K" | "S" | "M" | "L" | "XS" | "XXS" | "XL" | "NL" | "BN"
        )
    }) {
        label.push('_');
        label.push_str(part);
    }
    let field = label.as_str();
    let field = field
        .rsplit_once("_V")
        .filter(|(_, version)| !version.is_empty() && version.bytes().all(|b| b.is_ascii_digit()))
        .map_or(field, |(quant, _)| quant);
    if is_artifact_quant(field) {
        return Some(format!("{prefix}{field}"));
    }
    None
}

impl RuntimeManifestStore {
    fn llama_override(&self, model: &LlmModel) -> Option<&TaskOverride> {
        let Discovery::Llama { task_overrides } =
            self.runtimes.get(LLAMA_RUNTIME_ID)?.discovery.as_ref()?
        else {
            return None;
        };
        task_overrides
            .iter()
            .find(|group| group.models.contains(&model.name))
    }

    pub(crate) fn gguf_source(&self, model: &LlmModel) -> Option<&GgufSource> {
        self.llama_override(model)?.gguf.as_ref()
    }

    pub(crate) fn prefers_projector(&self, model: &LlmModel) -> bool {
        model.capabilities.contains(&Capability::Vision)
            && self.llama_override(model).is_none_or(|group| {
                group.use_cases.is_none()
                    && !has_vision_tasks(&group.add_use_cases)
                    && LLAMA_VISION_USE_CASES
                        .iter()
                        .any(|task| !group.removes(task))
            })
    }

    pub(crate) fn model_quantization<'a>(&'a self, model: &'a LlmModel) -> &'a str {
        self.gguf_source(model)
            .map_or(&model.quantization, |source| &source.quantization)
    }

    pub(crate) fn requires_projector(&self, model: &LlmModel) -> bool {
        self.llama_override(model).is_some_and(|group| {
            has_vision_tasks(group.explicit_tasks())
                || (self.prefers_projector(model)
                    && generated_llmfit_use_cases(model, self, false).is_empty())
        })
    }

    pub(crate) fn whisper_model<'a>(
        &self,
        model: &'a LlmModel,
    ) -> Option<(&WhisperDiscovery, &'a str)> {
        let Discovery::Whisper(rule) = self.runtimes.get(WHISPER_RUNTIME_ID)?.discovery.as_ref()?
        else {
            return None;
        };
        let variant = model.name.strip_prefix(&rule.model_prefix)?;
        (model.architecture.as_deref() == Some("whisper")
            && crate::llmfit_metadata::pipeline_tag(model) == Some("automatic-speech-recognition")
            && valid_whisper_variant(variant))
        .then_some((rule, variant))
    }

    pub fn load() -> Result<Self> {
        Self::load_from_dirs(manifest_dirs())
    }

    pub fn load_from_dirs(dirs: Vec<PathBuf>) -> Result<Self> {
        let mut runtimes = HashMap::new();
        for dir in dirs {
            let runtimes_dir = dir.join("runtimes");
            if !runtimes_dir.exists() {
                continue;
            }

            for entry in std::fs::read_dir(&runtimes_dir)
                .with_context(|| format!("read {}", runtimes_dir.display()))?
            {
                let entry = entry?;
                let path = entry.path();
                if path.extension().and_then(|s| s.to_str()) != Some("json") {
                    continue;
                }
                let data = std::fs::read(&path)
                    .with_context(|| format!("read runtime manifest {}", path.display()))?;
                let runtime = parse_runtime_manifest_json_bytes(&data)
                    .with_context(|| format!("parse runtime manifest {}", path.display()))?;
                runtimes.insert(runtime.runtime_id.clone(), runtime);
            }
        }

        Ok(Self { runtimes })
    }

    pub fn resolve(&self, runtime_id: &str, detected: Variant) -> Option<&str> {
        self.resolve_candidates(runtime_id, detected)
            .into_iter()
            .next()
    }

    pub fn resolve_candidates(&self, runtime_id: &str, detected: Variant) -> Vec<&str> {
        let Some(runtime) = self.runtimes.get(runtime_id) else {
            return Vec::new();
        };
        self.resolve_runtime_candidates(runtime_id, detected)
            .into_iter()
            .map(|candidate| {
                runtime
                    .images
                    .get(candidate.variant.as_tag())
                    .map(String::as_str)
                    .expect("runtime candidate came from manifest image")
            })
            .collect()
    }

    pub fn resolve_runtime_candidates(
        &self,
        runtime_id: &str,
        detected: Variant,
    ) -> Vec<RuntimeCandidate> {
        let Some(runtime) = self.runtimes.get(runtime_id) else {
            return Vec::new();
        };
        let mut candidates = Vec::new();
        for variant_tag in detected.fallback_tags() {
            let Some(variant) = Variant::from_tag(variant_tag) else {
                continue;
            };
            if let Some(image_ref) = runtime.images.get(*variant_tag).cloned()
                && !candidates.iter().any(|candidate: &RuntimeCandidate| {
                    candidate.variant == variant && candidate.image_ref == image_ref
                })
            {
                candidates.push(RuntimeCandidate { variant, image_ref });
            }
        }
        candidates
    }

    pub(crate) fn candidates_for_images(
        &self,
        runtime_id: &str,
        images: &[RuntimeImage],
        detected: Variant,
    ) -> Vec<RuntimeCandidate> {
        let candidates = self.resolve_runtime_candidates(runtime_id, detected);
        if candidates.is_empty() {
            crate::profiles::runtime_candidates(images, detected)
        } else {
            candidates
        }
    }

    pub fn images_for(&self, runtime_id: &str) -> Vec<RuntimeImage> {
        let runtime = match self.runtimes.get(runtime_id) {
            Some(runtime) => runtime,
            None => return Vec::new(),
        };
        let mut images: Vec<_> = runtime
            .images
            .iter()
            .map(|(variant, image_ref)| RuntimeImage {
                variant: variant.clone(),
                image_ref: image_ref.clone(),
            })
            .collect();
        images.sort_by(|a, b| a.variant.cmp(&b.variant));
        images
    }

    pub fn candidates_for_profile(
        &self,
        profile: &crate::profiles::Profile,
        detected: Variant,
    ) -> Vec<RuntimeCandidate> {
        let mut candidates =
            self.candidates_for_images(&profile.runtime_id, &profile.runtime_images, detected);
        if profile.source == "system"
            && matches!(
                profile.runtime_id.as_str(),
                LLAMA_RUNTIME_ID | WHISPER_RUNTIME_ID
            )
        {
            candidates.extend(self.resolve_runtime_candidates(COMBINED_RUNTIME_ID, detected));
            let order = detected.fallback_tags();
            candidates.sort_by_key(|candidate| {
                order
                    .iter()
                    .position(|tag| *tag == candidate.variant.as_tag())
            });
        }
        candidates
    }

    pub(crate) fn record_runtime_images(&self, profile: &mut crate::profiles::Profile) {
        if let Some(catalog) = self.runtimes.get(&profile.runtime_id) {
            let catalog_supports = |variant: Variant| {
                variant
                    .fallback_tags()
                    .iter()
                    .any(|tag| catalog.images.contains_key(*tag))
            };
            profile.runtime_images.retain(|hint| {
                Variant::from_tag(&hint.variant).is_some_and(|variant| !catalog_supports(variant))
            });
            profile
                .runtime_images
                .extend(self.images_for(&profile.runtime_id));
        }
        profile.runtime_image_source = RuntimeImageSource::Recorded;
    }

    pub(crate) fn local_candidates_for_profile(
        &self,
        profile: &crate::profiles::Profile,
        detected: Variant,
    ) -> Vec<RuntimeCandidate> {
        if profile.runtime_image_source == RuntimeImageSource::Recorded {
            return profile.runtime_candidates(detected);
        }
        self.legacy_local_candidates(profile, detected)
    }

    fn legacy_local_candidates(
        &self,
        profile: &crate::profiles::Profile,
        detected: Variant,
    ) -> Vec<RuntimeCandidate> {
        let mut local = Vec::new();
        for candidate in self.candidates_for_profile(profile, detected) {
            let legacy =
                legacy_tag(&candidate.image_ref, candidate.variant.as_tag()).and_then(|name| {
                    let catalog_has_ref = |id: &str| {
                        self.runtimes
                            .get(id)?
                            .images
                            .get(candidate.variant.as_tag())
                    };
                    let in_catalog = catalog_has_ref(&profile.runtime_id)
                        == Some(&candidate.image_ref)
                        || (profile.source == "system"
                            && catalog_has_ref(COMBINED_RUNTIME_ID) == Some(&candidate.image_ref));
                    if !in_catalog {
                        return None;
                    }
                    Some(RuntimeCandidate {
                        variant: candidate.variant,
                        image_ref: name.to_owned(),
                    })
                });
            local.push(candidate);
            local.extend(legacy);
        }
        local
    }

    pub fn all(&self) -> Vec<RuntimeManifestInfo> {
        let mut runtimes: Vec<_> = self
            .runtimes
            .values()
            .map(|runtime| {
                let mut variants: Vec<_> = runtime.images.keys().cloned().collect();
                variants.sort();
                RuntimeManifestInfo {
                    runtime_id: runtime.runtime_id.clone(),
                    variants,
                }
            })
            .collect();
        runtimes.sort_by(|a, b| a.runtime_id.cmp(&b.runtime_id));
        runtimes
    }
}

pub fn manifest_dirs() -> Vec<PathBuf> {
    if let Ok(paths) = std::env::var("AILERON_MANIFEST_DIRS") {
        return std::env::split_paths(&paths).collect();
    }

    let mut dirs = Vec::new();
    if let Ok(data_home) = std::env::var("AILERON_DATA_HOME") {
        dirs.push(PathBuf::from(data_home).join("aileron").join("manifests"));
    } else if let Ok(data_home) = std::env::var("XDG_DATA_HOME") {
        dirs.push(PathBuf::from(data_home).join("aileron").join("manifests"));
    } else if let Ok(home) = std::env::var("HOME") {
        dirs.push(
            PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("aileron")
                .join("manifests"),
        );
    }

    dirs.push(PathBuf::from("/etc/aileron/manifests"));
    dirs.push(PathBuf::from("/usr/share/aileron/manifests"));
    dirs.push(PathBuf::from("manifests"));
    dirs
}

pub fn find_model_manifest(profile_id: &str) -> Result<Option<ModelManifest>> {
    find_model_manifest_in_dirs(profile_id, manifest_dirs())
}

fn find_model_manifest_in_dirs(
    profile_id: &str,
    dirs: Vec<PathBuf>,
) -> Result<Option<ModelManifest>> {
    validate_profile_id(profile_id)?;
    Ok(load_pinned_manifests(&dirs)?
        .into_iter()
        .find(|m| m.profile_id == profile_id))
}

pub(crate) fn load_pinned_manifests(dirs: &[PathBuf]) -> Result<Vec<ModelManifest>> {
    pinned_manifests(dirs, &RuntimeManifestStore::load_from_dirs(dirs.to_vec())?)
}

pub(crate) fn pinned_manifests(
    dirs: &[PathBuf],
    runtimes: &RuntimeManifestStore,
) -> Result<Vec<ModelManifest>> {
    let mut manifests = Vec::new();
    for dir in dirs {
        manifests.extend(
            catalog_manifests_in(dir)?
                .into_iter()
                .map(|(_, manifest)| manifest),
        );
    }
    let pinned: HashSet<_> = manifests.iter().map(|m| m.profile_id.clone()).collect();
    let mut release_ids = HashSet::new();
    for runtime in runtimes.runtimes.values() {
        let Some(Discovery::Release { release, assets }) = &runtime.discovery else {
            continue;
        };
        for asset in assets {
            let manifest = asset.manifest(&runtime.runtime_id, release)?;
            if !pinned.contains(&manifest.profile_id) {
                if !release_ids.insert(manifest.profile_id.clone()) {
                    bail!("conflicting release profile: {}", manifest.profile_id);
                }
                manifests.push(manifest);
            }
        }
    }
    Ok(manifests)
}

#[cfg(test)]
pub(crate) fn read_model_manifest_path(path: &std::path::Path) -> Result<ModelManifest> {
    read_catalog_manifest(path)?.with_context(|| {
        format!(
            "no model artifacts or recognized metadata in {}",
            path.display()
        )
    })
}

fn catalog_manifests_in(dir: &std::path::Path) -> Result<Vec<(PathBuf, ModelManifest)>> {
    let models = dir.join("models");
    let mut manifests = Vec::new();
    if models.is_dir() {
        for entry in
            std::fs::read_dir(&models).with_context(|| format!("read {}", models.display()))?
        {
            let path = entry?.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            match read_catalog_manifest(&path) {
                Ok(Some(manifest)) => manifests.push((path, manifest)),
                Ok(None) => (),
                Err(error) => {
                    tracing::warn!("Skipping catalog manifest {}: {error:#}", path.display())
                }
            }
        }
    }
    manifests.sort_by_key(|(path, manifest)| {
        (
            path.file_stem() != Some(manifest.profile_id.as_ref()),
            path.clone(),
        )
    });
    Ok(manifests)
}

fn read_catalog_manifest(path: &std::path::Path) -> Result<Option<ModelManifest>> {
    let data = std::fs::read_to_string(path)
        .with_context(|| format!("read model manifest {}", path.display()))?;
    let profile_id_hint = path.file_stem().and_then(|stem| stem.to_str());
    let raw: RawModelManifest = serde_json::from_str(&data)
        .with_context(|| format!("parse model manifest {}", path.display()))?;
    if raw.artifact.is_none()
        && raw.artifacts.is_empty()
        && !raw.llmfit_model_id.is_empty()
        && crate::llmfit_metadata::find(&raw.llmfit_model_id).is_none()
    {
        return Ok(None);
    }
    validated_model_manifest(raw, profile_id_hint)
        .map(Some)
        .with_context(|| format!("parse model manifest {}", path.display()))
}

pub fn list_catalog_profiles() -> Result<Vec<CatalogProfileInfo>> {
    list_catalog_profiles_in_dirs(
        manifest_dirs(),
        &HashMap::new(),
        &RuntimeManifestStore::load()?,
    )
}

pub(crate) fn list_catalog_profiles_in_dirs(
    dirs: Vec<PathBuf>,
    installed: &HashMap<String, crate::profiles::Profile>,
    runtimes: &RuntimeManifestStore,
) -> Result<Vec<CatalogProfileInfo>> {
    let mut profiles = Vec::new();
    let mut seen_profile_ids = HashSet::new();
    let mut seen_llmfit_model_ids = HashSet::new();
    for manifest in pinned_manifests(&dirs, runtimes)? {
        if !seen_profile_ids.insert(manifest.profile_id.clone()) {
            continue;
        }
        let disk_size_gb = manifest_disk_size_gb(&manifest);
        if !manifest.llmfit_model_id.is_empty() {
            seen_llmfit_model_ids.insert(manifest.llmfit_model_id.clone());
        }
        profiles.push(CatalogProfileInfo {
            gguf: GgufDownload::from_artifacts(&manifest.artifacts),
            quantization_override: None,
            runtime_images: manifest.runtime_images,
            profile_id: manifest.profile_id,
            model_id: manifest.model_id,
            llmfit_model_id: manifest.llmfit_model_id,
            runtime_id: manifest.runtime_id,
            runtime_options: manifest.runtime_options,
            tier: manifest.tier,
            disk_size_gb,
            min_ram_gb: manifest.min_ram_gb,
            use_cases: manifest.use_cases,
            specializations: manifest.specializations,
        });
    }
    for model in crate::llmfit_metadata::all() {
        let Some(mut profile) = generated_catalog_profile_from_model(model, runtimes) else {
            continue;
        };
        if seen_profile_ids.contains(&profile.profile_id)
            || seen_llmfit_model_ids.contains(&profile.llmfit_model_id)
        {
            continue;
        }
        if let Some(download) = &mut profile.gguf
            && let Some(saved) = installed
                .get(&profile.profile_id)
                .or_else(|| installed_gguf_alias(model, installed, &seen_profile_ids, runtimes))
        {
            profile.profile_id.clone_from(&saved.profile_id);
            profile.model_id.clone_from(&saved.model_id);
            if let Some(quant) = saved.installed_quant(None) {
                profile.disk_size_gb = model.estimate_disk_gb(&quant) * 1e9 / 1_073_741_824.0;
                download.quant = Some(quant);
            }
        }
        profiles.push(profile);
    }
    profiles.sort_by(|a, b| a.profile_id.cmp(&b.profile_id));
    profiles.dedup_by(|a, b| a.profile_id == b.profile_id);
    Ok(profiles)
}

fn installed_gguf_alias<'a>(
    model: &LlmModel,
    installed: &'a HashMap<String, Profile>,
    pinned: &HashSet<String>,
    runtimes: &RuntimeManifestStore,
) -> Option<&'a Profile> {
    let mut matches = installed.values().filter(|saved| {
        saved.llmfit_model_id == model.name
            && saved.runtime_id == LLAMA_RUNTIME_ID
            && saved.source == "user"
            && !pinned.contains(&saved.profile_id)
            && if saved.discovery_repo.is_some() {
                discovery_source(saved, pinned, runtimes).is_ok()
            } else {
                gguf_aliases(model, runtimes).any(|id| id == saved.profile_id)
            }
    });
    let saved = matches.next()?;
    matches.next().is_none().then_some(saved)
}

pub(crate) fn discovery_repos<'a>(
    model: &'a LlmModel,
    runtimes: &'a RuntimeManifestStore,
) -> Vec<&'a str> {
    if let Some((rule, _)) = runtimes.whisper_model(model) {
        vec![&rule.repository]
    } else if let Some(source) = runtimes.gguf_source(model) {
        vec![&source.repository]
    } else {
        let mut sources: Vec<_> = model.gguf_sources.iter().collect();
        if runtimes.prefers_projector(model) || runtimes.requires_projector(model) {
            sources.sort_by_key(|source| match source.has_mmproj {
                Some(true) => 0,
                None => 1,
                Some(false) => 2,
            });
        }
        sources
            .into_iter()
            .map(|source| source.repo.as_str())
            .collect()
    }
}

fn approved_discovery_source<'a>(
    profile: &'a Profile,
    pinned: &HashSet<String>,
    runtimes: &RuntimeManifestStore,
) -> Option<(&'a str, &'static LlmModel)> {
    let repo = profile.discovery_repo.as_deref()?;
    if profile.source != "user"
        || pinned.contains(&profile.profile_id)
        || profile.artifact_hashes.is_empty()
    {
        return None;
    }
    let model = crate::llmfit_metadata::find(&profile.llmfit_model_id)?;
    (discovery_repos(model, runtimes).contains(&repo)
        || (runtimes.gguf_source(model).is_some()
            && model.gguf_sources.iter().any(|source| source.repo == repo)))
    .then_some((repo, model))
}

pub(crate) fn discovery_source<'a>(
    profile: &'a Profile,
    pinned: &HashSet<String>,
    runtimes: &RuntimeManifestStore,
) -> Result<(&'a str, &'static LlmModel)> {
    let (repo, model) = approved_discovery_source(profile, pinned, runtimes)
        .context("Only models installed through discovery can be updated.")?;
    // A previous llmfit default is an identity only for the recorded install.
    // Never expose arbitrary quantizations as new installation targets.
    let matches_id = if profile.runtime_id == LLAMA_RUNTIME_ID {
        gguf_aliases(model, runtimes).any(|id| id == profile.profile_id)
            || profile
                .installed_quant(None)
                .is_some_and(|quant| gguf_ids(model, &quant).any(|id| id == profile.profile_id))
    } else {
        generated_llmfit_profile_id(model, runtimes).as_deref() == Some(&profile.profile_id)
    };
    if !matches_id
        || model.name != profile.llmfit_model_id
        || generated_profile_runtime_id(model, runtimes) != Some(profile.runtime_id.as_str())
    {
        bail!("The installed model is no longer in the catalog.");
    }
    Ok((repo, model))
}

pub(crate) fn refresh_discovered_tasks(
    profile: &mut Profile,
    pinned: &HashSet<String>,
    runtimes: &RuntimeManifestStore,
) {
    let Ok((_, model)) = discovery_source(profile, pinned, runtimes) else {
        return;
    };

    // Discovery records hashes only after verifying the download. Do not infer
    // capabilities from untracked files that happen to be in the model directory.
    let installed = |artifact: &crate::profiles::ArtifactHash| {
        validate_sha256(&artifact.sha256).is_ok()
            && validate_filename_component("artifact filename", &artifact.filename).is_ok()
            && profile
                .artifact_path
                .join(&artifact.filename)
                .metadata()
                .is_ok_and(|file| file.is_file() && file.len() > 0)
    };
    if !profile
        .artifact_hashes
        .iter()
        .any(|a| a.role == "model" && installed(a))
        || profile
            .artifact_hashes
            .iter()
            .any(|a| a.role.starts_with("model_shard_") && !installed(a))
    {
        return;
    }
    let projector = profile
        .artifact_hashes
        .iter()
        .any(|a| a.role == "mmproj" && a.filename == "mmproj.gguf" && installed(a));
    profile.use_cases = generated_llmfit_use_cases(model, runtimes, projector);
    if !projector {
        profile
            .use_cases
            .retain(|task| !LLAMA_VISION_USE_CASES.contains(&task.as_str()));
    }
    profile.runtime_options.remove("VISION_HANDLER");
    profile
        .runtime_options
        .extend(generated_runtime_options(model, &profile.use_cases));
}

pub(crate) fn find_generated_llmfit_catalog_model(
    profile_id: &str,
    runtimes: &RuntimeManifestStore,
) -> Option<&'static LlmModel> {
    let models = crate::llmfit_metadata::all()
        .iter()
        .filter(|model| generated_profile_runtime_id(model, runtimes).is_some());
    if let Some(model) = models
        .clone()
        .find(|model| generated_llmfit_profile_id(model, runtimes).as_deref() == Some(profile_id))
    {
        return Some(model);
    }
    let mut aliases = models.filter(|model| {
        model.format == ModelFormat::Gguf
            && gguf_aliases(model, runtimes).any(|id| id == profile_id)
    });
    let model = aliases.next()?;
    aliases.next().is_none().then_some(model)
}

pub(crate) fn generated_llmfit_model_manifest(
    profile_id: &str,
    artifacts: Vec<ManifestArtifact>,
    runtimes: &RuntimeManifestStore,
) -> Result<ModelManifest> {
    let model = find_generated_llmfit_catalog_model(profile_id, runtimes)
        .ok_or_else(|| anyhow::anyhow!("generated catalog profile not found: {profile_id}"))?;
    generated_manifest_for_model(model, profile_id, artifacts, runtimes)
}

pub(crate) fn generated_manifest_for_model(
    model: &LlmModel,
    profile_id: &str,
    artifacts: Vec<ManifestArtifact>,
    runtimes: &RuntimeManifestStore,
) -> Result<ModelManifest> {
    if artifacts.is_empty() {
        bail!("generated catalog profile requires at least one artifact");
    }
    let disk_size_gb = artifact_size_bytes(&artifacts)? as f64 / 1_073_741_824.0;
    let use_cases = generated_llmfit_use_cases(
        model,
        runtimes,
        artifacts.iter().any(|a| a.role == "mmproj"),
    );
    let mut runtime_options = generated_runtime_options(model, &use_cases);
    if let Some(first) = artifacts.iter().find(|a| {
        a.role == "model" && a.filename != "model.gguf" && model.format == ModelFormat::Gguf
    }) {
        runtime_options.insert("MODEL_PATH".into(), format!("/model/{}", first.filename));
    }
    let manifest = ModelManifest {
        profile_id: profile_id.to_string(),
        model_id: profile_id.to_string(),
        llmfit_model_id: model.name.clone(),
        runtime_id: generated_profile_runtime_id(model, runtimes)
            .expect("generated model compatibility was checked")
            .to_string(),
        runtime_options,
        tier: catalog_tier(Some(model), model.min_ram_gb).to_string(),
        disk_size_gb,
        min_ram_gb: model.min_ram_gb,
        runtime_images: Vec::new(),
        use_cases,
        specializations: Vec::new(),
        artifacts,
    };
    validate_use_cases(&manifest.use_cases)?;
    validate_artifacts(&manifest)?;
    Ok(manifest)
}

#[derive(Clone, Default, Deserialize, serde::Serialize)]
pub(crate) struct ShardSource {
    stem: Option<String>,
    quantization: Option<String>,
}

impl ShardSource {
    pub(crate) fn from_path(path: &str) -> Self {
        Self {
            stem: aileron_runtime::gguf::ShardName::parse(path)
                .map(|s| s.prefix.rsplit('/').next().unwrap_or(s.prefix).to_owned()),
            quantization: gguf_quantization(path),
        }
    }

    pub(crate) fn check(&mut self, other: Self) -> Result<()> {
        if let Some(stem) = other.stem {
            if self.stem.as_ref().is_some_and(|known| known != &stem) {
                bail!("different source models in GGUF shard set: {stem}");
            }
            self.stem = Some(stem);
        }
        if let Some(quant) = other.quantization {
            if self
                .quantization
                .as_ref()
                .is_some_and(|known| known != &quant)
            {
                bail!("different quantizations in GGUF shard set: {quant}");
            }
            self.quantization = Some(quant);
        }
        Ok(())
    }

    pub(crate) fn declared_quantization(url: &reqwest::Url) -> Self {
        let declared =
            Self::from_path(&percent_encoding::percent_decode_str(url.path()).decode_utf8_lossy());
        Self {
            stem: None,
            ..declared
        }
    }
}

fn container_path(p: &str) -> PathBuf {
    let mut path = PathBuf::from("/");
    for component in std::path::Path::new(p).components() {
        if component == std::path::Component::ParentDir {
            path.pop();
        } else {
            path.push(component);
        }
    }
    path
}

fn validate_artifacts(manifest: &ModelManifest) -> Result<()> {
    use aileron_runtime::gguf::ShardName;

    #[derive(Default)]
    struct ShardSet {
        parts: HashSet<usize>,
        source: ShardSource,
    }

    let artifacts = &manifest.artifacts;
    let llama = crate::container::runtime_supports_llama_runtime_options(&manifest.runtime_id);
    artifact_size_bytes(artifacts)?;
    let mut artifact_roles = HashSet::new();
    let mut artifact_filenames = HashSet::new();
    let mut shard_sets = HashMap::new();
    for artifact in artifacts {
        validate_artifact(artifact)?;
        if !artifact.role.is_empty() && !artifact_roles.insert(artifact.role.as_str()) {
            bail!("duplicate artifact role: {}", artifact.role);
        }
        if !artifact_filenames.insert(artifact.filename.as_str()) {
            bail!("duplicate artifact filename: {}", artifact.filename);
        }
        let name = if llama {
            std::borrow::Cow::Borrowed(artifact.filename.as_str())
        } else {
            artifact.shard_name()
        };
        let local = ShardName::parse(&name);
        let url = reqwest::Url::parse(&artifact.url).ok();
        let path = url.as_ref().map(reqwest::Url::path).unwrap_or_else(|| {
            artifact
                .url
                .split(['?', '#'])
                .next()
                .unwrap_or(&artifact.url)
        });
        let source_path = percent_encoding::percent_decode_str(path).decode_utf8_lossy();
        let local_split = ShardName::requires_siblings(&name);
        if !ShardName::numbering_matches(&source_path, &name) {
            bail!(
                "split GGUF shard numbering must be preserved: {}",
                artifact.filename
            );
        }
        if local_split {
            let shard = local.context("invalid split GGUF filename")?;
            if llama
                && (artifact.role == "mmproj"
                    || manifest
                        .runtime_options
                        .get("MMPROJ_PATH")
                        .is_some_and(|p| {
                            container_path(p)
                                == std::path::Path::new("/model").join(&artifact.filename)
                        }))
            {
                bail!("split GGUF projectors are not supported");
            }
            if !(1..=shard.total).contains(&shard.part)
                || (artifact.role == "model" && shard.part != 1)
            {
                bail!("invalid GGUF shard number: {}", artifact.filename);
            }
            if llama
                && artifact.role == "model"
                && manifest.runtime_options.get("MODEL_PATH").is_some_and(|p| {
                    container_path(p) != PathBuf::from("/model").join(&artifact.filename)
                })
            {
                bail!("MODEL_PATH must select the first GGUF model shard");
            }
            if llama && (shard.prefix.is_empty() || artifact.filename != shard.filename(shard.part))
            {
                bail!("llama.cpp requires shard names of the form NAME-NNNNN-of-NNNNN.gguf");
            }
            let set = shard_sets
                .entry((shard.prefix.to_string(), shard.total))
                .or_insert_with(ShardSet::default);
            if !set.parts.insert(shard.part) {
                bail!(
                    "duplicate part {} in GGUF shard set: {}",
                    shard.part,
                    shard.prefix
                );
            }
            set.source.check(ShardSource::from_path(&source_path))?;
        }
    }
    for ((first, total), set) in shard_sets {
        if set.parts.len() != total {
            bail!("incomplete GGUF shard set: {first} needs {total} files");
        }
    }
    Ok(())
}

fn generated_catalog_profile_from_model(
    model: &LlmModel,
    runtimes: &RuntimeManifestStore,
) -> Option<CatalogProfileInfo> {
    let runtime_id = generated_profile_runtime_id(model, runtimes)?;
    let profile_id = generated_llmfit_profile_id(model, runtimes)?;
    let whisper = runtimes
        .whisper_model(model)
        .map(|(rule, variant)| rule.encoding(variant));
    let quantization = runtimes.model_quantization(model);
    let estimated_gb = if let Some(encoding) = whisper {
        model.params_b() * encoding.bytes_per_weight
    } else {
        model.estimate_disk_gb(quantization)
    };
    let disk_size_gb = estimated_gb * 1e9 / 1_073_741_824.0;
    let mut use_cases = generated_llmfit_use_cases(model, runtimes, false);
    if use_cases.is_empty() && runtimes.prefers_projector(model) {
        use_cases = generated_llmfit_use_cases(model, runtimes, true);
    }
    if use_cases.is_empty() {
        return None;
    }
    Some(CatalogProfileInfo {
        quantization_override: whisper.map(|encoding| encoding.quantization.clone()),
        gguf: (model.format == ModelFormat::Gguf).then(|| GgufDownload {
            quant: Some(quantization.to_owned()),
            ..Default::default()
        }),
        runtime_images: Vec::new(),
        profile_id: profile_id.clone(),
        model_id: profile_id,
        llmfit_model_id: model.name.clone(),
        runtime_id: runtime_id.to_string(),
        runtime_options: generated_runtime_options(model, &use_cases),
        tier: catalog_tier(Some(model), model.min_ram_gb).to_string(),
        disk_size_gb,
        min_ram_gb: model.min_ram_gb,
        use_cases,
        specializations: Vec::new(),
    })
}

fn generated_profile_runtime_id(
    model: &LlmModel,
    runtimes: &RuntimeManifestStore,
) -> Option<&'static str> {
    if runtimes.whisper_model(model).is_some() {
        Some(WHISPER_RUNTIME_ID)
    } else if Capability::infer(model).contains(&Capability::Tts)
        || llmfit_language_use_case(model).is_none()
    {
        None
    } else if model.format == ModelFormat::Gguf
        && (!model.gguf_sources.is_empty() || runtimes.gguf_source(model).is_some())
    {
        Some(LLAMA_RUNTIME_ID)
    } else {
        None
    }
}

fn has_vision_tasks(use_cases: &[String]) -> bool {
    use_cases
        .iter()
        .any(|task| LLAMA_VISION_USE_CASES.contains(&task.as_str()))
}

fn generated_runtime_options(model: &LlmModel, use_cases: &[String]) -> HashMap<String, String> {
    let mut options = HashMap::new();
    if has_vision_tasks(use_cases)
        && let Some(architecture) = &model.architecture
    {
        options.insert("VISION_HANDLER".into(), architecture.clone());
    }
    options
}

fn short_model_id(name: &str, quant: &str) -> Option<String> {
    let (_, basename) = name.rsplit_once('/')?;
    normalize_manifest_id(&format!("{basename}-{quant}"))
        .ok()
        .map(|id| id.replace('_', "-"))
}

fn gguf_aliases<'a>(
    model: &'a LlmModel,
    runtimes: &'a RuntimeManifestStore,
) -> impl Iterator<Item = String> + 'a {
    let quant = runtimes.model_quantization(model);
    let previous = (quant != model.quantization).then_some(model.quantization.as_str());
    std::iter::once(quant)
        .chain(previous)
        .flat_map(|q| gguf_ids(model, q))
}

fn gguf_ids<'a>(model: &'a LlmModel, quant: &'a str) -> impl Iterator<Item = String> + 'a {
    let full = normalize_manifest_id(&format!("{}-{quant}", model.name)).ok();
    let short = std::iter::once(quant)
        .chain(quant.strip_prefix("UD-"))
        .filter_map(|q| short_model_id(&model.name, q))
        .flat_map(|id| {
            let compact = id.split_once('-').and_then(|(family, rest)| {
                let (major, _) = rest.split_once('.')?;
                major.parse::<u32>().ok()?;
                Some(format!("{family}{rest}"))
            });
            std::iter::once(id).chain(compact)
        });
    full.into_iter().chain(short)
}

fn generated_llmfit_profile_id(
    model: &LlmModel,
    runtimes: &RuntimeManifestStore,
) -> Option<String> {
    if let Some((rule, variant)) = runtimes.whisper_model(model) {
        return short_model_id(&model.name, &rule.encoding(variant).quantization);
    }
    let quantization = runtimes.model_quantization(model);
    if model.name.trim().is_empty() || quantization.trim().is_empty() {
        return None;
    }
    normalize_manifest_id(&format!("{}-{quantization}", model.name)).ok()
}

fn catalog_tier(metadata: Option<&LlmModel>, min_ram_gb: f64) -> &'static str {
    let ram_gb = metadata
        .map(|model| model.recommended_ram_gb)
        .filter(|gb| *gb > 0.0)
        .unwrap_or(min_ram_gb);
    if ram_gb <= 0.0 {
        "balanced"
    } else if ram_gb <= 4.0 {
        "small"
    } else if ram_gb <= 16.0 {
        "balanced"
    } else {
        "large"
    }
}

fn generated_llmfit_use_cases(
    model: &LlmModel,
    runtimes: &RuntimeManifestStore,
    has_projector: bool,
) -> Vec<String> {
    if let Some((rule, variant)) = runtimes.whisper_model(model) {
        return rule.use_cases(variant);
    }
    let group = runtimes.llama_override(model);
    if let Some(tasks) = group.and_then(|group| group.use_cases.as_ref()) {
        return tasks.clone();
    }
    let task = llmfit_language_use_case(model).expect("generated model compatibility was checked");
    let mut tasks = language_use_cases(model, task);
    if model.capabilities.contains(&Capability::Vision) && has_projector {
        tasks.extend(LLAMA_VISION_USE_CASES);
    }
    if let Some(group) = group {
        return SUPPORTED_USE_CASES
            .iter()
            .copied()
            .filter(|task| {
                (tasks.contains(task) && !group.removes(task))
                    || group.add_use_cases.iter().any(|added| added == task)
            })
            .map(String::from)
            .collect();
    }
    dedup_use_cases(tasks)
}

fn llmfit_language_use_case(model: &LlmModel) -> Option<UseCase> {
    let inferred = UseCase::from_model(model);
    match crate::llmfit_metadata::pipeline_tag(model) {
        // These tags can also describe sparse or token-level outputs.
        Some("feature-extraction" | "sentence-similarity") => {
            (inferred == UseCase::Embedding).then_some(inferred)
        }
        Some(
            "translation"
            | "image-to-text"
            | "automatic-speech-recognition"
            | "audio-to-audio"
            | "text-to-speech"
            | "text-classification",
        ) => None,
        _ => Some(inferred),
    }
}

fn language_use_cases(model: &LlmModel, use_case: UseCase) -> Vec<&'static str> {
    if crate::llmfit_metadata::pipeline_tag(model) == Some("summarization") {
        return vec!["language.summarize"];
    }
    match use_case {
        UseCase::Embedding => vec!["language.embed"],
        UseCase::Coding => vec!["language.extract", "language.analyze"],
        UseCase::Chat if is_multilingual(model) => {
            let mut tasks = default_language_use_cases();
            tasks.insert(1, "language.translate");
            tasks
        }
        UseCase::General | UseCase::Reasoning | UseCase::Chat | UseCase::Multimodal => {
            default_language_use_cases()
        }
    }
}

fn is_multilingual(model: &LlmModel) -> bool {
    let mut codes = model.languages.iter().filter(|code| {
        matches!(code.len(), 2 | 3) && code.bytes().all(|byte| byte.is_ascii_alphabetic())
    });
    codes
        .next()
        .is_some_and(|first| codes.any(|code| !code.eq_ignore_ascii_case(first)))
}

fn manifest_disk_size_gb(manifest: &ModelManifest) -> f64 {
    let size_bytes: u64 = manifest
        .artifacts
        .iter()
        .map(|artifact| artifact.size_bytes)
        .sum();
    if size_bytes > 0 && manifest.artifacts.iter().all(|a| a.size_bytes > 0) {
        size_bytes as f64 / 1024.0 / 1024.0 / 1024.0
    } else {
        manifest.disk_size_gb
    }
}

pub fn parse_model_manifest_json(data: &str) -> Result<ModelManifest> {
    validated_model_manifest(serde_json::from_str(data)?, None)
}

fn validated_model_manifest(
    raw: RawModelManifest,
    profile_id_hint: Option<&str>,
) -> Result<ModelManifest> {
    let manifest = normalize_model_manifest(raw, profile_id_hint)?;
    validate_profile_id(&manifest.profile_id)?;
    validate_model_id(&manifest.model_id)?;
    if !manifest.llmfit_model_id.is_empty() {
        validate_non_empty("llmfit_model_id", &manifest.llmfit_model_id)?;
    }
    validate_non_empty("runtime_id", &manifest.runtime_id)?;
    for (key, value) in &manifest.runtime_options {
        validate_runtime_option(key, value)?;
    }
    if manifest.disk_size_gb < 0.0 {
        bail!("disk_size_gb must not be negative");
    }
    if manifest.min_ram_gb < 0.0 {
        bail!("min_ram_gb must not be negative");
    }
    if !manifest.tier.is_empty() {
        validate_tier(&manifest.tier)?;
    }
    validate_use_cases(&manifest.use_cases)?;
    for image in &manifest.runtime_images {
        validate_variant(&image.variant)?;
        validate_non_empty("runtime_images[].image_ref", &image.image_ref)?;
    }
    validate_artifacts(&manifest)?;
    Ok(manifest)
}

fn normalize_model_manifest(
    mut raw: RawModelManifest,
    profile_id_hint: Option<&str>,
) -> Result<ModelManifest> {
    if raw.artifact.is_some() && !raw.artifacts.is_empty() {
        bail!("model manifest must use either artifact or artifacts, not both");
    }
    let mut artifacts = std::mem::take(&mut raw.artifacts);
    if let Some(artifact) = raw.artifact.take() {
        artifacts.push(artifact);
    }
    normalize_artifacts(&mut artifacts)?;

    let metadata = (!raw.llmfit_model_id.is_empty())
        .then(|| crate::llmfit_metadata::find(&raw.llmfit_model_id))
        .flatten();
    let profile_id = derive_profile_id(&raw, profile_id_hint, &artifacts)?;
    let model_id = if raw.model_id.trim().is_empty() {
        profile_id.clone()
    } else {
        raw.model_id
    };
    let runtime_id = derive_runtime_id(&raw.runtime_id, &artifacts, &raw.use_cases, metadata)?;
    if matches!(
        runtime_id.as_str(),
        LLAMA_RUNTIME_ID | SYSTEMONE_RUNTIME_ID | COMBINED_RUNTIME_ID
    ) && let Some(model) = artifacts
        .iter()
        .find(|a| a.role == "model" && a.filename != "model.gguf")
    {
        raw.runtime_options
            .entry("MODEL_PATH".into())
            .or_insert_with(|| format!("/model/{}", model.filename));
    }
    let use_cases = if raw.use_cases.is_empty() {
        derive_use_cases(&runtime_id, &artifacts, metadata)?
    } else {
        raw.use_cases
    };

    Ok(ModelManifest {
        profile_id,
        model_id,
        llmfit_model_id: raw.llmfit_model_id,
        runtime_id,
        runtime_options: raw.runtime_options,
        tier: if raw.tier.is_empty() {
            catalog_tier(metadata, raw.min_ram_gb).to_string()
        } else {
            raw.tier
        },
        disk_size_gb: raw.disk_size_gb,
        min_ram_gb: raw.min_ram_gb,
        runtime_images: raw.runtime_images,
        use_cases,
        specializations: raw.specializations,
        artifacts,
    })
}

fn derive_profile_id(
    raw: &RawModelManifest,
    profile_id_hint: Option<&str>,
    artifacts: &[ManifestArtifact],
) -> Result<String> {
    if !raw.profile_id.trim().is_empty() {
        return Ok(raw.profile_id.clone());
    }
    if !raw.model_id.trim().is_empty() {
        return Ok(raw.model_id.clone());
    }
    if let Some(profile_id_hint) = profile_id_hint.filter(|hint| !hint.trim().is_empty()) {
        return normalize_manifest_id(profile_id_hint);
    }
    if !raw.llmfit_model_id.trim().is_empty() {
        return normalize_manifest_id(&raw.llmfit_model_id);
    }
    derive_profile_id_from_artifact(artifacts)
}

fn derive_profile_id_from_artifact(artifacts: &[ManifestArtifact]) -> Result<String> {
    let artifact = artifacts
        .first()
        .ok_or_else(|| anyhow::anyhow!("profile_id or llmfit_model_id is required"))?;
    let filename = artifact_url_filename(&artifact.url)
        .or_else(|| (!artifact.filename.trim().is_empty()).then(|| artifact.filename.clone()))
        .ok_or_else(|| anyhow::anyhow!("profile_id or llmfit_model_id is required"))?;
    let stem = filename_stem(&filename);
    let id = normalize_manifest_id(stem)?;
    let sha_prefix: String = artifact.sha256.chars().take(12).collect();
    if sha_prefix.is_empty() {
        Ok(id)
    } else {
        Ok(format!("{id}_{sha_prefix}"))
    }
}

fn normalize_manifest_id(value: &str) -> Result<String> {
    let normalized = value
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect::<String>();
    let normalized = normalized.trim_matches('_').to_string();
    if normalized.is_empty() {
        bail!("derived profile_id must not be empty");
    }
    Ok(normalized)
}

fn derive_runtime_id(
    runtime_id: &str,
    artifacts: &[ManifestArtifact],
    use_cases: &[String],
    metadata: Option<&llmfit_core::LlmModel>,
) -> Result<String> {
    if !runtime_id.trim().is_empty() {
        return Ok(runtime_id.to_string());
    }
    if use_cases
        .iter()
        .all(|use_case| WHISPER_USE_CASES.contains(&use_case.as_str()))
        && !use_cases.is_empty()
    {
        return Ok(WHISPER_RUNTIME_ID.to_string());
    }
    if let Some(model) = metadata {
        match model.format {
            ModelFormat::Gguf => return Ok(LLAMA_RUNTIME_ID.to_string()),
            _ => bail!(
                "runtime_id is required for {} model format",
                model_format_label(model.format)
            ),
        }
    }
    if artifacts.iter().any(|artifact| artifact.role == "mmproj") {
        return Ok(LLAMA_RUNTIME_ID.to_string());
    }
    if artifacts.len() > 1 {
        bail!("runtime_id is required for multi-artifact manifests");
    }
    if artifacts
        .iter()
        .any(|artifact| artifact_filename_extension_is(artifact, "gguf"))
    {
        return Ok(LLAMA_RUNTIME_ID.to_string());
    }
    bail!("runtime_id is required when it cannot be inferred")
}

fn derive_use_cases(
    runtime_id: &str,
    artifacts: &[ManifestArtifact],
    metadata: Option<&llmfit_core::LlmModel>,
) -> Result<Vec<String>> {
    if runtime_id == WHISPER_RUNTIME_ID
        || runtime_id == COMBINED_RUNTIME_ID
            && artifacts
                .iter()
                .any(|artifact| artifact_filename_extension_is(artifact, "bin"))
    {
        return Ok(vec!["speech.transcribe".to_string()]);
    }
    if let Some(model) = metadata {
        let use_case = if matches!(runtime_id, LLAMA_RUNTIME_ID | COMBINED_RUNTIME_ID) {
            llmfit_language_use_case(model)
                .with_context(|| format!("use_cases are required for {}", model.name))?
        } else {
            UseCase::from_model(model)
        };
        let mut use_cases = language_use_cases(model, use_case);
        if use_case == UseCase::Multimodal
            || artifacts.iter().any(|artifact| artifact.role == "mmproj")
            || model_capabilities(model).contains(&Capability::Vision)
        {
            use_cases.extend(LLAMA_VISION_USE_CASES);
        }
        return Ok(dedup_use_cases(use_cases));
    }
    if matches!(runtime_id, LLAMA_RUNTIME_ID | COMBINED_RUNTIME_ID) {
        let mut use_cases = default_language_use_cases();
        if artifacts.iter().any(|artifact| artifact.role == "mmproj") {
            use_cases.extend(LLAMA_VISION_USE_CASES);
        }
        return Ok(dedup_use_cases(use_cases));
    }
    bail!("use_cases are required when they cannot be inferred")
}

fn model_format_label(format: ModelFormat) -> &'static str {
    match format {
        ModelFormat::Gguf => "gguf",
        ModelFormat::Awq => "awq",
        ModelFormat::Gptq => "gptq",
        ModelFormat::Autoround => "autoround",
        ModelFormat::Mlx => "mlx",
        ModelFormat::Safetensors => "safetensors",
        ModelFormat::Onnx => "onnx",
    }
}

fn default_language_use_cases() -> Vec<&'static str> {
    vec![
        "language.summarize",
        "language.rephrase",
        "language.extract",
        "language.analyze",
    ]
}

fn dedup_use_cases(use_cases: Vec<&'static str>) -> Vec<String> {
    let mut seen = HashSet::new();
    use_cases
        .into_iter()
        .filter(|use_case| seen.insert(*use_case))
        .map(str::to_string)
        .collect()
}

fn model_capabilities(model: &llmfit_core::LlmModel) -> Vec<Capability> {
    Capability::infer(model)
}

fn normalize_artifacts(artifacts: &mut [ManifestArtifact]) -> Result<()> {
    let artifact_count = artifacts.len();
    for artifact in artifacts {
        if artifact.role.trim().is_empty() {
            if artifact_count <= 1 {
                artifact.role = "model".to_string();
            } else {
                bail!("multi-artifact manifests must define artifact roles");
            }
        }
        if artifact.filename.trim().is_empty() {
            artifact.filename = default_artifact_filename(artifact, artifact_count)?;
        }
    }
    Ok(())
}

fn default_artifact_filename(artifact: &ManifestArtifact, artifact_count: usize) -> Result<String> {
    if let Some(name) = decoded_artifact_filename(&artifact.url)
        && let Some(shard) = aileron_runtime::gguf::ShardName::parse(&name)
        && shard.total > 1
    {
        return Ok(shard.filename(shard.part));
    }
    match artifact.role.as_str() {
        "model" if artifact_filename_extension_is(artifact, "bin") => Ok("model.bin".to_string()),
        "model" if artifact_filename_extension_is(artifact, "gguf") => Ok("model.gguf".to_string()),
        "model" if artifact_count == 1 => artifact_url_filename(&artifact.url)
            .ok_or_else(|| anyhow::anyhow!("artifacts[].filename is required")),
        "model" => bail!("artifacts[].filename is required for model artifact"),
        "mmproj" => Ok("mmproj.gguf".to_string()),
        _ => artifact_url_filename(&artifact.url)
            .ok_or_else(|| anyhow::anyhow!("artifacts[].filename is required")),
    }
}

fn artifact_filename_extension_is(artifact: &ManifestArtifact, expected: &str) -> bool {
    let filename = if artifact.filename.trim().is_empty() {
        artifact_url_filename_ref(&artifact.url)
    } else {
        Some(artifact.filename.as_str())
    };
    filename
        .and_then(|filename| filename.rsplit_once('.').map(|(_, extension)| extension))
        .is_some_and(|extension| extension.eq_ignore_ascii_case(expected))
}

fn artifact_url_filename(url: &str) -> Option<String> {
    artifact_url_filename_ref(url).map(str::to_string)
}

fn decoded_artifact_filename(url: &str) -> Option<std::borrow::Cow<'_, str>> {
    Some(percent_encoding::percent_decode_str(artifact_url_filename_ref(url)?).decode_utf8_lossy())
}

pub(crate) fn artifact_url_filename_ref(url: &str) -> Option<&str> {
    if reqwest::Url::parse(url).is_ok_and(|parsed| {
        !parsed.cannot_be_a_base() && (parsed.path().is_empty() || parsed.path().ends_with('/'))
    }) {
        return None;
    }
    let location = url.split(['?', '#']).next()?;
    let filename = location.rsplit('/').next()?.trim();
    if filename.is_empty() || filename == "." || filename == ".." {
        None
    } else {
        Some(filename)
    }
}

fn filename_stem(filename: &str) -> &str {
    filename
        .rsplit_once('.')
        .map(|(stem, _)| stem)
        .unwrap_or(filename)
}

#[cfg(test)]
fn parse_runtime_manifest_json(data: &str) -> Result<RuntimeManifest> {
    parse_runtime_manifest_json_bytes(data.as_bytes())
}

fn parse_runtime_manifest_json_bytes(data: &[u8]) -> Result<RuntimeManifest> {
    let manifest: RuntimeManifest = serde_json::from_slice(data)?;
    validate_non_empty("runtime_id", &manifest.runtime_id)?;
    match (manifest.runtime_id.as_str(), &manifest.discovery) {
        (_, None) => {}
        (WHISPER_RUNTIME_ID, Some(Discovery::Whisper(rule))) => rule.validate()?,
        (
            runtime @ ("vision-foundation" | SYSTEMONE_RUNTIME_ID),
            Some(Discovery::Release { release, assets }),
        ) => {
            let url = reqwest::Url::parse(release).context("invalid discovery.release")?;
            if url.scheme() != "https" || url.query().is_some() || url.fragment().is_some() {
                bail!("discovery.release must be an HTTPS URL without a query or fragment");
            }
            let mut ids = HashSet::new();
            for asset in assets {
                let id = asset.manifest(runtime, release)?.profile_id;
                if !ids.insert(id.clone()) {
                    bail!("duplicate {runtime} profile: {id}");
                }
            }
        }
        (LLAMA_RUNTIME_ID, Some(Discovery::Llama { task_overrides })) => {
            let mut seen = HashSet::new();
            for group in task_overrides {
                if group.models.is_empty() {
                    bail!("task overrides require at least one model");
                }
                if let Some(source) = &group.gguf {
                    if group.models.len() != 1 {
                        bail!("a GGUF source must refer to exactly one model");
                    }
                    validate_hf_repository(&source.repository)?;
                    if !valid_source_component(&source.quantization)
                        || !is_artifact_quant(&source.quantization)
                    {
                        bail!("invalid GGUF quantization: {}", source.quantization);
                    }
                }
                for model in &group.models {
                    validate_non_empty("task_overrides.models", model)?;
                    if !seen.insert(model) {
                        bail!("duplicate task override for {model}");
                    }
                }
                group.validate_tasks()?;
            }
        }
        (runtime, _) => bail!("invalid discovery settings for {runtime}"),
    }
    if manifest.images.is_empty() {
        bail!("runtime manifest must define at least one image");
    }
    for (variant, image_ref) in &manifest.images {
        validate_variant(variant)?;
        validate_non_empty("images[].image_ref", image_ref)?;
    }
    Ok(manifest)
}

pub fn validate_use_cases(use_cases: &[String]) -> Result<()> {
    if use_cases.is_empty() {
        bail!("at least one use-case is required");
    }
    for use_case in use_cases {
        if !SUPPORTED_USE_CASES.contains(&use_case.as_str()) {
            bail!("unsupported use-case: {use_case}");
        }
    }
    Ok(())
}

fn validate_artifact(artifact: &ManifestArtifact) -> Result<()> {
    if !artifact.role.is_empty() {
        validate_artifact_role(&artifact.role)?;
    }
    validate_non_empty("artifacts[].url", &artifact.url)?;
    validate_filename_component("artifact filename", &artifact.filename)?;
    validate_sha256(&artifact.sha256)
}

pub(crate) fn validate_filename_component(field: &str, value: &str) -> Result<()> {
    validate_non_empty(field, value)?;
    if matches!(value, "." | "..")
        || value.contains(['/', '\\'])
        || value.chars().any(char::is_control)
    {
        bail!("{field} must not contain path separators: {value}");
    }
    Ok(())
}

fn validate_runtime_option(key: &str, value: &str) -> Result<()> {
    validate_non_empty("runtime_options key", key)?;
    validate_non_empty("runtime_options value", value)?;
    if !key
        .chars()
        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
    {
        bail!("runtime option keys must be uppercase ASCII, digits or '_': {key}");
    }
    if key.starts_with("AILERON_") {
        bail!("runtime option keys must not use reserved AILERON_ prefix: {key}");
    }
    if value.contains('\0') || value.contains('\n') {
        bail!("runtime option values must not contain NUL or newline characters: {key}");
    }
    Ok(())
}

fn validate_artifact_role(value: &str) -> Result<()> {
    validate_non_empty("artifacts[].role", value)?;
    if !value
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
    {
        bail!("artifact role must use lowercase ASCII, digits, '_' or '-': {value}");
    }
    Ok(())
}

pub(crate) fn validate_sha256(value: &str) -> Result<()> {
    if value.len() != 64 || !value.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("sha256 must be 64 hexadecimal characters");
    }
    Ok(())
}

fn validate_variant(value: &str) -> Result<()> {
    match value {
        "cpu" | "cuda" | "rocm" | "vulkan" => Ok(()),
        other => bail!("unsupported runtime variant: {other}"),
    }
}

fn validate_tier(value: &str) -> Result<()> {
    match value {
        "small" | "balanced" | "large" | "accelerated" => Ok(()),
        other => bail!("unsupported model tier: {other}"),
    }
}

pub(crate) fn legacy_tag<'a>(reference: &'a str, variant: &str) -> Option<&'a str> {
    let (name, _) = reference.split_once('@')?;
    let (_, tag) = aileron_varlink::models::image_name_and_tag(name);
    (tag == Some(variant)).then_some(name)
}

fn validate_non_empty(field: &str, value: &str) -> Result<()> {
    if value.trim().is_empty() {
        bail!("{field} must not be empty");
    }
    Ok(())
}

fn valid_store_component(component: &str) -> bool {
    !component.trim().is_empty()
        && !matches!(component, "." | "..")
        && !component.contains(['/', '\\'])
        && !component.chars().any(char::is_control)
}

pub(crate) fn validate_profile_id(id: &str) -> Result<()> {
    if !valid_store_component(id) {
        bail!("profile_id must be a single filename component");
    }
    Ok(())
}

pub(crate) fn validate_model_id(id: &str) -> Result<()> {
    if !id
        .split('/')
        .all(|component| valid_store_component(component) && !component.starts_with(".aileron-"))
    {
        bail!("model_id must be a relative model store path with non-reserved components");
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn test_gguf_manifest() -> ModelManifest {
    parse_model_manifest_json(
        &serde_json::json!({
            "llmfit_model_id": "meta-llama/Llama-3.2-3B-Instruct",
            "artifact": {
                "url": "https://example.invalid/model-Q4_K_M.gguf",
                "sha256": "a".repeat(64),
                "size_bytes": 2_000_000_000_u64
            }
        })
        .to_string(),
    )
    .unwrap()
}

#[cfg(test)]
mod tests {
    fn shipped_runtimes() -> RuntimeManifestStore {
        RuntimeManifestStore::load_from_dirs(vec![
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../manifests"),
        ])
        .unwrap()
    }

    use super::*;
    use hegel::TestCase;
    use hegel::generators as gs;

    #[test]
    #[ignore = "run via tests/compare_discovery.py"]
    fn export_discovery() -> Result<()> {
        let runtimes = shipped_runtimes();
        let pins = pinned_manifests(&[], &runtimes)?;
        let mut rows = Vec::new();
        for profile in list_catalog_profiles_in_dirs(vec![], &HashMap::new(), &runtimes)? {
            if pins.iter().any(|pin| pin.profile_id == profile.profile_id) {
                continue;
            }
            let model = crate::llmfit_metadata::find(&profile.llmfit_model_id)
                .with_context(|| format!("missing model for {}", profile.profile_id))?;
            rows.push(serde_json::json!({
                "id": profile.profile_id,
                "model": profile.llmfit_model_id,
                "runtime": profile.runtime_id,
                "tasks": profile.use_cases,
                "sources": discovery_repos(model, &runtimes),
                "gib": profile.disk_size_gb,
            }));
        }
        assert!(!rows.is_empty());
        let output = std::fs::File::create(std::env::var("AILERON_DISCOVERY_OUTPUT")?)?;
        serde_json::to_writer(output, &rows)?;
        Ok(())
    }

    #[test]
    fn quantization_preserves_complete_labels_in_file_and_directory_names() {
        for (path, quant) in [
            ("Q4_K_M/model.gguf", "Q4_K_M"),
            ("IQ4_XS/model.gguf", "IQ4_XS"),
            ("model-NVFP4.gguf", "NVFP4"),
            ("NVFP4/model.gguf", "NVFP4"),
            ("model_Q4_K_M.gguf", "Q4_K_M"),
            ("model_Q4_K_M_v2.gguf", "Q4_K_M"),
            ("model-Q4-K-M.gguf", "Q4_K_M"),
            ("Q4-K-M/model.gguf", "Q4_K_M"),
            ("model_IQ4_K_M.gguf", "IQ4_K_M"),
            ("model-UD-Q4_K_M.gguf", "UD-Q4_K_M"),
        ] {
            assert_eq!(gguf_quantization(path).as_deref(), Some(quant));
        }
    }

    #[test]
    fn resolves_detected_variant_with_cpu_fallback() {
        let runtime = RuntimeManifest {
            discovery: None,
            runtime_id: LLAMA_RUNTIME_ID.to_string(),
            images: HashMap::from([
                ("cpu".to_string(), "example/llm:cpu".to_string()),
                ("cuda".to_string(), "example/llm:cuda".to_string()),
            ]),
        };
        let manifests = RuntimeManifestStore {
            runtimes: HashMap::from([(LLAMA_RUNTIME_ID.to_string(), runtime)]),
        };

        assert_eq!(
            manifests.resolve(LLAMA_RUNTIME_ID, Variant::Cuda),
            Some("example/llm:cuda")
        );
        assert_eq!(
            manifests.resolve(LLAMA_RUNTIME_ID, Variant::Vulkan),
            Some("example/llm:cpu")
        );
    }

    #[test]
    fn resolves_accelerator_variant_with_vulkan_fallback() {
        let runtime = RuntimeManifest {
            discovery: None,
            runtime_id: LLAMA_RUNTIME_ID.to_string(),
            images: HashMap::from([
                ("cpu".to_string(), "example/asr:cpu".to_string()),
                ("vulkan".to_string(), "example/asr:vulkan".to_string()),
            ]),
        };
        let manifests = RuntimeManifestStore {
            runtimes: HashMap::from([(LLAMA_RUNTIME_ID.to_string(), runtime)]),
        };

        assert_eq!(
            manifests.resolve(LLAMA_RUNTIME_ID, Variant::Rocm),
            Some("example/asr:vulkan")
        );
        assert_eq!(
            manifests.resolve(LLAMA_RUNTIME_ID, Variant::Cuda),
            Some("example/asr:vulkan")
        );
    }

    #[test]
    fn resolves_accelerator_variant_with_cpu_fallback() {
        let runtime = RuntimeManifest {
            discovery: None,
            runtime_id: LLAMA_RUNTIME_ID.to_string(),
            images: HashMap::from([("cpu".to_string(), "example/asr:cpu".to_string())]),
        };
        let manifests = RuntimeManifestStore {
            runtimes: HashMap::from([(LLAMA_RUNTIME_ID.to_string(), runtime)]),
        };

        assert_eq!(
            manifests.resolve(LLAMA_RUNTIME_ID, Variant::Rocm),
            Some("example/asr:cpu")
        );
        assert_eq!(
            manifests.resolve_candidates(LLAMA_RUNTIME_ID, Variant::Rocm),
            vec!["example/asr:cpu"]
        );
    }

    #[test]
    fn runtime_candidates_keep_same_ref_for_distinct_variants() {
        let shared_ref = "example/runtime@sha256:abcdef";
        let runtime = RuntimeManifest {
            discovery: None,
            runtime_id: "runtime".to_string(),
            images: HashMap::from([
                ("cpu".to_string(), shared_ref.to_string()),
                ("vulkan".to_string(), shared_ref.to_string()),
            ]),
        };
        let manifests = RuntimeManifestStore {
            runtimes: HashMap::from([("runtime".to_string(), runtime)]),
        };

        let candidates = manifests.resolve_runtime_candidates("runtime", Variant::Vulkan);

        assert_eq!(
            candidates,
            vec![
                RuntimeCandidate {
                    variant: Variant::Vulkan,
                    image_ref: shared_ref.to_string(),
                },
                RuntimeCandidate {
                    variant: Variant::Cpu,
                    image_ref: shared_ref.to_string(),
                },
            ]
        );
    }

    #[test]
    fn load_from_dirs_reads_runtime_manifests_and_sorts_results() {
        let dir = test_dir("runtime-manifest-load");
        let runtimes_dir = dir.join("runtimes");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&runtimes_dir).expect("create runtimes dir");
        std::fs::write(
            runtimes_dir.join("z-runtime.json"),
            r#"{"runtime_id":"z-runtime","images":{"vulkan":"example/z:vulkan","cpu":"example/z:cpu"}}"#,
        )
        .expect("write runtime manifest");
        std::fs::write(
            runtimes_dir.join("a-runtime.json"),
            r#"{"runtime_id":"a-runtime","images":{"cpu":"example/a:cpu"}}"#,
        )
        .expect("write runtime manifest");
        std::fs::write(runtimes_dir.join("ignored.txt"), "not json").expect("write ignored file");

        let store = RuntimeManifestStore::load_from_dirs(vec![dir.clone()]).expect("load runtimes");
        let all = store.all();

        assert_eq!(
            all.iter()
                .map(|runtime| runtime.runtime_id.as_str())
                .collect::<Vec<_>>(),
            vec!["a-runtime", "z-runtime"]
        );
        assert_eq!(
            store
                .images_for("z-runtime")
                .into_iter()
                .map(|image| image.variant)
                .collect::<Vec<_>>(),
            vec!["cpu", "vulkan"]
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn find_model_manifest_skips_filename_match_with_different_profile_id() {
        let dir = test_dir("model-manifest-profile-id-lookup");
        let models_dir = dir.join("models");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&models_dir).expect("create models dir");
        std::fs::write(
            models_dir.join("foo.json"),
            r#"{"profile_id":"bar","runtime_id":"stub","use_cases":["language.summarize"],"artifacts":[]}"#,
        )
        .expect("write mismatched manifest");
        let expected = models_dir.join("actual.json");
        std::fs::write(
            &expected,
            r#"{"profile_id":"foo","runtime_id":"stub","use_cases":["language.summarize"],"artifacts":[]}"#,
        )
        .expect("write matching manifest");

        let found = find_model_manifest_in_dirs("foo", vec![dir.clone()])
            .expect("find manifest")
            .expect("matching manifest should exist");

        assert_eq!(found.profile_id, "foo");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn catalog_and_install_choose_the_first_valid_profile() {
        let root = tempfile::tempdir().unwrap();
        let dirs = vec![root.path().join("user"), root.path().join("system")];
        let manifest =
            r#"{"profile_id":"foo","runtime_id":"stub","use_cases":["language.summarize"]}"#;
        for dir in &dirs {
            std::fs::create_dir_all(dir.join("models")).unwrap();
        }
        let user = dirs[0].join("models/alias.json");
        let system = dirs[1].join("models/foo.json");
        std::fs::write(&system, manifest).unwrap();
        std::fs::write(dirs[0].join("models/foo.json"), "{").unwrap();
        assert_eq!(
            find_model_manifest_in_dirs("foo", dirs.clone())
                .unwrap()
                .unwrap()
                .model_id,
            "foo"
        );
        let mut preferred: serde_json::Value = serde_json::from_str(manifest).unwrap();
        preferred["model_id"] = "user-model".into();
        std::fs::write(&user, preferred.to_string()).unwrap();
        assert_eq!(
            find_model_manifest_in_dirs("foo", dirs.clone())
                .unwrap()
                .unwrap()
                .model_id,
            "user-model"
        );
        let canonical = dirs[0].join("models/foo.json");
        preferred["model_id"] = "preferred-model".into();
        std::fs::write(&canonical, preferred.to_string()).unwrap();
        assert_eq!(
            find_model_manifest_in_dirs("foo", dirs.clone())
                .unwrap()
                .unwrap()
                .model_id,
            "preferred-model"
        );
        let catalog =
            list_catalog_profiles_in_dirs(dirs, &HashMap::new(), &RuntimeManifestStore::default())
                .unwrap();
        assert_eq!(
            catalog
                .iter()
                .filter(|p| p.profile_id == "foo")
                .map(|p| p.model_id.as_str())
                .collect::<Vec<_>>(),
            ["preferred-model"]
        );
    }

    #[test]
    fn read_model_manifest_path_uses_filename_as_profile_id_hint() {
        let dir = test_dir("model-manifest-profile-id-hint");
        let models_dir = dir.join("models");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&models_dir).expect("create models dir");
        let path = models_dir.join("file-stem-profile.json");
        std::fs::write(
            &path,
            r#"{"artifact":{"url":"https://example.invalid/model.gguf","sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}"#,
        )
        .expect("write compact manifest");

        let manifest = read_model_manifest_path(&path).expect("read compact manifest");

        assert_eq!(manifest.profile_id, "file-stem-profile");
        assert_eq!(manifest.model_id, "file-stem-profile");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn catalog_ids_keep_explicit_values_and_use_the_filename_only_as_a_fallback() {
        for (profile, model, expected_profile, expected_model) in [
            (None, None, "small_model", "small_model"),
            (Some("My-Profile"), None, "My-Profile", "My-Profile"),
            (None, Some("My-Weights"), "My-Weights", "My-Weights"),
            (
                Some("vision"),
                Some("Publisher/Model"),
                "vision",
                "Publisher/Model",
            ),
        ] {
            let mut raw =
                serde_json::json!({"runtime_id":"stub","use_cases":["language.summarize"]});
            if let Some(id) = profile {
                raw["profile_id"] = id.into();
            }
            if let Some(id) = model {
                raw["model_id"] = id.into();
            }
            let manifest =
                validated_model_manifest(serde_json::from_value(raw).unwrap(), Some("Small Model"))
                    .unwrap();
            assert_eq!(manifest.profile_id, expected_profile);
            assert_eq!(manifest.model_id, expected_model);
        }
    }

    #[test]
    fn manifest_ids_require_normal_store_components() {
        let parse = |profile: &str, model: &str| {
            parse_model_manifest_json(
                &serde_json::json!({
                    "profile_id": profile, "model_id": model,
                    "runtime_id": "stub", "use_cases": ["language.summarize"]
                })
                .to_string(),
            )
        };
        for id in [
            ".", "..", "/model", "a//b", "a/./b", "a/../b", "a/", "a\\b", "a\nb",
        ] {
            assert!(parse("profile", id).is_err(), "{id:?}");
            assert!(parse(id, "model").is_err(), "{id:?}");
        }
        assert!(parse("Publisher/Model", "model").is_err());
        assert!(parse("profile", "Publisher/.aileron-weights").is_err());
    }

    #[test]
    fn model_manifest_into_profile_preserves_install_fields() {
        let manifest = ModelManifest {
            profile_id: "profile".to_string(),
            model_id: "model".to_string(),
            llmfit_model_id: "llmfit".to_string(),
            runtime_id: "runtime".to_string(),
            runtime_options: HashMap::from([("VISION_HANDLER".to_string(), "gemma4".to_string())]),
            tier: "balanced".to_string(),
            disk_size_gb: 1.0,
            min_ram_gb: 2.0,
            runtime_images: vec![RuntimeImage {
                variant: "cpu".to_string(),
                image_ref: "example/runtime:cpu".to_string(),
            }],
            use_cases: vec!["vision.describe".to_string()],
            specializations: vec!["ocr".to_string()],
            artifacts: vec![ManifestArtifact {
                role: "model".to_string(),
                url: "https://example.invalid/model.gguf".to_string(),
                filename: "model.gguf".to_string(),
                sha256: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                    .to_string(),
                size_bytes: 123,
            }],
        };
        let artifact_path = PathBuf::from("/tmp/model");

        let profile = manifest.into_profile(artifact_path.clone());

        assert_eq!(profile.profile_id, "profile");
        assert_eq!(profile.llmfit_model_id, "llmfit");
        assert_eq!(profile.artifact_path, artifact_path);
        assert_eq!(profile.runtime_options["VISION_HANDLER"], "gemma4");
        assert_eq!(profile.artifact_hashes[0].filename, "model.gguf");
        assert_eq!(profile.source, "user");
        assert!(!profile.installed_at.is_empty());
    }

    #[hegel::test]
    fn resolve_uses_first_available_variant_fallback(tc: TestCase) {
        let requested = tc.draw(gs::sampled_from(vec![
            Variant::Cpu,
            Variant::Cuda,
            Variant::Rocm,
            Variant::Vulkan,
        ]));
        let available = tc.draw(
            gs::vecs(gs::sampled_from(vec![
                "cpu".to_string(),
                "cuda".to_string(),
                "rocm".to_string(),
                "vulkan".to_string(),
            ]))
            .max_size(4),
        );
        let runtime = RuntimeManifest {
            discovery: None,
            runtime_id: "runtime".to_string(),
            images: available
                .iter()
                .map(|tag| (tag.clone(), format!("example/runtime:{tag}")))
                .collect(),
        };
        let manifests = RuntimeManifestStore {
            runtimes: HashMap::from([("runtime".to_string(), runtime)]),
        };
        let expected = requested
            .fallback_tags()
            .iter()
            .find(|tag| available.iter().any(|available| available == *tag))
            .map(|tag| format!("example/runtime:{tag}"));

        assert_eq!(manifests.resolve("runtime", requested), expected.as_deref());
    }

    #[hegel::test]
    fn accepts_64_character_hex_sha256_values(tc: TestCase) {
        let value = tc.draw(gs::integers::<u64>());
        let sha256 = format!("{value:064x}");

        validate_sha256(&sha256).expect("generated sha256 should be valid");
    }

    #[hegel::test]
    fn rejects_wrong_length_sha256_values(tc: TestCase) {
        let len = tc.draw(gs::integers::<usize>().max_value(63));
        let sha256 = "a".repeat(len);

        assert!(validate_sha256(&sha256).is_err());
    }

    #[test]
    fn does_not_fallback_from_cpu() {
        let runtime = RuntimeManifest {
            discovery: None,
            runtime_id: LLAMA_RUNTIME_ID.to_string(),
            images: HashMap::from([("cuda".to_string(), "example/llm:cuda".to_string())]),
        };
        let manifests = RuntimeManifestStore {
            runtimes: HashMap::from([(LLAMA_RUNTIME_ID.to_string(), runtime)]),
        };

        assert_eq!(manifests.resolve(LLAMA_RUNTIME_ID, Variant::Cpu), None);
    }

    #[test]
    fn validates_model_manifest() {
        let data = r#"
        {
            "profile_id": "stub",
            "model_id": "stub",
            "runtime_id": "stub",
            "tier": "small",
            "disk_size_gb": 0.0,
            "min_ram_gb": 1.0,
            "use_cases": ["language.summarize"],
            "artifacts": []
        }
        "#;

        parse_model_manifest_json(data).expect("valid model manifest");
    }

    #[test]
    fn generated_manifest_rejects_artifact_size_overflow() {
        let artifact = ManifestArtifact {
            role: "model".into(),
            filename: "model.gguf".into(),
            url: "https://example.org/model.gguf".into(),
            sha256: "a".repeat(64),
            size_bytes: u64::MAX,
        };
        let projector = ManifestArtifact {
            role: "mmproj".into(),
            filename: "mmproj.gguf".into(),
            size_bytes: 1,
            ..artifact.clone()
        };
        let error = generated_llmfit_model_manifest(
            "qwen_qwen2.5-7b-instruct-q4_k_m",
            vec![artifact, projector],
            &RuntimeManifestStore::default(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("combined artifact size"));
    }

    #[test]
    fn manifest_filename_inference_ignores_the_url_authority() {
        let mut manifest = serde_json::json!({
            "profile_id":"weights",
            "artifact":{"url":"https://weights.gguf?download=true","sha256":"a".repeat(64)}
        });
        assert!(parse_model_manifest_json(&manifest.to_string()).is_err());
        manifest["artifact"]["url"] = "https:////weights.gguf?download=true".into();
        assert!(parse_model_manifest_json(&manifest.to_string()).is_err());
        manifest["artifact"]["filename"] = "model.gguf".into();
        assert_eq!(
            parse_model_manifest_json(&manifest.to_string())
                .unwrap()
                .artifacts[0]
                .filename,
            "model.gguf"
        );
        assert_eq!(
            artifact_url_filename_ref("models/cache://weights.gguf"),
            Some("weights.gguf")
        );
    }

    #[test]
    fn standalone_model_path_respects_the_packaged_filename_and_override() {
        let mut manifest = serde_json::json!({"runtime_id":"llama-cpp","artifacts":[{
            "role":"model","filename":"weights.gguf","url":"https://example.org/weights.gguf","sha256":"a".repeat(64)
        }]});
        for expected in ["/model/weights.gguf", "/model/override.gguf"] {
            assert_eq!(
                parse_model_manifest_json(&manifest.to_string())
                    .unwrap()
                    .runtime_options["MODEL_PATH"],
                expected
            );
            manifest["runtime_options"] = serde_json::json!({"MODEL_PATH":"/model/override.gguf"});
        }
    }

    #[test]
    fn manifest_requires_all_shards_and_starts_with_part_one() {
        let first = serde_json::json!({
            "role": "model",
            "url": "https://example.org/Q4_K_M/M-00001%2DOF%2D00002.GGUF",
            "sha256": "a".repeat(64),
        });
        let mut manifest = serde_json::json!({"runtime_id":"llama-cpp","artifacts":[first]});
        assert!(parse_model_manifest_json(&manifest.to_string()).is_err());
        manifest["artifacts"][0]["filename"] = "model.gguf".into();
        assert!(parse_model_manifest_json(&manifest.to_string()).is_err());
        manifest["artifacts"][0]
            .as_object_mut()
            .unwrap()
            .remove("filename");
        manifest["artifacts"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "role": "model_shard_00002",
                "url": "https://example.org/M-00002-OF-00002.GGUF",
                "sha256": "b".repeat(64),
            }));
        let parsed = parse_model_manifest_json(&manifest.to_string()).unwrap();
        let mut overridden = manifest.clone();
        overridden["runtime_options"] =
            serde_json::json!({"MODEL_PATH":"model/M-00002-of-00002.gguf"});
        assert!(parse_model_manifest_json(&overridden.to_string()).is_err());
        assert_eq!(
            parsed.runtime_options["MODEL_PATH"],
            "/model/M-00001-of-00002.gguf"
        );
        assert_eq!(parsed.artifacts[1].filename, "M-00002-of-00002.gguf");
        let mut custom = manifest.clone();
        custom["artifacts"][0]["filename"] = "M-00001-of-00002.GGUF".into();
        custom["artifacts"][1]["filename"] = "M-00002-of-00002.GGUF".into();
        assert!(parse_model_manifest_json(&custom.to_string()).is_err());
        custom["runtime_id"] = "custom".into();
        custom["use_cases"] = serde_json::json!(["language.summarize"]);
        let parsed_custom = parse_model_manifest_json(&custom.to_string()).unwrap();
        assert_eq!(parsed_custom.artifacts[0].filename, "M-00001-of-00002.GGUF");
        custom["artifacts"][0]["filename"] = "part-a.bin".into();
        custom["artifacts"][1]["filename"] = "part-b.bin".into();
        parse_model_manifest_json(&custom.to_string()).unwrap();
        let mut projector = manifest.clone();
        projector["runtime_options"] =
            serde_json::json!({"MMPROJ_PATH":"/model/M-00001-of-00002.gguf"});
        assert!(parse_model_manifest_json(&projector.to_string()).is_err());
        projector["runtime_options"]["MMPROJ_PATH"] =
            "/model/../model/M-00001-of-00002.gguf".into();
        assert!(parse_model_manifest_json(&projector.to_string()).is_err());
        projector["runtime_options"]["MMPROJ_PATH"] = "model/M-00001-of-00002.gguf".into();
        assert!(parse_model_manifest_json(&projector.to_string()).is_err());
        manifest["artifacts"][1]["url"] =
            "https://mirror.example.org/cache/releases/M-00002-of-00002.gguf".into();
        parse_model_manifest_json(&manifest.to_string()).unwrap();
        manifest["artifacts"][1]["filename"] = parsed.artifacts[1].filename.clone().into();
        manifest["artifacts"][1]["url"] = "https://example.org/N-00002-of-00002.gguf".into();
        assert!(parse_model_manifest_json(&manifest.to_string()).is_err());
        manifest["artifacts"][1]["url"] = "https://example.org/Q8_0/M-00002-of-00002.gguf".into();
        assert!(parse_model_manifest_json(&manifest.to_string()).is_err());
        manifest["artifacts"][1]["url"] = "https://mirror.example.org/Q8_0/M.gguf".into();
        assert!(parse_model_manifest_json(&manifest.to_string()).is_err());
        manifest["artifacts"][1]["url"] = "https://example.org/M-00001-of-00001.gguf".into();
        assert!(parse_model_manifest_json(&manifest.to_string()).is_err());
    }

    #[test]
    fn derives_compact_llm_manifest_fields_from_llmfit_id() {
        let data = r#"
        {
            "llmfit_model_id": "meta-llama/Llama-3.2-3B-Instruct",
            "artifact": {
                "url": "https://example.invalid/Llama-3.2-3B-Instruct-Q4_K_M.gguf?download=1",
                "sha256": "42e64ea673cdfe2512e48df7e7e616ff61a52164dc41e18a9945ca200825a83c"
            }
        }
        "#;

        let manifest = parse_model_manifest_json(data).expect("compact manifest should parse");

        assert_eq!(manifest.profile_id, "meta-llama_llama-3.2-3b-instruct");
        assert_eq!(manifest.model_id, manifest.profile_id);
        assert_eq!(manifest.runtime_id, LLAMA_RUNTIME_ID);
        assert_eq!(manifest.artifacts.len(), 1);
        assert_eq!(manifest.artifacts[0].role, "model");
        assert_eq!(manifest.artifacts[0].filename, "model.gguf");
        assert!(
            manifest
                .use_cases
                .contains(&"language.summarize".to_string())
        );
        assert!(manifest.use_cases.contains(&"language.analyze".to_string()));
        assert!(
            manifest
                .use_cases
                .contains(&"language.translate".to_string())
        );
    }

    #[test]
    fn compact_manifest_normalization_does_not_collapse_underscores() {
        assert_eq!(
            normalize_manifest_id("Org/Foo::Bar").expect("normalize id"),
            "org_foo__bar"
        );
    }

    #[test]
    fn derives_fallback_profile_id_from_artifact_when_no_llmfit_id_exists() {
        let data = r#"
        {
            "artifact": {
                "url": "https://example.invalid/models/stories260K.gguf",
                "sha256": "270cba1bd5109f42d03350f60406024560464db173c0e387d91f0426d3bd256d"
            }
        }
        "#;

        let manifest = parse_model_manifest_json(data).expect("compact manifest should parse");

        assert_eq!(manifest.profile_id, "stories260k_270cba1bd510");
        assert_eq!(manifest.model_id, manifest.profile_id);
        assert_eq!(manifest.runtime_id, LLAMA_RUNTIME_ID);
        assert_eq!(manifest.artifacts[0].filename, "model.gguf");
    }

    #[test]
    fn compact_multi_artifact_manifest_requires_roles() {
        let data = r#"
        {
            "runtime_id": "llm-vision-whisper",
            "use_cases": ["vision.describe"],
            "artifacts": [
                {
                    "url": "https://example.invalid/model.gguf",
                    "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                },
                {
                    "url": "https://example.invalid/mmproj.gguf",
                    "sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                }
            ]
        }
        "#;

        let err = parse_model_manifest_json(data).expect_err("roles should be required");

        assert!(err.to_string().contains("artifact roles"));
    }

    #[test]
    fn compact_multi_artifact_manifest_infers_runtime_from_mmproj() {
        let data = r#"
        {
            "use_cases": ["vision.describe"],
            "artifacts": [
                {
                    "role": "model",
                    "url": "https://example.invalid/model.gguf",
                    "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                },
                {
                    "role": "mmproj",
                    "url": "https://example.invalid/mmproj.gguf",
                    "sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                }
            ]
        }
        "#;

        let manifest = parse_model_manifest_json(data).expect("mmproj should select ML runtime");

        assert_eq!(manifest.runtime_id, LLAMA_RUNTIME_ID);
        assert_eq!(manifest.artifacts[0].filename, "model.gguf");
        assert_eq!(manifest.artifacts[1].filename, "mmproj.gguf");
    }

    #[test]
    fn derives_multimodal_use_cases_without_segmentation() {
        let data = r#"
        {
            "artifacts": [
                {
                    "role": "model",
                    "url": "https://example.invalid/model.gguf",
                    "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                },
                {
                    "role": "mmproj",
                    "url": "https://example.invalid/mmproj.gguf",
                    "sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                }
            ]
        }
        "#;

        let manifest = parse_model_manifest_json(data).expect("mmproj use-cases should derive");

        assert!(manifest.use_cases.contains(&"vision.describe".to_string()));
        assert!(!manifest.use_cases.contains(&"vision.detect".to_string()));
        assert!(manifest.use_cases.contains(&"vision.ocr".to_string()));
        assert!(!manifest.use_cases.contains(&"vision.segment".to_string()));
    }

    #[test]
    fn derives_whisper_use_cases_from_bin_artifact() {
        let data = r#"
        {
            "runtime_id": "llm-vision-whisper",
            "artifact": {
                "url": "https://example.invalid/ggml-small.bin",
                "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            }
        }
        "#;

        let manifest = parse_model_manifest_json(data).expect("whisper manifest should parse");

        assert_eq!(manifest.runtime_id, COMBINED_RUNTIME_ID);
        assert_eq!(manifest.artifacts[0].filename, "model.bin");
        assert_eq!(manifest.use_cases, ["speech.transcribe"]);
    }

    #[test]
    fn speech_only_profiles_select_whisper_and_keep_the_combined_image_as_an_offline_fallback() {
        let manifest = parse_model_manifest_json(
            r#"{
            "profile_id":"speech", "model_id":"speech", "use_cases":["speech.transcribe"],
            "artifact":{"url":"https://example.invalid/model.bin",
                "sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}
        }"#,
        )
        .unwrap();
        assert_eq!(manifest.runtime_id, WHISPER_RUNTIME_ID);
        let mut profile = manifest.into_profile(PathBuf::from("/model"));
        let manifests = RuntimeManifestStore {
            runtimes: [WHISPER_RUNTIME_ID, COMBINED_RUNTIME_ID]
                .into_iter()
                .map(|id| {
                    (
                        id.to_string(),
                        RuntimeManifest {
                            discovery: None,
                            runtime_id: id.to_string(),
                            images: ["cpu", "cuda"]
                                .map(|tag| (tag.to_string(), format!("local/{id}:{tag}")))
                                .into(),
                        },
                    )
                })
                .collect(),
        };
        let candidates = manifests.local_candidates_for_profile(&profile, Variant::Cpu);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].image_ref, "local/whisper-cpp:cpu");
        profile.source = "system".to_string();
        let candidates = manifests.local_candidates_for_profile(&profile, Variant::Cuda);
        assert_eq!(
            candidates
                .iter()
                .map(|candidate| candidate.image_ref.as_str())
                .collect::<Vec<_>>(),
            [
                "local/whisper-cpp:cuda",
                "local/llm-vision-whisper:cuda",
                "local/whisper-cpp:cpu",
                "local/llm-vision-whisper:cpu",
            ]
        );
    }

    #[test]
    fn existing_profiles_find_their_local_release_in_hardware_order() {
        let manifests = RuntimeManifestStore::load_from_dirs(vec![
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../manifests"),
        ])
        .unwrap();
        let mut profile = parse_model_manifest_json(
            r#"{"profile_id":"existing","runtime_id":"llama-cpp","use_cases":["language.summarize"]}"#,
        )
        .unwrap()
        .into_profile(PathBuf::from("/model"));
        let release = manifests.resolve_runtime_candidates(LLAMA_RUNTIME_ID, Variant::Cuda);
        let cuda = &release[0];
        let legacy = cuda.image_ref.split_once('@').unwrap().0;
        let user = tempfile::tempdir().unwrap();
        let system = tempfile::tempdir().unwrap();
        let install = |store: &std::path::Path, image_ref| {
            std::fs::create_dir_all(
                store
                    .join("rootfs")
                    .join(crate::container::store_key(image_ref)),
            )
            .unwrap();
        };
        install(system.path(), legacy);
        install(user.path(), &release.last().unwrap().image_ref);
        let selected = |candidates: &[RuntimeCandidate]| {
            crate::container::first_installed_candidate(candidates, user.path(), system.path())
                .unwrap()
                .clone()
        };
        let candidates = manifests.local_candidates_for_profile(&profile, Variant::Cuda);
        assert_eq!(selected(&candidates).image_ref, legacy);
        assert_eq!(selected(&release).variant, Variant::Cpu);

        let previous = format!("{legacy}@sha256:{}", "a".repeat(64));
        profile.runtime_images = vec![RuntimeImage {
            variant: "cuda".into(),
            image_ref: previous.clone(),
        }];
        let candidates = manifests.local_candidates_for_profile(&profile, Variant::Cuda);
        assert_eq!(selected(&candidates).image_ref, legacy);

        profile.runtime_image_source = RuntimeImageSource::Recorded;
        install(user.path(), &previous);
        install(system.path(), &cuda.image_ref);
        let candidates = manifests.local_candidates_for_profile(&profile, Variant::Cuda);
        assert_eq!(selected(&candidates).image_ref, previous);
        assert_eq!(selected(&release), *cuda);
        let mut cpu_only = manifests.clone();
        cpu_only
            .runtimes
            .get_mut(LLAMA_RUNTIME_ID)
            .unwrap()
            .images
            .retain(|tag, _| tag == "cpu");
        let candidates = cpu_only.local_candidates_for_profile(&profile, Variant::Cuda);
        assert_eq!(selected(&candidates).image_ref, previous);
    }

    #[test]
    fn records_inline_variants_only_when_the_catalog_cannot_serve_them() {
        let mut profile = parse_model_manifest_json(
            r#"{"profile_id":"existing","runtime_id":"llama-cpp","use_cases":["language.summarize"],
            "runtime_images":[{"variant":"cpu","image_ref":"model/runtime:cpu"},
                              {"variant":"cuda","image_ref":"model/runtime:cuda"}]}"#,
        )
        .unwrap()
        .into_profile(PathBuf::from("/model"));
        let runtime = RuntimeManifest {
            discovery: None,
            runtime_id: LLAMA_RUNTIME_ID.into(),
            images: HashMap::from([("vulkan".into(), "catalog/runtime:vulkan".into())]),
        };
        let manifests = RuntimeManifestStore {
            runtimes: HashMap::from([(runtime.runtime_id.clone(), runtime)]),
        };
        manifests.record_runtime_images(&mut profile);
        let offline = RuntimeManifestStore::default();
        let candidates = offline.local_candidates_for_profile(&profile, Variant::Cuda);
        assert_eq!(
            candidates
                .iter()
                .map(|c| c.image_ref.as_str())
                .collect::<Vec<_>>(),
            ["catalog/runtime:vulkan", "model/runtime:cpu"]
        );
    }

    #[test]
    fn accepts_runtime_options() {
        let data = r#"
        {
            "profile_id": "vision-profile",
            "model_id": "vision-model",
            "runtime_id": "llm-vision-whisper",
            "runtime_options": { "VISION_HANDLER": "gemma4" },
            "use_cases": ["vision.describe"],
            "artifacts": []
        }
        "#;

        let manifest = parse_model_manifest_json(data).expect("runtime options should be valid");
        assert_eq!(
            manifest
                .runtime_options
                .get("VISION_HANDLER")
                .map(String::as_str),
            Some("gemma4")
        );
    }

    #[test]
    fn rejects_invalid_runtime_option_key() {
        let data = r#"
        {
            "profile_id": "vision-profile",
            "model_id": "vision-model",
            "runtime_id": "llm-vision-whisper",
            "runtime_options": { "vision_handler": "gemma4" },
            "use_cases": ["vision.describe"],
            "artifacts": []
        }
        "#;

        let err = parse_model_manifest_json(data).expect_err("invalid key should fail");
        assert!(err.to_string().contains("runtime option keys"));
    }

    #[test]
    fn derives_disk_size_from_artifact_sizes() {
        let manifest = ModelManifest {
            profile_id: "sized".to_string(),
            model_id: "sized".to_string(),
            llmfit_model_id: String::new(),
            runtime_id: "stub".to_string(),
            runtime_options: Default::default(),
            tier: String::new(),
            disk_size_gb: 99.0,
            min_ram_gb: 0.0,
            runtime_images: Vec::new(),
            use_cases: vec!["language.summarize".to_string()],
            specializations: Vec::new(),
            artifacts: vec![ManifestArtifact {
                role: "model".to_string(),
                url: "https://example.invalid/model.gguf".to_string(),
                filename: "model.gguf".to_string(),
                sha256: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                    .to_string(),
                size_bytes: 1024 * 1024 * 1024,
            }],
        };

        assert_eq!(manifest_disk_size_gb(&manifest), 1.0);
    }

    #[test]
    fn generated_llmfit_catalog_profile_uses_stable_id_and_language_use_cases() {
        let model =
            crate::llmfit_metadata::find("Qwen/Qwen2.5-7B-Instruct").expect("metadata exists");

        let profile = generated_catalog_profile_from_model(model, &RuntimeManifestStore::default())
            .expect("model should have generated catalog profile");

        assert_eq!(profile.profile_id, "qwen_qwen2.5-7b-instruct-q4_k_m");
        assert_eq!(profile.model_id, profile.profile_id);
        assert_eq!(profile.llmfit_model_id, model.name);
        assert_eq!(profile.runtime_id, LLAMA_RUNTIME_ID);
        assert!(
            profile
                .use_cases
                .contains(&"language.summarize".to_string())
        );
        assert!(!profile.use_cases.contains(&"vision.describe".to_string()));
        assert!(profile.disk_size_gb > 0.0);
    }

    fn test_projector() -> ManifestArtifact {
        ManifestArtifact {
            role: "mmproj".into(),
            filename: "mmproj.gguf".into(),
            url: "https://example.invalid/mmproj-F16.gguf".into(),
            sha256: "b".repeat(64),
            size_bytes: 819_395_232,
        }
    }

    #[test]
    fn saved_discovery_tasks_follow_installed_files_on_every_load() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let runtimes = RuntimeManifestStore::default();
        let model = crate::llmfit_metadata::find("Qwen/Qwen3-VL-2B-Instruct").unwrap();
        let id = generated_llmfit_profile_id(model, &runtimes).unwrap();
        let artifacts = ["model", "mmproj"].map(|role| {
            let filename = format!("{role}.gguf");
            std::fs::write(dir.join(&filename), role).unwrap();
            ManifestArtifact {
                role: role.into(),
                url: format!("https://example.invalid/{role}-Q4_K_M.gguf"),
                filename,
                sha256: {
                    use sha2::{Digest, Sha256};
                    Sha256::digest(role)
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect()
                },
                size_bytes: role.len() as u64,
            }
        });
        let manifest = generated_llmfit_model_manifest(&id, artifacts.into(), &runtimes).unwrap();
        let mut saved = manifest.clone().into_profile(dir.into());
        saved.discovery_repo = Some(model.gguf_sources[0].repo.clone());
        saved.use_cases = vec!["language.embed".into()];
        saved.runtime_options.clear();
        let path = dir.join(format!("{id}.json"));
        let data = serde_json::to_vec(&saved).unwrap();
        std::fs::write(&path, &data).unwrap();
        let catalog = dir.join("catalog");
        let load = || {
            crate::profiles::ProfileStore::load_from_dirs(
                dir,
                std::slice::from_ref(&catalog),
                &dir.join("system"),
            )
            .unwrap()
            .get(&id)
            .unwrap()
            .clone()
        };
        for _ in 0..2 {
            let loaded = load();
            assert_eq!(loaded.use_cases, manifest.use_cases);
            assert_eq!(loaded.runtime_options["VISION_HANDLER"], "qwen3_vl");
            assert_eq!(loaded.discovery_repo, saved.discovery_repo);
            assert_eq!(loaded.gguf_quantization, saved.gguf_quantization);
            assert_eq!(std::fs::read(&path).unwrap(), data);
        }
        let current = load();
        let mut untracked = current.clone();
        untracked.artifact_hashes.retain(|a| a.role != "mmproj");
        std::fs::write(&path, serde_json::to_vec(&untracked).unwrap()).unwrap();
        assert!(!load().supports_use_case("vision.ocr"));

        std::fs::write(&path, serde_json::to_vec(&current).unwrap()).unwrap();
        std::fs::remove_file(dir.join("mmproj.gguf")).unwrap();
        let text = load();
        assert!(text.supports_use_case("language.summarize"));
        assert!(!text.supports_use_case("vision.describe"));
        assert!(!text.runtime_options.contains_key("VISION_HANDLER"));

        std::fs::write(&path, &data).unwrap();
        std::fs::create_dir_all(catalog.join("models")).unwrap();
        std::fs::write(
            catalog.join("models").join(format!("{id}.json")),
            serde_json::json!({
                "runtime_id":"llama-cpp", "use_cases":["language.extract"],
                "artifact":{"url":"https://example.invalid/model.gguf", "sha256":"a".repeat(64)}
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(load().use_cases, saved.use_cases);
    }

    #[test]
    fn discovered_vision_tasks_need_both_vision_metadata_and_a_projector() {
        let mut runtimes = shipped_runtimes();
        let model = crate::llmfit_metadata::find("Qwen/Qwen3-VL-2B-Instruct").unwrap();
        let catalog = generated_catalog_profile_from_model(model, &runtimes).unwrap();
        let id = &catalog.profile_id;
        let mut artifacts = test_gguf_manifest().artifacts;
        let text = generated_llmfit_model_manifest(id, artifacts.clone(), &runtimes).unwrap();
        assert_eq!(text.use_cases, catalog.use_cases);
        assert!(
            text.use_cases
                .iter()
                .all(|task| task.starts_with("language."))
        );

        artifacts.push(test_projector());
        let vision = generated_llmfit_model_manifest(id, artifacts.clone(), &runtimes).unwrap();
        assert_eq!(&vision.use_cases[..text.use_cases.len()], text.use_cases);
        assert_eq!(
            &vision.use_cases[text.use_cases.len()..],
            ["vision.describe", "vision.ocr"]
        );
        assert_eq!(vision.runtime_options["VISION_HANDLER"], "qwen3_vl");

        let chat = crate::llmfit_metadata::find("Qwen/Qwen2.5-7B-Instruct").unwrap();
        assert_eq!(
            generated_llmfit_use_cases(chat, &runtimes, true),
            generated_llmfit_use_cases(chat, &runtimes, false)
        );

        let runtime = runtimes.runtimes.get_mut(LLAMA_RUNTIME_ID).unwrap();
        runtime.discovery = Some(Discovery::Llama {
            task_overrides: vec![TaskOverride {
                models: vec![model.name.clone()],
                use_cases: Some(vec!["language.extract".into()]),
                add_use_cases: vec![],
                remove_use_cases: vec![],
                gguf: None,
            }],
        });
        assert!(!runtimes.prefers_projector(model));
        let restricted = generated_llmfit_model_manifest(id, artifacts, &runtimes).unwrap();
        assert_eq!(restricted.use_cases, ["language.extract"]);
        assert!(!restricted.runtime_options.contains_key("VISION_HANDLER"));
    }

    #[test]
    fn translation_requires_distinct_languages_on_chat_models() {
        let mut model = crate::llmfit_metadata::find("Qwen/Qwen2.5-7B-Instruct")
            .unwrap()
            .clone();
        let runtimes = RuntimeManifestStore::default();
        model.languages = vec!["en".into(), "EN".into(), "on-device".into()];
        assert!(
            !generated_llmfit_use_cases(&model, &runtimes, false)
                .contains(&"language.translate".into())
        );
        for language in ["fr", "fon"] {
            model.languages = vec!["en".into(), language.into()];
            assert!(
                generated_llmfit_use_cases(&model, &runtimes, false)
                    .contains(&"language.translate".into())
            );
        }
        model.use_case = "Code generation".into();
        assert_eq!(
            generated_llmfit_use_cases(&model, &runtimes, false),
            ["language.extract", "language.analyze"]
        );
    }

    #[test]
    fn llmfit_embedding_pipelines_only_offer_embeddings() {
        for name in [
            "nomic-ai/nomic-embed-text-v1.5",
            "mixedbread-ai/mxbai-embed-xsmall-v1",
        ] {
            let model = crate::llmfit_metadata::find(name).expect(name);
            let profile =
                generated_catalog_profile_from_model(model, &RuntimeManifestStore::default())
                    .expect(name);
            assert_eq!(profile.runtime_id, LLAMA_RUNTIME_ID, "{name}");
            assert_eq!(profile.use_cases, ["language.embed"], "{name}");

            let data = serde_json::json!({ "llmfit_model_id": name }).to_string();
            let manifest = parse_model_manifest_json(&data).expect(name);
            assert_eq!(manifest.use_cases, ["language.embed"], "{name}");
        }
    }

    #[test]
    fn llmfit_specialist_pipelines_are_not_advertised_as_general_text_models() {
        for name in [
            "LiquidAI/LFM2-350M-ENJP-MT",
            "LiquidAI/LFM2-Audio-1.5B",
            "LiquidAI/LFM2-ColBERT-350M",
            "rasyosef/splade-tiny",
            "zai-org/GLM-OCR",
        ] {
            let model = crate::llmfit_metadata::find(name).expect(name);
            assert!(
                generated_catalog_profile_from_model(model, &RuntimeManifestStore::default())
                    .is_none(),
                "{name}"
            );

            let data = serde_json::json!({ "llmfit_model_id": name }).to_string();
            let error = parse_model_manifest_json(&data).expect_err(name);
            assert!(
                error.to_string().contains("use_cases are required"),
                "{name}"
            );
        }
    }

    #[test]
    fn explicit_manifest_use_cases_take_precedence_over_pipeline_tags() {
        let data = serde_json::json!({
            "llmfit_model_id": "LiquidAI/LFM2-350M-ENJP-MT",
            "use_cases": ["language.translate"],
        })
        .to_string();
        let manifest = parse_model_manifest_json(&data).expect("explicit translation profile");
        assert_eq!(manifest.use_cases, ["language.translate"]);
    }

    #[test]
    fn generated_llmfit_manifest_uses_resolved_artifacts() {
        let manifest = generated_llmfit_model_manifest(
            "qwen_qwen2.5-7b-instruct-q4_k_m",
            vec![ManifestArtifact {
                role: "model".to_string(),
                url: "https://huggingface.co/unsloth/Qwen2.5-7B-Instruct-GGUF/resolve/main/model.gguf"
                    .to_string(),
                filename: "model.gguf".to_string(),
                sha256: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                    .to_string(),
                size_bytes: 1024 * 1024 * 1024,
            }],
            &RuntimeManifestStore::default(),
        )
        .expect("generated manifest should be valid");

        assert_eq!(manifest.profile_id, "qwen_qwen2.5-7b-instruct-q4_k_m");
        assert_eq!(manifest.model_id, manifest.profile_id);
        assert_eq!(manifest.llmfit_model_id, "Qwen/Qwen2.5-7B-Instruct");
        assert_eq!(manifest.runtime_id, LLAMA_RUNTIME_ID);
        assert_eq!(manifest.disk_size_gb, 1.0);
        assert_eq!(manifest.artifacts[0].filename, "model.gguf");
    }

    #[test]
    fn discovered_coding_profiles_preserve_ids_and_use_cases() {
        let runtimes = RuntimeManifestStore::default();
        for id in [
            "codegemma-2b-q4-k-m",
            "qwen2.5-coder-7b-instruct-q4-k-m",
            "qwen2.5-coder-14b-instruct-q4-k-m",
        ] {
            let model =
                find_generated_llmfit_catalog_model(id, &runtimes).expect("installable model");
            let profile = generated_catalog_profile_from_model(model, &runtimes).unwrap();
            assert_eq!(
                find_generated_llmfit_catalog_model(&profile.profile_id, &runtimes)
                    .unwrap()
                    .name,
                model.name
            );
            let saved = parse_model_manifest_json(
                &serde_json::json!({
                    "profile_id": id, "llmfit_model_id": model.name,
                })
                .to_string(),
            )
            .unwrap()
            .into_profile("/model".into());
            let catalog = list_catalog_profiles_in_dirs(
                vec![],
                &HashMap::from([(id.to_string(), saved)]),
                &runtimes,
            )
            .unwrap();
            assert!(
                catalog
                    .iter()
                    .any(|p| p.profile_id == id && p.llmfit_model_id == model.name)
            );
            assert!(!catalog.iter().any(|p| p.profile_id == profile.profile_id));
            assert_eq!(profile.use_cases, ["language.extract", "language.analyze"]);
            assert_eq!(
                derive_use_cases(LLAMA_RUNTIME_ID, &[], Some(model)).unwrap(),
                profile.use_cases
            );
        }
    }

    fn redundant_llama_override(model: &LlmModel, runtimes: &RuntimeManifestStore) -> bool {
        let defaults = RuntimeManifestStore::default();
        let tasks = |store: &RuntimeManifestStore, has_projector| {
            generated_llmfit_use_cases(model, store, has_projector)
                .into_iter()
                .collect::<HashSet<_>>()
        };
        let pins_source = runtimes.gguf_source(model).is_some_and(|pin| {
            !matches!(model.gguf_sources.as_slice(), [source] if source.repo == pin.repository)
        });
        tasks(runtimes, false) == tasks(&defaults, false)
            && tasks(runtimes, true) == tasks(&defaults, true)
            && !pins_source
            && runtimes.model_quantization(model) == defaults.model_quantization(model)
            && runtimes.requires_projector(model) == defaults.requires_projector(model)
            && runtimes.prefers_projector(model) == defaults.prefers_projector(model)
    }

    #[test]
    fn shipped_llama_overrides_change_tasks_or_download_constraints() {
        let runtimes = shipped_runtimes();
        let Some(Discovery::Llama { task_overrides }) =
            &runtimes.runtimes[LLAMA_RUNTIME_ID].discovery
        else {
            return;
        };
        for id in task_overrides.iter().flat_map(|group| &group.models) {
            let model = crate::llmfit_metadata::find(id).expect(id);
            assert!(runtimes.llama_override(model).is_some(), "{id}");
            assert!(
                !redundant_llama_override(model, &runtimes),
                "redundant llama.cpp task override for {id}: llmfit already infers the same tasks"
            );
        }
    }

    #[test]
    fn multilingual_metadata_can_make_a_translation_override_redundant() {
        let runtimes = shipped_runtimes();
        let mut model = crate::llmfit_metadata::find("Qwen/Qwen2.5-14B-Instruct")
            .unwrap()
            .clone();
        assert!(!redundant_llama_override(&model, &runtimes));
        model.languages = vec!["en".into(), "fr".into()];
        assert!(redundant_llama_override(&model, &runtimes));
    }

    #[test]
    fn discovered_text_profiles_preserve_installed_ids_and_task_groups() {
        let runtimes = shipped_runtimes();
        let mut installed = HashMap::new();
        for id in [
            "llama3.2-3b-instruct-q4-k-m",
            "mistral-7b-instruct-v0.3-q4-k-m",
            "qwen2.5-14b-instruct-q4-k-m",
            "deepseek-r1-distill-qwen-7b-q4-k-m",
        ] {
            let model = find_generated_llmfit_catalog_model(id, &runtimes).expect(id);
            let profile = generated_catalog_profile_from_model(model, &runtimes).unwrap();
            let expected = if id.starts_with("deepseek") {
                vec!["language.summarize", "language.extract", "language.analyze"]
            } else {
                vec![
                    "language.summarize",
                    "language.translate",
                    "language.rephrase",
                    "language.extract",
                    "language.analyze",
                ]
            };
            assert_eq!(profile.use_cases, expected, "{id}");
            let manifest =
                generated_llmfit_model_manifest(id, test_gguf_manifest().artifacts, &runtimes)
                    .unwrap();
            assert_eq!(manifest.use_cases, expected);
            installed.insert(id.to_owned(), manifest.into_profile("/model".into()));
        }
        let catalog = list_catalog_profiles_in_dirs(vec![], &installed, &runtimes).unwrap();
        for saved in installed.values() {
            let mut profiles = catalog
                .iter()
                .filter(|p| p.llmfit_model_id == saved.llmfit_model_id);
            assert_eq!(profiles.next().unwrap().profile_id, saved.profile_id);
            assert!(profiles.next().is_none());
        }
        let other = crate::llmfit_metadata::find("Qwen/Qwen2.5-7B-Instruct").unwrap();
        assert!(
            !generated_llmfit_use_cases(other, &runtimes, false)
                .contains(&"language.translate".into())
        );
    }

    #[test]
    fn gemma_catalog_and_install_offer_the_same_tasks() {
        let runtimes = shipped_runtimes();
        let model = crate::llmfit_metadata::find("google/gemma-4-E4B-it").unwrap();
        let catalog = generated_catalog_profile_from_model(model, &runtimes).unwrap();
        assert_eq!(
            catalog.use_cases,
            [
                "language.summarize",
                "language.translate",
                "language.rephrase",
                "language.extract",
                "language.analyze",
                "language.embed",
                "vision.describe",
                "vision.ocr",
            ]
        );
        let mut artifacts = test_gguf_manifest().artifacts;
        artifacts.push(test_projector());
        let installed =
            generated_llmfit_model_manifest(&catalog.profile_id, artifacts, &runtimes).unwrap();
        assert_eq!(installed.use_cases, catalog.use_cases);
        assert_eq!(installed.runtime_options, catalog.runtime_options);
    }

    #[test]
    fn task_deltas_preserve_optional_vision_and_filter_projector_tasks() {
        let model = crate::llmfit_metadata::find("Qwen/Qwen3-VL-2B-Instruct").unwrap();
        let mut runtimes = shipped_runtimes();
        let runtime = runtimes.runtimes.get_mut(LLAMA_RUNTIME_ID).unwrap();
        runtime.discovery = Some(
            serde_json::from_value(serde_json::json!({
                "task_overrides": [{
                    "models": [model.name],
                    "add_use_cases": ["language.embed"],
                    "remove_use_cases": ["vision.ocr"]
                }]
            }))
            .unwrap(),
        );
        assert!(runtimes.prefers_projector(model));
        assert!(!runtimes.requires_projector(model));
        let mut expected =
            generated_llmfit_use_cases(model, &RuntimeManifestStore::default(), false);
        expected.push("language.embed".into());
        assert_eq!(
            generated_llmfit_use_cases(model, &runtimes, false),
            expected
        );
        expected.push("vision.describe".into());
        assert_eq!(generated_llmfit_use_cases(model, &runtimes, true), expected);
    }

    #[test]
    fn vision_only_deltas_need_a_projector_and_at_least_one_remaining_task() {
        let model = crate::llmfit_metadata::find("Qwen/Qwen3-VL-2B-Instruct").unwrap();
        let mut runtimes = shipped_runtimes();
        let mut removed = generated_llmfit_use_cases(model, &runtimes, false);
        removed.push("vision.ocr".into());
        let set_removals = |store: &mut RuntimeManifestStore, tasks: Vec<String>| {
            store.runtimes.get_mut(LLAMA_RUNTIME_ID).unwrap().discovery = Some(Discovery::Llama {
                task_overrides: vec![TaskOverride {
                    models: vec![model.name.clone()],
                    use_cases: None,
                    add_use_cases: vec![],
                    remove_use_cases: tasks,
                    gguf: None,
                }],
            });
        };
        set_removals(&mut runtimes, removed.clone());
        let catalog = generated_catalog_profile_from_model(model, &runtimes).unwrap();
        assert_eq!(catalog.use_cases, ["vision.describe"]);
        assert!(runtimes.requires_projector(model));
        let mut artifacts = test_gguf_manifest().artifacts;
        artifacts.push(test_projector());
        let installed =
            generated_llmfit_model_manifest(&catalog.profile_id, artifacts, &runtimes).unwrap();
        assert_eq!(installed.use_cases, catalog.use_cases);

        removed.push("vision.describe".into());
        set_removals(&mut runtimes, removed);
        assert!(generated_catalog_profile_from_model(model, &runtimes).is_none());
    }

    #[test]
    fn packaged_gguf_pin_replaces_runtime_task_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let models = dir.path().join("models");
        std::fs::create_dir(&models).unwrap();
        let pin = serde_json::json!({
            "llmfit_model_id": "Qwen/Qwen2.5-14B-Instruct",
            "use_cases": ["language.summarize"],
            "artifact": {
                "url": "https://example.invalid/pinned-Q4_K_M.gguf",
                "sha256": "b".repeat(64),
                "size_bytes": 1073741824
            }
        });
        std::fs::write(models.join("pinned.json"), pin.to_string()).unwrap();
        let catalog = list_catalog_profiles_in_dirs(
            vec![dir.path().to_owned()],
            &HashMap::new(),
            &shipped_runtimes(),
        )
        .unwrap();
        let mut matches = catalog
            .iter()
            .filter(|p| p.llmfit_model_id == "Qwen/Qwen2.5-14B-Instruct");
        let pinned = matches.next().unwrap();
        assert!(matches.next().is_none());
        assert_eq!(pinned.profile_id, "pinned");
        assert_eq!(pinned.use_cases, ["language.summarize"]);
        assert_eq!(pinned.disk_size_gb, 1.0);
    }

    #[test]
    fn llama_discovery_rejects_conflicting_or_unsupported_tasks() {
        let mut data = serde_json::json!({
            "runtime_id": "llama-cpp",
            "images": {"cpu": "example/llama:cpu"},
            "discovery": {"task_overrides": [
                {"models": ["org/model"], "use_cases": ["language.translate"]},
                {"models": ["org/model"], "use_cases": ["language.summarize"]}
            ]}
        });
        assert!(parse_runtime_manifest_json(&data.to_string()).is_err());
        data["discovery"]["task_overrides"][1]["models"][0] = "org/another".into();
        parse_runtime_manifest_json(&data.to_string()).unwrap();
        for task in ["speech.transcribe", "language.classify", "language.unknown"] {
            data["discovery"]["task_overrides"][1]["use_cases"][0] = task.into();
            assert!(parse_runtime_manifest_json(&data.to_string()).is_err());
        }
        for mut invalid in [
            serde_json::json!({"use_cases": [], "add_use_cases": ["language.embed"]}),
            serde_json::json!({"use_cases": ["language.extract"], "remove_use_cases": ["vision.ocr"]}),
            serde_json::json!({"add_use_cases": ["language.embed"], "remove_use_cases": ["language.embed"]}),
            serde_json::json!({"add_use_cases": ["language.embed", "language.embed"]}),
            serde_json::json!({"add_use_cases": ["language.classify"]}),
            serde_json::json!({"remove_use_cases": ["vision.detect"]}),
        ] {
            invalid["models"] = serde_json::json!(["org/another"]);
            data["discovery"]["task_overrides"][1] = invalid;
            assert!(
                parse_runtime_manifest_json(&data.to_string()).is_err(),
                "{data}"
            );
        }
    }

    #[test]
    fn discovered_whisper_profiles_keep_their_speech_tasks_and_quantization() {
        let profiles =
            list_catalog_profiles_in_dirs(vec![], &HashMap::new(), &shipped_runtimes()).unwrap();
        for (variant, quant) in [
            ("tiny", "Q5_1"),
            ("tiny.en", "Q5_1"),
            ("base", "Q5_1"),
            ("base.en", "Q5_1"),
            ("small", "Q5_1"),
            ("small.en", "Q5_1"),
            ("medium", "Q5_0"),
            ("large-v3", "Q5_0"),
            ("large-v3-turbo", "Q5_0"),
        ] {
            let id = format!(
                "whisper-{variant}-{}",
                quant.to_lowercase().replace('_', "-")
            );
            let profile = profiles.iter().find(|p| p.profile_id == id).expect(&id);
            assert_eq!(profile.llmfit_model_id, format!("openai/whisper-{variant}"));
            assert_eq!(profile.runtime_id, WHISPER_RUNTIME_ID);
            assert_eq!(profile.quantization_override.as_deref(), Some(quant));
            assert!(profile.disk_size_gb > 0.0);
            if variant.ends_with(".en") || variant == "large-v3-turbo" {
                assert_eq!(profile.use_cases, ["speech.transcribe"]);
            } else {
                assert_eq!(profile.use_cases, ["speech.transcribe", "speech.translate"]);
            }
        }
    }

    #[test]
    fn whisper_variants_select_published_files_and_speech_tasks() {
        let runtimes = shipped_runtimes();
        let medium = crate::llmfit_metadata::find("openai/whisper-medium").unwrap();
        let (rule, _) = runtimes.whisper_model(medium).unwrap();
        for variant in ["tiny", "tiny.en", "base", "base.en", "small", "small.en"] {
            assert_eq!(rule.filename(variant), format!("ggml-{variant}-q5_1.bin"));
            assert_eq!(rule.encoding(variant).bytes_per_weight, 0.75);
            if variant.ends_with(".en") {
                assert_eq!(rule.use_cases(variant), ["speech.transcribe"]);
            } else {
                assert_eq!(rule.use_cases(variant), WHISPER_USE_CASES);
            }
        }
        assert_eq!(rule.filename("medium.en"), "ggml-medium.en-q5_0.bin");
        assert_eq!(rule.use_cases("medium.en"), ["speech.transcribe"]);
        assert_eq!(rule.filename("large-v2"), "ggml-large-v2-q5_0.bin");
    }

    #[test]
    fn whisper_override_controls_catalog_lookup_and_disk_estimate() {
        // Exercise the override with a model in llmfit's embedded ASR catalog.
        let mut runtimes = shipped_runtimes();
        let runtime = runtimes.runtimes.get_mut(WHISPER_RUNTIME_ID).unwrap();
        let Some(Discovery::Whisper(rule)) = &mut runtime.discovery else {
            panic!("missing Whisper discovery");
        };
        rule.quantization_overrides[0]
            .variants
            .push("medium".into());
        let id = "whisper-medium-q5-1";
        let model = find_generated_llmfit_catalog_model(id, &runtimes).unwrap();
        let profile = generated_catalog_profile_from_model(model, &runtimes).unwrap();
        assert_eq!(profile.profile_id, id);
        assert_eq!(profile.quantization_override.as_deref(), Some("Q5_1"));
        assert_eq!(
            profile.disk_size_gb,
            model.params_b() * 0.75 * 1e9 / 1_073_741_824.0
        );
        let (rule, variant) = runtimes.whisper_model(model).unwrap();
        assert_eq!(rule.filename(variant), "ggml-medium-q5_1.bin");
    }

    #[test]
    fn whisper_runtime_controls_discovery_without_model_manifests() {
        let model = crate::llmfit_metadata::find("openai/whisper-medium").unwrap();
        assert!(
            generated_catalog_profile_from_model(model, &RuntimeManifestStore::default()).is_none()
        );
        let mut data = serde_json::json!({
            "runtime_id": "whisper-cpp",
            "images": {"cpu": "example/whisper:cpu"},
            "discovery": {
                "model_prefix": "openai/whisper-",
                "repository": "example/speech",
                "filename": "{variant}-{quantization}.bin",
                "quantization": "Q8_0",
                "bytes_per_weight": 1.0625,
                "transcription_only_suffixes": ["medium"]
            }
        });
        let runtime = parse_runtime_manifest_json(&data.to_string()).unwrap();
        let runtimes = RuntimeManifestStore {
            runtimes: HashMap::from([(runtime.runtime_id.clone(), runtime)]),
        };
        let profile = generated_catalog_profile_from_model(model, &runtimes).unwrap();
        assert_eq!(profile.profile_id, "whisper-medium-q8-0");
        assert_eq!(profile.use_cases, ["speech.transcribe"]);
        assert_eq!(profile.quantization_override.as_deref(), Some("Q8_0"));
        let (rule, variant) = runtimes.whisper_model(model).unwrap();
        assert_eq!(rule.repository, "example/speech");
        assert_eq!(rule.filename(variant), "medium-q8_0.bin");
        assert!(find_generated_llmfit_catalog_model("whisper-medium-q5-0", &runtimes).is_none());
        for (field, invalid) in [
            ("filename", serde_json::json!("../{variant}.bin")),
            ("filename", serde_json::json!("same.bin")),
            ("repository", serde_json::json!("example/../speech")),
            ("bytes_per_weight", serde_json::json!(0)),
            (
                "quantization_overrides",
                serde_json::json!([{
                    "variants": ["tiny", "tiny"], "quantization": "Q5_1", "bytes_per_weight": 0.75
                }]),
            ),
            (
                "quantization_overrides",
                serde_json::json!([{
                    "variants": ["tiny"], "quantization": "Q5_1", "bytes_per_weight": 0
                }]),
            ),
        ] {
            let mut bad = data.clone();
            bad["discovery"][field] = invalid;
            assert!(parse_runtime_manifest_json(&bad.to_string()).is_err());
        }
        data["discovery"]["model_prefix"] = "other/whisper-".into();
        let other = parse_runtime_manifest_json(&data.to_string()).unwrap();
        let other = RuntimeManifestStore {
            runtimes: HashMap::from([(other.runtime_id.clone(), other)]),
        };
        assert!(generated_catalog_profile_from_model(model, &other).is_none());
    }

    #[test]
    fn whisper_medium_disk_estimate_uses_the_embedded_parameter_count() {
        let model = crate::llmfit_metadata::find("openai/whisper-medium").unwrap();
        let profile = generated_catalog_profile_from_model(model, &shipped_runtimes()).unwrap();
        assert!((0.48..0.51).contains(&profile.disk_size_gb));
    }

    #[test]
    fn packaged_whisper_pin_replaces_discovery() {
        let dir = tempfile::tempdir().unwrap();
        let models = dir.path().join("models");
        std::fs::create_dir(&models).unwrap();
        let pin = serde_json::json!({
            "runtime_id": "whisper-cpp",
            "llmfit_model_id": "openai/whisper-medium",
            "use_cases": ["speech.transcribe"],
            "artifact": {
                "url": "https://example.org/medium.bin",
                "sha256": "a".repeat(64),
                "size_bytes": 1073741824
            }
        });
        std::fs::write(models.join("whisper-medium-q5-0.json"), pin.to_string()).unwrap();
        let catalog = list_catalog_profiles_in_dirs(
            vec![dir.path().to_owned()],
            &HashMap::new(),
            &shipped_runtimes(),
        )
        .unwrap();
        let mut matches = catalog
            .iter()
            .filter(|p| p.llmfit_model_id == "openai/whisper-medium");
        let profile = matches.next().unwrap();
        assert!(matches.next().is_none());
        assert_eq!(profile.use_cases, ["speech.transcribe"]);
        assert_eq!(profile.disk_size_gb, 1.0);
        assert_eq!(profile.quantization_override, None);
    }

    #[test]
    fn generated_llmfit_catalog_profiles_include_models_without_manifests() {
        let profiles = list_catalog_profiles_in_dirs(
            vec![],
            &HashMap::new(),
            &RuntimeManifestStore::default(),
        )
        .unwrap();

        assert!(profiles.iter().any(|profile| {
            profile.profile_id == "qwen_qwen2.5-7b-instruct-q4_k_m"
                && profile.llmfit_model_id == "Qwen/Qwen2.5-7B-Instruct"
        }));
    }

    #[test]
    fn tts_models_are_not_generated() {
        for model in crate::llmfit_metadata::all()
            .iter()
            .filter(|model| Capability::infer(model).contains(&Capability::Tts))
        {
            assert!(
                generated_catalog_profile_from_model(model, &RuntimeManifestStore::default())
                    .is_none(),
                "unsupported TTS architecture was generated: {} {:?}",
                model.name,
                model.architecture
            );
        }
    }

    #[test]
    fn validates_profile_library_model_manifests() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../manifests");
        for manifest in load_pinned_manifests(std::slice::from_ref(&dir)).unwrap() {
            if manifest.runtime_id == SYSTEMONE_RUNTIME_ID {
                assert_eq!(manifest.use_cases, ["language.classify"]);
            } else {
                assert!(
                    !manifest
                        .use_cases
                        .iter()
                        .any(|token| token == "language.classify")
                );
            }
            if !matches!(
                manifest.runtime_id.as_str(),
                "vision-foundation" | SYSTEMONE_RUNTIME_ID
            ) {
                assert!(!manifest.llmfit_model_id.is_empty());
                assert!(
                    crate::llmfit_metadata::find(&manifest.llmfit_model_id).is_some(),
                    "{} is missing from llmfit metadata",
                    manifest.llmfit_model_id
                );
            }
            assert!(manifest_disk_size_gb(&manifest) > 0.0);
        }

        let use_cases: HashSet<_> =
            list_catalog_profiles_in_dirs(vec![dir], &HashMap::new(), &shipped_runtimes())
                .unwrap()
                .into_iter()
                .flat_map(|profile| profile.use_cases)
                .collect();
        assert!(use_cases.contains("language.extract"));
        assert!(use_cases.contains("language.classify"));
        assert!(use_cases.contains("vision.describe"));
        assert!(use_cases.contains("vision.depth"));
    }

    #[test]
    fn manifest_tiers_follow_discovery_unless_overridden() {
        let model = crate::llmfit_metadata::find("google/codegemma-2b").unwrap();
        let generated =
            generated_catalog_profile_from_model(model, &RuntimeManifestStore::default()).unwrap();
        let mut data = serde_json::json!({"llmfit_model_id": model.name, "min_ram_gb": 32.0});
        let manifest = parse_model_manifest_json(&data.to_string()).unwrap();
        assert_eq!(manifest.tier, generated.tier);
        assert_eq!(manifest.tier, "small");
        data["tier"] = "large".into();
        assert_eq!(
            parse_model_manifest_json(&data.to_string()).unwrap().tier,
            "large"
        );
    }

    #[test]
    fn tiers_without_llmfit_use_declared_memory() {
        assert_eq!(catalog_tier(None, 0.0), "balanced");
        assert_eq!(catalog_tier(None, 4.0), "small");
        assert_eq!(catalog_tier(None, 16.0), "balanced");
        assert_eq!(catalog_tier(None, 17.0), "large");
    }

    #[test]
    fn vision_release_rejects_conflicting_ids_and_invalid_assets() {
        let data: serde_json::Value = serde_json::from_str(include_str!(
            "../../../manifests/runtimes/vision-foundation.json"
        ))
        .unwrap();
        for (field, value) in [
            ("profile_id", "yolo26n".into()),
            ("name", "../checkpoint.pt".into()),
            ("use_case", "language.analyze".into()),
            ("sha256", "invalid".into()),
            ("size_bytes", 0.into()),
        ] {
            let mut bad = data.clone();
            bad["discovery"]["assets"][1][field] = value;
            assert!(
                parse_runtime_manifest_json(&bad.to_string()).is_err(),
                "{field}"
            );
        }
    }

    #[test]
    fn release_assets_preserve_profile_ids_and_accept_individual_pins() {
        let dir = tempfile::tempdir().unwrap();
        let models = dir.path().join("models");
        std::fs::create_dir(&models).unwrap();
        let dirs = vec![
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../manifests"),
            dir.path().to_owned(),
        ];
        for (id, name, runtime, task, filename) in [
            (
                "yolo26n",
                "yolo26n.pt",
                "vision-foundation",
                "vision.detect",
                "model.pt",
            ),
            (
                "sam2.1-tiny-ultralytics",
                "sam2.1_t.pt",
                "vision-foundation",
                "vision.segment",
                "model.pt",
            ),
            (
                "yolo26n-depth",
                "yolo26n-depth.pt",
                "vision-foundation",
                "vision.depth",
                "model.pt",
            ),
            (
                "elephant-1-q4-k-m",
                "elephant-1-Q4_K_M.gguf",
                SYSTEMONE_RUNTIME_ID,
                "language.classify",
                "model.gguf",
            ),
        ] {
            let manifest = find_model_manifest_in_dirs(id, dirs.clone())
                .unwrap()
                .unwrap();
            assert_eq!(manifest.runtime_id, runtime);
            assert_eq!(manifest.use_cases, [task]);
            assert_eq!(manifest.artifacts.len(), 1);
            assert_eq!(manifest.artifacts[0].filename, filename);
            assert!(manifest.artifacts[0].url.ends_with(&format!("/{name}")));
            assert!(manifest_disk_size_gb(&manifest) > 0.0);
        }
        let pin = serde_json::json!({
            "runtime_id":"vision-foundation", "use_cases":["vision.detect"],
            "artifact":{"url":"https://example.invalid/model.pt","sha256":"a".repeat(64),"size_bytes":1073741824}
        });
        std::fs::write(models.join("yolo26n.json"), pin.to_string()).unwrap();
        let manifest = find_model_manifest_in_dirs("yolo26n", dirs.clone())
            .unwrap()
            .unwrap();
        assert_eq!(manifest.artifacts[0].sha256, "a".repeat(64));
        let catalog =
            list_catalog_profiles_in_dirs(dirs, &HashMap::new(), &shipped_runtimes()).unwrap();
        let mut matches = catalog.iter().filter(|p| p.profile_id == "yolo26n");
        assert_eq!(matches.next().unwrap().disk_size_gb, 1.0);
        assert!(matches.next().is_none());
    }

    #[test]
    fn catalog_keeps_packaged_profile_with_retired_metadata_id() {
        let dir = tempfile::tempdir().unwrap();
        let models = dir.path().join("models");
        std::fs::create_dir(&models).unwrap();
        std::fs::write(models.join("retained.json"), r#"{
            "llmfit_model_id":"retired/model", "min_ram_gb":4,
            "artifact":{"url":"https://example.invalid/model.gguf","sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}
        }"#).unwrap();
        std::fs::write(
            models.join("empty.json"),
            r#"{"llmfit_model_id":"retired/model"}"#,
        )
        .unwrap();
        let catalog = list_catalog_profiles_in_dirs(
            vec![dir.path().to_owned()],
            &HashMap::new(),
            &RuntimeManifestStore::default(),
        )
        .unwrap();
        assert!(!catalog.iter().any(|p| p.profile_id == "empty"));
        let profile = catalog.iter().find(|p| p.profile_id == "retained").unwrap();
        assert_eq!(profile.min_ram_gb, 4.0);
        assert_eq!(profile.runtime_id, LLAMA_RUNTIME_ID);
    }

    #[test]
    fn profile_library_does_not_duplicate_same_runtime_artifacts() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../manifests");
        let mut profiles_by_signature: HashMap<String, Vec<String>> = HashMap::new();
        for manifest in load_pinned_manifests(&[dir]).unwrap() {
            let mut artifacts = manifest
                .artifacts
                .iter()
                .map(|artifact| format!("{}:{}:{}", artifact.role, artifact.url, artifact.sha256))
                .collect::<Vec<_>>();
            artifacts.sort();
            let signature = format!("{}|{}", manifest.runtime_id, artifacts.join("|"));
            profiles_by_signature
                .entry(signature)
                .or_default()
                .push(manifest.profile_id);
        }

        let duplicates = profiles_by_signature
            .into_values()
            .filter(|profiles| profiles.len() > 1)
            .collect::<Vec<_>>();

        assert!(
            duplicates.is_empty(),
            "profiles with identical runtime/artifacts should be merged: {duplicates:?}"
        );
    }

    #[test]
    fn validates_profile_library_runtime_manifests() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../manifests/runtimes");
        let mut count = 0;
        for entry in std::fs::read_dir(&dir).expect("read profile library runtime manifests") {
            let path = entry.expect("read profile library runtime entry").path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let data =
                std::fs::read_to_string(&path).expect("read profile library runtime manifest");
            let runtime = parse_runtime_manifest_json(&data)
                .expect("profile library runtime manifest should be valid");
            for (variant, image_ref) in runtime.images {
                let (name, digest) = image_ref
                    .split_once("@sha256:")
                    .unwrap_or_else(|| panic!("release image is not pinned: {image_ref}"));
                assert_eq!(name.rsplit_once(':').unwrap().1, variant);
                validate_sha256(digest).unwrap();
            }
            count += 1;
        }
        assert!(
            count >= 1,
            "expected at least 1 profile library runtime manifest"
        );
    }

    #[test]
    fn rejects_unknown_use_case() {
        let data = r#"
        {
            "profile_id": "stub",
            "model_id": "stub",
            "runtime_id": "stub",
            "use_cases": ["language.magic"],
            "artifacts": []
        }
        "#;

        let err = parse_model_manifest_json(data).expect_err("unknown use-case should fail");

        assert!(err.to_string().contains("unsupported use-case"));
    }

    #[test]
    fn rejects_artifact_path_traversal() {
        let data = r#"
        {
            "profile_id": "bad",
            "model_id": "bad",
            "runtime_id": "stub",
            "use_cases": ["language.summarize"],
            "artifacts": [{
                "role": "model",
                "url": "https://example.invalid/model.gguf",
                "filename": "../model.gguf",
                "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "size_bytes": 123
            }]
        }
        "#;

        let err = parse_model_manifest_json(data).expect_err("path traversal should fail");

        assert!(err.to_string().contains("path separators"));
    }

    #[test]
    fn model_directory_allows_nested_relative_names() {
        assert!(validate_model_id("group/model").is_ok());
        for id in ["", ".", "..", "group/../model", "/model"] {
            assert!(validate_model_id(id).is_err());
        }
    }

    #[test]
    fn rejects_non_component_profile_id_before_install() {
        let manifest = r#"{"profile_id":"group/model","model_id":"group/model","runtime_id":"stub","use_cases":["language.summarize"],"artifacts":[]}"#;
        let error = parse_model_manifest_json(manifest).unwrap_err();
        assert!(error.to_string().contains("profile_id"));
    }

    #[test]
    fn rejects_duplicate_artifact_roles() {
        let data = r#"
        {
            "profile_id": "bad",
            "model_id": "bad",
            "runtime_id": "stub",
            "use_cases": ["vision.describe"],
            "artifacts": [
                {
                    "role": "model",
                    "url": "https://example.invalid/model.gguf",
                    "filename": "model.gguf",
                    "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                },
                {
                    "role": "model",
                    "url": "https://example.invalid/mmproj.gguf",
                    "filename": "mmproj.gguf",
                    "sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                }
            ]
        }
        "#;

        let err = parse_model_manifest_json(data).expect_err("duplicate role should fail");

        assert!(err.to_string().contains("duplicate artifact role"));
    }

    #[test]
    fn rejects_duplicate_artifact_filenames() {
        let data = r#"
        {
            "profile_id": "bad",
            "model_id": "bad",
            "runtime_id": "stub",
            "use_cases": ["speech.transcribe"],
            "artifacts": [
                {
                    "role": "config",
                    "url": "https://example.invalid/config.json",
                    "filename": "same.json",
                    "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                },
                {
                    "role": "vocab",
                    "url": "https://example.invalid/vocab.json",
                    "filename": "same.json",
                    "sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                }
            ]
        }
        "#;

        let err = parse_model_manifest_json(data).expect_err("duplicate filename should fail");
        assert!(err.to_string().contains("duplicate artifact filename"));
    }

    #[test]
    fn validates_runtime_manifest() {
        let data = r#"
        {
            "runtime_id": "stub",
            "images": {
                "cpu": "localhost/aileron/stub:cpu"
            }
        }
        "#;

        parse_runtime_manifest_json(data).expect("valid runtime manifest");
    }

    #[test]
    fn rejects_unknown_runtime_variant() {
        let data = r#"
        {
            "runtime_id": "stub",
            "images": {
                "quantum": "localhost/aileron/stub:quantum"
            }
        }
        "#;

        let err = parse_runtime_manifest_json(data).expect_err("unknown variant should fail");

        assert!(err.to_string().contains("unsupported runtime variant"));
    }

    #[test]
    fn rejects_unknown_model_tier() {
        let data = r#"
        {
            "profile_id": "stub",
            "model_id": "stub",
            "runtime_id": "stub",
            "tier": "tiny-ish",
            "use_cases": ["language.summarize"],
            "artifacts": []
        }
        "#;

        let err = parse_model_manifest_json(data).expect_err("unknown tier should fail");

        assert!(err.to_string().contains("unsupported model tier"));
    }

    fn test_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "aileron-{name}-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ))
    }
}
