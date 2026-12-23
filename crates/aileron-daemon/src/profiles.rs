use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::assignments::Published;
use crate::hardware::Variant;
use crate::manifests::{self, RuntimeManifestStore};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeImage {
    pub variant: String,
    pub image_ref: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "bool", into = "bool")]
pub enum RuntimeImageSource {
    #[default]
    LegacyHints,
    Recorded,
}

impl From<bool> for RuntimeImageSource {
    fn from(resolved: bool) -> Self {
        if resolved {
            Self::Recorded
        } else {
            Self::LegacyHints
        }
    }
}

impl From<RuntimeImageSource> for bool {
    fn from(source: RuntimeImageSource) -> Self {
        source == RuntimeImageSource::Recorded
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeCandidate {
    pub variant: Variant,
    pub image_ref: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactHash {
    #[serde(default)]
    pub role: String,
    pub filename: String,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Profile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discovery_repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gguf_quantization: Option<String>,
    pub profile_id: String,
    pub model_id: String,
    #[serde(default)]
    pub llmfit_model_id: String,
    pub runtime_id: String,
    #[serde(default)]
    pub runtime_options: HashMap<String, String>,
    pub artifact_path: PathBuf,
    #[serde(default)]
    pub runtime_images: Vec<RuntimeImage>,
    #[serde(default, rename = "runtime_images_resolved")]
    pub runtime_image_source: RuntimeImageSource,
    pub use_cases: Vec<String>,
    #[serde(default)]
    pub specializations: Vec<String>,
    #[serde(default)]
    pub artifact_hashes: Vec<ArtifactHash>,
    pub installed_at: String,
    #[serde(default = "default_source")]
    pub source: String,
}

#[derive(Debug, Clone, Default)]
pub struct ProfileStore {
    profiles: HashMap<String, Profile>,
    system_profiles: HashMap<String, Profile>,
}

impl ProfileStore {
    pub fn load() -> Result<Self> {
        Self::load_from_dirs(
            &profiles_dir(),
            &manifests::manifest_dirs(),
            &system_data_dir().join("models"),
        )
    }

    pub(crate) fn load_from_dirs(dir: &Path, dirs: &[PathBuf], models: &Path) -> Result<Self> {
        let runtimes = RuntimeManifestStore::load_from_dirs(dirs.to_vec())?;
        let pins = manifests::pinned_manifests(dirs, &runtimes)?;
        let system_profiles = load_system_profiles(&pins, models)?;
        if !dir.exists() {
            return Ok(Self {
                profiles: HashMap::new(),
                system_profiles,
            });
        }

        let pinned = pins.iter().map(|m| m.profile_id.clone()).collect();
        let mut profiles = HashMap::new();
        for entry in std::fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let data = std::fs::read_to_string(&path)
                .with_context(|| format!("read profile {}", path.display()))?;
            let mut profile: Profile = serde_json::from_str(&data)
                .with_context(|| format!("parse profile {}", path.display()))?;
            manifests::refresh_discovered_tasks(&mut profile, &pinned, &runtimes);
            profile.retain_compatible_use_cases();
            if profile.supports_use_case("speech.translate")
                && crate::manifests::validate_profile_id(&profile.profile_id).is_ok()
                && let Some(manifest) = pins.iter().find(|m| m.profile_id == profile.profile_id)
            {
                profile.apply_catalog_speech_capability(manifest);
            }
            profiles.insert(profile.profile_id.clone(), profile);
        }

        Ok(Self {
            profiles,
            system_profiles,
        })
    }

    pub fn all(&self) -> impl Iterator<Item = &Profile> {
        self.profiles
            .values()
            .chain(
                self.system_profiles
                    .iter()
                    .filter_map(|(profile_id, profile)| {
                        (!self.profiles.contains_key(profile_id)).then_some(profile)
                    }),
            )
    }

    pub fn get(&self, profile_id: &str) -> Option<&Profile> {
        self.profiles
            .get(profile_id)
            .or_else(|| self.system_profile(profile_id))
    }

    pub(crate) fn system_profile(&self, profile_id: &str) -> Option<&Profile> {
        self.system_profiles.get(profile_id)
    }

    pub(crate) fn record_discovery_repo(&mut self, id: &str, repo: String) -> Result<()> {
        let profile = self.profiles.get_mut(id).context("Profile not found")?;
        anyhow::ensure!(profile.discovery_repo.is_none(), "Source already recorded");
        let mut updated = profile.clone();
        updated.discovery_repo = Some(repo);
        let publication = crate::assignments::write_atomic(&profile_path(id)?, |file| {
            Ok(serde_json::to_writer_pretty(file, &updated)?)
        })?;
        *profile = updated;
        publication.check_durability()
    }

    pub(crate) fn insert(
        &mut self,
        profile: Profile,
        assignments: &mut crate::assignments::Assignments,
        auto_assigned: &[String],
    ) -> Result<Published> {
        validate_profile(&profile)?;
        let path = profile_path(&profile.profile_id)?;
        let publication = assignments.with_profile_change(
            &data_dir(),
            &profile.profile_id,
            |next| {
                next.0.retain(|task, assigned| {
                    assigned != &profile.profile_id || profile.supports_use_case(task)
                });
                for use_case in auto_assigned {
                    next.assign_in_memory(use_case.clone(), profile.profile_id.clone());
                }
            },
            || {
                crate::assignments::write_atomic(&path, |file| {
                    Ok(serde_json::to_writer_pretty(file, &profile)?)
                })
                .with_context(|| format!("write profile {}", path.display()))
            },
        )?;
        self.profiles.insert(profile.profile_id.clone(), profile);
        Ok(publication)
    }

    pub(crate) fn remove(
        &mut self,
        profile_id: &str,
        assignments: &mut crate::assignments::Assignments,
    ) -> Result<(Option<Profile>, Published)> {
        if !self.profiles.contains_key(profile_id) && self.system_profiles.contains_key(profile_id)
        {
            bail!("system-backed profile cannot be deleted: {profile_id}");
        }
        let path = profile_path(profile_id)?;
        let publication = assignments.with_profile_change(
            &data_dir(),
            profile_id,
            |next| next.remove_profile_in_memory(profile_id),
            || {
                crate::assignments::remove_atomic(&path)
                    .with_context(|| format!("remove {}", path.display()))
            },
        )?;
        let removed = self.profiles.remove(profile_id);
        Ok((removed, publication))
    }
}

// Before reclaiming files, make sure a crash cannot restore either the old
// profile name or an unlinked undo journal that references them.
pub(crate) fn sync_profile_directories() -> std::io::Result<()> {
    for path in [profiles_dir(), data_dir()] {
        match std::fs::File::open(path) {
            Ok(directory) => directory.sync_all()?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

impl Profile {
    pub(crate) fn installed_quant(
        &self,
        catalog: Option<&crate::manifests::GgufDownload>,
    ) -> Option<String> {
        self.gguf_quantization
            .clone()
            .or_else(|| {
                self.gguf_model_hash()
                    .and_then(|a| crate::manifests::gguf_quantization(&a.filename))
            })
            .or_else(|| {
                catalog
                    .filter(|d| self.matches_model_digest(d))
                    .and_then(|d| d.quant.clone())
            })
    }

    pub(crate) fn fit_metadata(&self) -> (String, Option<String>) {
        let quant = self.installed_quant(None);
        if !self.llmfit_model_id.trim().is_empty() && quant.is_some() {
            return (self.llmfit_model_id.clone(), quant);
        }
        let catalog = crate::manifests::list_catalog_profiles()
            .ok()
            .and_then(|profiles| {
                profiles
                    .into_iter()
                    .find(|p| p.profile_id == self.profile_id)
            });
        let quant =
            quant.or_else(|| self.installed_quant(catalog.as_ref().and_then(|p| p.gguf.as_ref())));
        let id = if self.llmfit_model_id.trim().is_empty() {
            catalog
                .filter(|p| p.gguf.as_ref().is_none_or(|d| self.matches_model_digest(d)))
                .map(|p| p.llmfit_model_id)
                .unwrap_or_default()
        } else {
            self.llmfit_model_id.clone()
        };
        (id, quant)
    }

    fn retain_compatible_use_cases(&mut self) {
        self.use_cases.retain(|token| {
            crate::manifests::decision_mode_matches_use_case(&self.runtime_id, token)
        });
    }

    pub(crate) fn gguf_model_hash(&self) -> Option<&ArtifactHash> {
        self.artifact_hashes
            .iter()
            .find(|a| a.role == "model" || (a.role.is_empty() && a.filename.ends_with(".gguf")))
    }

    pub(crate) fn matches_model_digest(&self, download: &crate::manifests::GgufDownload) -> bool {
        self.gguf_model_hash()
            .zip(download.model_sha256.as_ref())
            .is_some_and(|(model, digest)| model.sha256.eq_ignore_ascii_case(digest))
    }
    pub fn gguf_bytes(&self) -> Option<u64> {
        if self.artifact_hashes.is_empty() {
            let model = self.artifact_path.join("model.gguf").metadata().ok()?.len();
            let projector = match self.artifact_path.join("mmproj.gguf").metadata() {
                Ok(file) => file.len(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
                Err(_) => return None,
            };
            return model.checked_add(projector);
        }
        if !self.artifact_hashes.iter().any(|artifact| {
            (artifact.role == "model" || artifact.role.is_empty())
                && artifact.filename.to_ascii_lowercase().ends_with(".gguf")
        }) {
            return None;
        }
        self.artifact_hashes.iter().try_fold(0u64, |sum, artifact| {
            sum.checked_add(
                self.artifact_path
                    .join(&artifact.filename)
                    .metadata()
                    .ok()?
                    .len(),
            )
        })
    }

    pub fn supports_use_case(&self, use_case: &str) -> bool {
        self.use_cases.iter().any(|supported| supported == use_case)
    }

    fn apply_catalog_speech_capability(&mut self, manifest: &crate::manifests::ModelManifest) {
        let matching_runtime = self.runtime_id == manifest.runtime_id
            || (self.runtime_id == crate::manifests::COMBINED_RUNTIME_ID
                && manifest.runtime_id == crate::manifests::WHISPER_RUNTIME_ID);
        if matching_runtime
            && !manifest.artifacts.is_empty()
            && self.artifact_hashes.len() == manifest.artifacts.len()
            && manifest.artifacts.iter().all(|declared| {
                self.artifact_hashes.iter().any(|installed| {
                    installed.filename == declared.filename
                        && installed.sha256.eq_ignore_ascii_case(&declared.sha256)
                })
            })
            && !manifest
                .use_cases
                .iter()
                .any(|case| case == "speech.translate")
        {
            self.use_cases.retain(|case| case != "speech.translate");
        }
    }

    pub fn runtime_image_for(&self, detected: Variant) -> Option<&str> {
        self.runtime_image_candidates(detected).into_iter().next()
    }

    pub fn runtime_image_candidates(&self, detected: Variant) -> Vec<&str> {
        self.runtime_candidates(detected)
            .into_iter()
            .map(|candidate| {
                self.runtime_images
                    .iter()
                    .find(|image| image.image_ref == candidate.image_ref)
                    .map(|image| image.image_ref.as_str())
                    .expect("runtime candidate came from profile image")
            })
            .collect()
    }

    pub fn runtime_candidates(&self, detected: Variant) -> Vec<RuntimeCandidate> {
        runtime_candidates(&self.runtime_images, detected)
    }
}

pub(crate) fn runtime_candidates(
    images: &[RuntimeImage],
    detected: Variant,
) -> Vec<RuntimeCandidate> {
    let mut candidates = Vec::new();
    for variant_tag in detected.fallback_tags() {
        let Some(variant) = Variant::from_tag(variant_tag) else {
            continue;
        };
        if let Some(image_ref) = images
            .iter()
            .find(|img| img.variant == *variant_tag)
            .map(|img| img.image_ref.clone())
            && !candidates.iter().any(|candidate: &RuntimeCandidate| {
                candidate.variant == variant && candidate.image_ref == image_ref
            })
        {
            candidates.push(RuntimeCandidate { variant, image_ref });
        }
    }
    candidates
}

pub fn data_dir() -> PathBuf {
    let data_home = std::env::var("AILERON_DATA_HOME")
        .or_else(|_| std::env::var("XDG_DATA_HOME"))
        .unwrap_or_else(|_| {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/root".to_string());
            format!("{}/.local/share", home)
        });
    PathBuf::from(data_home).join("aileron")
}

pub fn model_dir(model_id: &str) -> PathBuf {
    data_dir().join("models").join(model_id)
}

pub fn system_data_dir() -> PathBuf {
    std::env::var("AILERON_SYSTEM_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/usr/lib/aileron"))
}

fn profiles_dir() -> PathBuf {
    data_dir().join("profiles")
}

fn profile_path(profile_id: &str) -> Result<PathBuf> {
    profile_path_in(&data_dir(), profile_id)
}

pub(crate) fn profile_path_in(dir: &Path, profile_id: &str) -> Result<PathBuf> {
    crate::manifests::validate_profile_id(profile_id)?;
    Ok(dir.join("profiles").join(format!("{profile_id}.json")))
}

fn validate_profile(profile: &Profile) -> Result<()> {
    crate::manifests::validate_model_id(&profile.model_id)?;
    if profile.runtime_id.trim().is_empty() {
        bail!("runtime_id must not be empty");
    }
    if !Path::new(&profile.artifact_path).exists() {
        bail!(
            "artifact path does not exist: {}",
            profile.artifact_path.display()
        );
    }
    Ok(())
}

fn default_source() -> String {
    "user".to_string()
}

fn load_system_profiles(
    pins: &[manifests::ModelManifest],
    model_dir: &Path,
) -> Result<HashMap<String, Profile>> {
    let mut profiles = HashMap::new();
    for manifest in pins {
        let artifact_dir = model_dir.join(&manifest.model_id);
        if !artifact_dir.is_dir() || !system_artifacts_match(&artifact_dir, &manifest.artifacts)? {
            continue;
        }

        let mut profile = manifest.clone().into_profile(artifact_dir);
        profile.retain_compatible_use_cases();
        profile.installed_at = "system".to_string();
        profile.source = "system".to_string();
        profiles
            .entry(profile.profile_id.clone())
            .or_insert(profile);
    }
    Ok(profiles)
}

pub(crate) fn system_artifacts_match(
    target_dir: &Path,
    artifacts: &[crate::manifests::ManifestArtifact],
) -> Result<bool> {
    for artifact in artifacts {
        let path = target_dir.join(&artifact.filename);
        if !path.is_file() {
            return Ok(false);
        }
        let mut file = std::fs::File::open(&path)
            .with_context(|| format!("open model artifact {}", path.display()))?;
        let mut hasher = Sha256::new();
        let mut buffer = [0; 1024 * 1024];
        loop {
            let read = file.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        let actual = hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        if actual != artifact.sha256.to_lowercase() {
            return Ok(false);
        }
        if aileron_runtime::gguf::validate_shard(&path, &artifact.shard_name()).is_err() {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hegel::TestCase;
    use hegel::generators as gs;

    fn profile_with_runtime_images(runtime_images: Vec<RuntimeImage>) -> Profile {
        Profile {
            gguf_quantization: None,
            profile_id: "profile".to_string(),
            model_id: "model".to_string(),
            llmfit_model_id: String::new(),
            runtime_id: "runtime".to_string(),
            runtime_options: HashMap::new(),
            artifact_path: PathBuf::from("/tmp/model"),
            runtime_images,
            runtime_image_source: RuntimeImageSource::LegacyHints,
            discovery_repo: None,
            use_cases: vec!["speech.transcribe".to_string()],
            specializations: Vec::new(),
            artifact_hashes: Vec::new(),
            installed_at: "2026-06-14T00:00:00Z".to_string(),
            source: "user".to_string(),
        }
    }

    #[test]
    fn runtime_image_source_preserves_profile_format() {
        let profile = profile_with_runtime_images(vec![RuntimeImage {
            variant: "cpu".into(),
            image_ref: "local:cpu".into(),
        }]);
        let original = serde_json::to_value(profile).unwrap();
        for (flag, source) in [
            (None, RuntimeImageSource::LegacyHints),
            (Some(false), RuntimeImageSource::LegacyHints),
            (Some(true), RuntimeImageSource::Recorded),
        ] {
            let mut stored = original.clone();
            stored
                .as_object_mut()
                .unwrap()
                .remove("runtime_images_resolved");
            if let Some(flag) = flag {
                stored["runtime_images_resolved"] = flag.into();
            }
            let loaded: Profile = serde_json::from_value(stored.clone()).unwrap();
            assert_eq!(loaded.runtime_image_source, source);
            stored["runtime_images_resolved"] = flag.unwrap_or(false).into();
            assert_eq!(serde_json::to_value(loaded).unwrap(), stored);
        }
    }

    #[test]
    fn catalog_translation_correction_only_applies_to_matching_artifacts() {
        let mut profile = profile_with_runtime_images(Vec::new());
        profile.use_cases.push("speech.translate".to_string());
        profile.artifact_hashes.push(ArtifactHash {
            role: "model".to_string(),
            filename: "model.bin".to_string(),
            sha256: "a".repeat(64),
        });
        let mut manifest = crate::manifests::parse_model_manifest_json(
            &serde_json::json!({
                "profile_id": "profile",
                "model_id": "model",
                "runtime_id": "runtime",
                "tier": "balanced",
                "use_cases": ["speech.transcribe"],
                "artifacts": [{
                    "role": "model",
                    "url": "https://example.org/model.bin",
                    "filename": "model.bin",
                    "sha256": "b".repeat(64),
                }]
            })
            .to_string(),
        )
        .unwrap();

        profile.apply_catalog_speech_capability(&manifest);
        assert!(profile.supports_use_case("speech.translate"));

        manifest.artifacts[0].sha256 = "A".repeat(64);
        profile.apply_catalog_speech_capability(&manifest);
        assert!(profile.supports_use_case("speech.transcribe"));
        assert!(!profile.supports_use_case("speech.translate"));
    }

    #[test]
    fn runtime_image_for_uses_vulkan_fallback_for_accelerators() {
        let profile = profile_with_runtime_images(vec![
            RuntimeImage {
                variant: "cpu".to_string(),
                image_ref: "example/asr:cpu".to_string(),
            },
            RuntimeImage {
                variant: "vulkan".to_string(),
                image_ref: "example/asr:vulkan".to_string(),
            },
        ]);

        assert_eq!(
            profile.runtime_image_for(Variant::Rocm),
            Some("example/asr:vulkan")
        );
        assert_eq!(
            profile.runtime_image_for(Variant::Cuda),
            Some("example/asr:vulkan")
        );
    }

    #[test]
    fn runtime_image_for_uses_cpu_as_final_fallback() {
        let profile = profile_with_runtime_images(vec![RuntimeImage {
            variant: "cpu".to_string(),
            image_ref: "example/asr:cpu".to_string(),
        }]);

        assert_eq!(
            profile.runtime_image_for(Variant::Rocm),
            Some("example/asr:cpu")
        );
        assert_eq!(
            profile.runtime_image_candidates(Variant::Rocm),
            vec!["example/asr:cpu"]
        );
    }

    #[test]
    fn runtime_candidates_keep_same_ref_for_distinct_variants() {
        let shared_ref = "example/runtime@sha256:abcdef";
        let profile = profile_with_runtime_images(vec![
            RuntimeImage {
                variant: "cpu".to_string(),
                image_ref: shared_ref.to_string(),
            },
            RuntimeImage {
                variant: "vulkan".to_string(),
                image_ref: shared_ref.to_string(),
            },
        ]);

        let candidates = profile.runtime_candidates(Variant::Vulkan);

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

    #[hegel::test]
    fn runtime_image_for_uses_first_available_fallback_tag(tc: TestCase) {
        let variant = tc.draw(gs::sampled_from(vec![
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
        let profile = profile_with_runtime_images(
            available
                .iter()
                .map(|tag| RuntimeImage {
                    variant: tag.clone(),
                    image_ref: format!("example/runtime:{tag}"),
                })
                .collect(),
        );

        let expected = variant
            .fallback_tags()
            .iter()
            .find(|tag| available.iter().any(|available| available == *tag))
            .map(|tag| format!("example/runtime:{tag}"));

        assert_eq!(profile.runtime_image_for(variant), expected.as_deref());
    }

    #[test]
    fn validate_profile_requires_existing_artifact_path() {
        let mut profile = profile_with_runtime_images(Vec::new());
        profile.artifact_path = test_dir("missing-artifact-path");

        let err = validate_profile(&profile).expect_err("missing artifact path should fail");

        assert!(err.to_string().contains("artifact path does not exist"));
    }

    #[test]
    fn validate_profile_accepts_existing_artifact_path() {
        let dir = test_dir("existing-artifact-path");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create artifact path");
        let mut profile = profile_with_runtime_images(Vec::new());
        profile.artifact_path = dir.clone();

        validate_profile(&profile).expect("existing artifact path should be valid");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn system_artifacts_match_hashes_declared_artifacts() {
        let dir = test_dir("system-artifacts-match");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create artifact dir");
        std::fs::write(dir.join("model.gguf"), b"model").expect("write artifact");
        let sha256 = Sha256::digest(b"model")
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let artifacts = vec![crate::manifests::ManifestArtifact {
            role: "model".to_string(),
            url: "https://example.invalid/model.gguf".to_string(),
            filename: "model.gguf".to_string(),
            sha256,
            size_bytes: 5,
        }];

        assert!(system_artifacts_match(&dir, &artifacts).expect("hash artifacts"));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn legacy_fit_uses_catalog_quant_only_for_matching_weights() {
        let manifest = crate::manifests::test_gguf_manifest();
        let download = crate::manifests::GgufDownload::from_artifacts(&manifest.artifacts).unwrap();
        let mut profile = manifest.into_profile("/model".into());
        profile.gguf_quantization = None;
        assert_eq!(
            profile.installed_quant(Some(&download)).as_deref(),
            Some("Q4_K_M")
        );
        profile.artifact_hashes[0].sha256 = "f".repeat(64);
        assert_eq!(profile.installed_quant(Some(&download)), None);
        profile.artifact_hashes[0].filename = "llama-Q8_0.gguf".into();
        assert_eq!(profile.fit_metadata().1.as_deref(), Some("Q8_0"));
    }

    #[test]
    fn system_profiles_only_advertise_tasks_the_runtime_can_serve() {
        let root = tempfile::tempdir().unwrap();
        let catalog = root.path().join("catalog");
        let models = root.path().join("models");
        std::fs::create_dir_all(catalog.join("models")).unwrap();
        for runtime in ["llama-cpp", "systemone"] {
            let artifact = models.join(runtime);
            std::fs::create_dir_all(&artifact).unwrap();
            std::fs::write(artifact.join("model.gguf"), b"model").unwrap();
            let manifest = serde_json::json!({
                "runtime_id": runtime,
                "use_cases": ["language.summarize", "language.classify"],
                "artifact": {"url":"https://example.invalid/model.gguf", "sha256":"9372c470eeadd5ecd9c3c74c2b3cb633f8e2f2fad799250a0f70d652b6b825e4"}
            });
            std::fs::write(
                catalog.join("models").join(format!("{runtime}.json")),
                manifest.to_string(),
            )
            .unwrap();
        }
        let pins = manifests::load_pinned_manifests(&[catalog]).unwrap();
        let profiles = load_system_profiles(&pins, &models).unwrap();
        assert_eq!(profiles["llama-cpp"].use_cases, ["language.summarize"]);
        assert_eq!(profiles["systemone"].use_cases, ["language.classify"]);
    }

    #[test]
    fn packaged_shards_require_both_files_and_open_the_first() {
        let root = tempfile::tempdir().unwrap();
        let catalog = root.path().join("catalog");
        let store = root.path().join("weights");
        let model = store.join("split");
        std::fs::create_dir_all(catalog.join("models")).unwrap();
        std::fs::create_dir_all(&model).unwrap();
        let mut artifacts = Vec::new();
        for (part, role) in [(1, "model"), (2, "model_shard_00002")] {
            let filename = format!("M-{part:05}-of-00002.gguf");
            let mut bytes = b"GGUF".to_vec();
            bytes.extend(3u32.to_le_bytes());
            bytes.extend(0u64.to_le_bytes());
            bytes.extend(2u64.to_le_bytes());
            for (key, value) in [("split.no", part as u16 - 1), ("split.count", 2)] {
                bytes.extend((key.len() as u64).to_le_bytes());
                bytes.extend(key.as_bytes());
                bytes.extend(2u32.to_le_bytes());
                bytes.extend(value.to_le_bytes());
            }
            std::fs::write(model.join(&filename), &bytes).unwrap();
            artifacts.push(serde_json::json!({
                "role": role,
                "url": format!("https://example.org/{filename}"),
                "sha256": Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect::<String>(),
            }));
        }
        std::fs::write(
            catalog.join("models/split.json"),
            serde_json::json!({
                "runtime_id":"llama-cpp", "artifacts": artifacts
            })
            .to_string(),
        )
        .unwrap();
        let load = || {
            let pins = manifests::load_pinned_manifests(std::slice::from_ref(&catalog)).unwrap();
            load_system_profiles(&pins, &store).unwrap()
        };
        let profiles = load();
        assert_eq!(
            profiles["split"].runtime_options["MODEL_PATH"],
            "/model/M-00001-of-00002.gguf"
        );
        assert_eq!(profiles["split"].gguf_bytes(), Some(142));
        std::fs::remove_file(model.join("M-00002-of-00002.gguf")).unwrap();
        assert!(!load().contains_key("split"));
        let path = catalog.join("models/split.json");
        let mut manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        std::fs::write(model.join("M-00002-of-00002.gguf"), b"bad").unwrap();
        manifest["artifacts"][1]["sha256"] = Sha256::digest(b"bad")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
            .into();
        std::fs::write(path, manifest.to_string()).unwrap();
        assert!(!load().contains_key("split"));
    }

    #[test]
    fn system_artifacts_reject_hash_mismatch() {
        let dir = test_dir("system-artifacts-mismatch");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create artifact dir");
        std::fs::write(dir.join("model.gguf"), b"model").expect("write artifact");
        let artifacts = vec![crate::manifests::ManifestArtifact {
            role: "model".to_string(),
            url: "https://example.invalid/model.gguf".to_string(),
            filename: "model.gguf".to_string(),
            sha256: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            size_bytes: 5,
        }];

        assert!(!system_artifacts_match(&dir, &artifacts).expect("hash artifacts"));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn remove_rejects_system_backed_profile_without_user_shadow() {
        let mut store = ProfileStore {
            profiles: HashMap::new(),
            system_profiles: HashMap::from([(
                "profile".to_string(),
                Profile {
                    source: "system".to_string(),
                    ..profile_with_runtime_images(Vec::new())
                },
            )]),
        };

        let err = store
            .remove("profile", &mut Default::default())
            .expect_err("system profile deletion should fail");

        assert!(err.to_string().contains("system-backed profile"));
    }

    #[test]
    fn profile_ids_are_single_filename_components() {
        for id in [
            "",
            ".",
            "..",
            "publisher/model",
            "model/",
            "line\nbreak",
            "\\",
        ] {
            assert!(profile_path(id).is_err());
        }
        let id = "Legacy MODEL_v1.2+Q4-K";
        assert_eq!(
            profile_path(id).unwrap(),
            profiles_dir().join(format!("{id}.json"))
        );
    }

    fn test_dir(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "aileron-{name}-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ))
    }
}
