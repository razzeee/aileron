use std::collections::HashMap;
use std::sync::OnceLock;

use crate::hardware::Variant;
use crate::manifests::GgufDownload;
use llmfit_core::{LlmModel, ModelDatabase, ModelFit, ModelFormat, RunMode, SystemSpecs};

mod artifact_fit;
pub(crate) use artifact_fit::{ArtifactFit, task_score};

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
    detect_amd_apu(&mut system, std::path::Path::new("/sys"));
    system
}

fn detect_amd_apu(system: &mut SystemSpecs, sys: &std::path::Path) {
    use llmfit_core::GpuBackend;
    let [gpu] = system.gpus.as_mut_slice() else {
        return;
    };
    if gpu.count != 1
        || !matches!(gpu.backend, GpuBackend::Vulkan | GpuBackend::Rocm)
        || !gpu.name.to_ascii_lowercase().contains("radeon")
    {
        return;
    }
    let Some(free) = amd_shared_memory(sys) else {
        return;
    };
    let budget = free.min(system.available_ram_gb);
    gpu.backend = GpuBackend::Rocm;
    gpu.unified_memory = true;
    gpu.vram_gb = Some(budget);
    gpu.free_vram_gb = Some(budget);
    gpu.free_vram_per_card_gb = vec![budget];
    system.backend = gpu.backend;
    system.unified_memory = true;
    system.gpu_vram_gb = gpu.vram_gb;
    system.total_gpu_vram_gb = gpu.vram_gb;
    system.gpu_available_gb = gpu.free_vram_gb;
}

fn amd_shared_memory(sys: &std::path::Path) -> Option<f64> {
    use std::fs;
    let mut devices = fs::read_dir(sys.join("class/drm"))
        .ok()?
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("renderD"));
    let device = devices.next()?.path();
    if devices.next().is_some() {
        return None;
    }
    let minor = device.file_name()?.to_str()?.strip_prefix("renderD")?;
    let read = |name: &str| {
        fs::read_to_string(device.join("device").join(name))
            .ok()?
            .trim()
            .parse::<u64>()
            .ok()
    };
    let total = read("mem_info_gtt_total")?;
    if total <= read("mem_info_vram_total")? {
        return None;
    }
    let nodes = fs::read_dir(sys.join("class/kfd/kfd/topology/nodes")).ok()?;
    let integrated = nodes.flatten().any(|node| {
        let Ok(props) = fs::read_to_string(node.path().join("properties")) else {
            return false;
        };
        let has = |line: &str| props.lines().any(|prop| prop == line);
        has("vendor_id 4098")
            && has(&format!("drm_render_minor {minor}"))
            && fs::read_to_string(node.path().join("mem_banks/0/properties")).is_ok_and(|bank| {
                bank.lines()
                    .any(|line| line == format!("size_in_bytes {total}"))
            })
    });
    if !integrated {
        return None;
    }
    let free = total.checked_sub(read("mem_info_gtt_used")?)?;
    Some(free as f64 / 1_073_741_824.0)
}

pub fn fit_score(model: &LlmModel, system: &SystemSpecs) -> f64 {
    ModelFit::analyze(model, system).score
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
    fn shared_memory_requires_a_matching_integrated_amd_node() {
        let sys = tempfile::tempdir().unwrap();
        let device = sys.path().join("class/drm/renderD128/device");
        let node = sys.path().join("class/kfd/kfd/topology/nodes/1");
        std::fs::create_dir_all(&device).unwrap();
        std::fs::create_dir_all(node.join("mem_banks/0")).unwrap();
        std::fs::write(device.join("mem_info_vram_total"), "536870912\n").unwrap();
        std::fs::write(device.join("mem_info_gtt_total"), "16106127360\n").unwrap();
        std::fs::write(device.join("mem_info_gtt_used"), "2147483648\n").unwrap();
        for (minor, bank, expected) in [
            (128, 16106127360, Some(13.0)),
            (129, 16106127360, None),
            (128, 4294967296u64, None),
        ] {
            std::fs::write(
                node.join("properties"),
                format!("vendor_id 4098\ndrm_render_minor {minor}\n"),
            )
            .unwrap();
            std::fs::write(
                node.join("mem_banks/0/properties"),
                format!("size_in_bytes {bank}\n"),
            )
            .unwrap();
            assert_eq!(amd_shared_memory(sys.path()), expected);
        }
    }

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
}
