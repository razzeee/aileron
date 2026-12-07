use std::collections::HashMap;

use crate::hardware::Variant;
use crate::manifests::GgufDownload;
use llmfit_core::{LlmModel, ModelFit, RunMode, SystemSpecs};

fn speed_and_context_scores(task: llmfit_core::UseCase, tps: f64, context: u32) -> (f64, f64) {
    use llmfit_core::UseCase;
    let target_speed = match task {
        UseCase::Embedding => 200.0,
        UseCase::Reasoning => 25.0,
        _ => 40.0,
    };
    let target_context = match task {
        UseCase::Coding | UseCase::Reasoning => 8192,
        UseCase::Embedding => 512,
        _ => 4096,
    };
    (
        (100.0 * tps / target_speed).min(100.0),
        100.0 * f64::from(context.min(target_context)) / f64::from(target_context),
    )
}

pub(crate) fn task_score(fit: &ModelFit, task: llmfit_core::UseCase, unknown_speed: bool) -> f64 {
    if fit.fit_level == llmfit_core::FitLevel::TooTight {
        return 0.0;
    }
    let (speed, context) = speed_and_context_scores(task, fit.estimated_tps, fit.usable_context);
    let (q, s, f, c) = llmfit_core::fit::ScoringWeights::default().get(task);
    let quality = if task == fit.use_case {
        fit.score_components.quality
    } else {
        task_quality(&fit.model, &fit.best_quant, task)
    };
    (q * quality + s * speed + f * fit.score_components.fit + c * context)
        / if unknown_speed { 1.0 - s } else { 1.0 }
}

fn task_quality(model: &LlmModel, quant: &str, task: llmfit_core::UseCase) -> f64 {
    use chrono::Datelike;
    let active_billions = model
        .active_parameters
        .map(|p| p as f64 / 1e9)
        .unwrap_or_else(|| model.params_b());
    let base = [
        (1.0, 30.0),
        (3.0, 45.0),
        (7.0, 60.0),
        (10.0, 75.0),
        (20.0, 82.0),
        (40.0, 89.0),
    ]
    .into_iter()
    .find(|(limit, _)| active_billions < *limit)
    .map_or(95.0, |(_, quality)| quality);
    let name = model.name.to_ascii_lowercase();
    let family = [
        ("qwen", 2.0),
        ("deepseek", 3.0),
        ("llama", 2.0),
        ("mistral", 1.0),
        ("mixtral", 1.0),
        ("gemma", 1.0),
        ("phi", 0.0),
        ("starcoder", 1.0),
    ]
    .into_iter()
    .find(|(family, _)| name.contains(family))
    .map_or(0.0, |(_, bonus)| bonus);
    let recency = model
        .release_date
        .as_deref()
        .and_then(|date| {
            let mut parts = date.split('-');
            let year = parts.next()?.trim().parse::<i64>().ok()?;
            let month = parts.next()?.trim().parse::<u32>().ok()?;
            let now = chrono::Utc::now();
            let months =
                (i64::from(now.year()) - year) * 12 + i64::from(now.month()) - i64::from(month);
            Some(if months < 3 {
                3.0
            } else if months < 9 {
                1.5
            } else {
                0.0
            })
        })
        .unwrap_or(0.0);
    let generation =
        llmfit_core::models::generation_quality_bonus(model.architecture.as_deref(), &model.name);
    (base
        + family
        + generation
        + recency
        + llmfit_core::models::quant_quality_penalty(quant)
        + task_quality_bonus(model, &name, task))
    .clamp(0.0, 100.0)
}

fn task_quality_bonus(model: &LlmModel, name: &str, task: llmfit_core::UseCase) -> f64 {
    use llmfit_core::UseCase;
    let benchmark = match task {
        UseCase::Coding => Some("coding"),
        UseCase::Reasoning => Some("reasoning"),
        UseCase::Chat => Some("chat"),
        _ => None,
    };
    if let Some(score) = benchmark.and_then(|key| llmfit_core::task_bench::score(name, key)) {
        return ((score - 72.0) * 0.4).clamp(-8.0, 9.0);
    }
    match task {
        UseCase::Coding
            if name.contains("code") || name.contains("starcoder") || name.contains("wizard") =>
        {
            6.0
        }
        UseCase::Reasoning if model.params_b() >= 13.0 => 5.0,
        UseCase::Multimodal
            if name.contains("vision")
                || model.use_case.to_ascii_lowercase().contains("vision") =>
        {
            6.0
        }
        _ => 0.0,
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ArtifactFit {
    pub estimated_tps: Option<f64>,
    pub usable_context: u32,
    pub memory_required_gb: f64,
    pub memory_available_gb: f64,
    pub run_mode: RunMode,
    pub level: llmfit_core::FitLevel,
}

impl ArtifactFit {
    fn free_on_one_card(gpu: &llmfit_core::hardware::GpuInfo) -> Option<f64> {
        let per_card = gpu.free_vram_per_card_gb.first().copied();
        if gpu.count == 1 {
            per_card.or(gpu.free_vram_gb)
        } else {
            per_card
        }
    }

    fn gpu(system: &SystemSpecs, variant: Variant) -> Option<&llmfit_core::hardware::GpuInfo> {
        system.gpus.iter().find(|gpu| match variant {
            Variant::Cuda => gpu.backend == llmfit_core::GpuBackend::Cuda,
            Variant::Rocm => gpu.backend == llmfit_core::GpuBackend::Rocm,
            Variant::Vulkan => matches!(
                gpu.backend,
                llmfit_core::GpuBackend::Cuda
                    | llmfit_core::GpuBackend::Rocm
                    | llmfit_core::GpuBackend::Vulkan
                    | llmfit_core::GpuBackend::Sycl
            ),
            Variant::Cpu => false,
        })
    }

    fn speed(
        &self,
        model: &LlmModel,
        download: &GgufDownload,
        system: &SystemSpecs,
        variant: Variant,
    ) -> Option<f64> {
        let quant = download.quant.as_ref()?;
        if self.level == llmfit_core::FitLevel::TooTight
            || !llmfit_core::models::quant_is_recognized(quant)
        {
            return None;
        }
        let mut system = system.clone();
        let variant = if self.run_mode == RunMode::CpuOnly {
            Variant::Cpu
        } else {
            variant
        };
        let gpu = Self::gpu(&system, variant).cloned();
        system.gpu_name = gpu.as_ref().map(|g| g.name.clone());
        system.unified_memory = gpu.as_ref().is_some_and(|g| g.unified_memory);
        system.has_gpu = gpu.is_some();
        system.gpu_vram_gb = gpu.as_ref().and_then(|g| g.vram_gb);
        system.total_gpu_vram_gb = system.gpu_vram_gb;
        system.gpu_available_gb = gpu.as_ref().and_then(Self::free_on_one_card);
        system.gpu_count = u32::from(system.has_gpu);
        system.gpus = gpu.into_iter().collect();
        system.backend = match variant {
            Variant::Cuda => llmfit_core::GpuBackend::Cuda,
            Variant::Rocm => llmfit_core::GpuBackend::Rocm,
            Variant::Vulkan => llmfit_core::GpuBackend::Vulkan,
            Variant::Cpu if cfg!(target_arch = "aarch64") => llmfit_core::GpuBackend::CpuArm,
            Variant::Cpu => llmfit_core::GpuBackend::CpuX86,
        };
        let mut model = model.clone();
        model.quantization.clone_from(quant);
        let request = llmfit_core::PlanRequest {
            quant: None,
            context: self.usable_context,
            kv_quant: None,
            target_tps: None,
        };
        let plan = llmfit_core::estimate_model_plan(&model, &request, &system).ok()?;
        (plan.current.run_mode == self.run_mode && plan.quantization == *quant)
            .then_some(plan.current.estimated_tps)
    }

    pub fn apply(&self, fit: &mut ModelFit, download: &GgufDownload) {
        let speed = self.estimated_tps;
        let quant = download.quant.as_deref().unwrap_or("");
        let scores = &mut fit.score_components;
        scores.quality = task_quality(&fit.model, quant, fit.use_case);
        (scores.speed, scores.context) =
            speed_and_context_scores(fit.use_case, speed.unwrap_or_default(), self.usable_context);
        scores.fit = match self.level {
            llmfit_core::FitLevel::Perfect | llmfit_core::FitLevel::Good => 100.0,
            llmfit_core::FitLevel::Marginal => 50.0,
            llmfit_core::FitLevel::TooTight => 0.0,
        };
        fit.best_quant = quant.to_string();
        fit.fit_level = self.level;
        fit.runtime = llmfit_core::InferenceRuntime::LlamaCpp;
        fit.run_mode = self.run_mode;
        fit.usable_context = self.usable_context;
        fit.memory_required_gb = self.memory_required_gb;
        fit.memory_available_gb = self.memory_available_gb;
        fit.utilization_pct = if self.memory_available_gb > 0.0 {
            100.0 * self.memory_required_gb / self.memory_available_gb
        } else {
            0.0
        };
        fit.estimated_tps = speed.unwrap_or_default();
        fit.score = task_score(fit, fit.use_case, speed.is_none());
        fit.notes = vec![
            if download.bytes.is_some() {
                "Based on the selected model and companion file sizes."
            } else {
                "Weight size is estimated until the download files are resolved."
            }
            .into(),
        ];
    }

    pub fn has_device_filter(variant: Variant, options: &HashMap<String, String>) -> bool {
        let keys: &[&str] = match variant {
            Variant::Cuda => &["CUDA_VISIBLE_DEVICES"],
            Variant::Rocm => &[
                "CUDA_VISIBLE_DEVICES",
                "HIP_VISIBLE_DEVICES",
                "ROCR_VISIBLE_DEVICES",
            ],
            Variant::Vulkan => &["VK_DRIVER_FILES", "VK_ICD_FILENAMES"],
            Variant::Cpu => &[],
        };
        keys.iter().any(|key| options.contains_key(*key))
            && options
                .get(aileron_runtime::llama_options::GPU_LAYERS)
                .and_then(|s| s.parse::<i32>().ok())
                != Some(0)
    }

    pub fn estimate(
        model: &LlmModel,
        download: &GgufDownload,
        system: &SystemSpecs,
        variant: Variant,
        options: &HashMap<String, String>,
    ) -> Option<Self> {
        if Self::has_device_filter(variant, options) {
            return None;
        }
        let quant = download.quant.as_deref().unwrap_or(&model.quantization);
        let weight_gib = download.bytes.map_or_else(
            || {
                let model_bytes = if download.model_bytes > 0 && !download.missing_model_bytes {
                    download.model_bytes as f64
                } else {
                    (model.estimate_disk_gb(quant) * 1_000_000_000.0)
                        .max(download.model_bytes as f64)
                };
                (model_bytes + download.known_companion_bytes as f64) / 1_073_741_824.0
            },
            |bytes| bytes as f64 / 1_073_741_824.0,
        );
        let fixed = weight_gib + model.estimate_memory_gb(quant, 0) - model.estimate_disk_gb(quant);
        let kv_per_token = model.kv_cache_gb(4096, llmfit_core::models::KvQuant::Fp16) / 4096.0;
        let configured = options
            .get(aileron_runtime::llama_options::CONTEXT)
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|n| *n > 0);
        let cap = configured
            .unwrap_or(model.context_length)
            .min(model.context_length);
        let layers = options
            .get(aileron_runtime::llama_options::GPU_LAYERS)
            .and_then(|s| s.parse::<i32>().ok());
        let gpu = Self::gpu(system, variant);
        let gpu_pool = gpu.and_then(|g| {
            let total = g.vram_gb?;
            Some(if g.unified_memory {
                total.min(system.available_ram_gb)
            } else {
                Self::free_on_one_card(g)?.min(total)
            })
        });
        let layers = layers.unwrap_or(-1);
        if variant != Variant::Cpu && layers != 0 && gpu_pool.is_none() {
            return None;
        }
        let full_gpu = layers < 0
            || model
                .num_hidden_layers
                .is_some_and(|total| layers > 0 && layers as u32 >= total);
        let (run_mode, available) = if layers == 0 || variant == Variant::Cpu {
            (RunMode::CpuOnly, system.available_ram_gb)
        } else if full_gpu && let Some(pool) = gpu_pool {
            (RunMode::Gpu, pool)
        } else {
            // Offload estimates conservatively require the model to fit in host
            // memory; adding VRAM would double-count shared-memory devices.
            let mut available = system.available_ram_gb;
            if let (Some(total), Some(pool)) = (model.num_hidden_layers, gpu_pool)
                && layers > 0
                && total > 0
            {
                available = available.min(pool * f64::from(total) / f64::from(layers));
            }
            (RunMode::CpuOffload, available)
        };
        let budget = available * 0.98 - fixed;
        let usable_context = if budget <= 0.0 {
            0
        } else if kv_per_token > 0.0 {
            cap.min((budget / kv_per_token) as u32)
        } else {
            cap
        };
        let required = fixed + kv_per_token * f64::from(configured.unwrap_or(usable_context));
        let level = if usable_context == 0 || required > available * 0.98 {
            llmfit_core::FitLevel::TooTight
        } else if required > available * 0.85 {
            llmfit_core::FitLevel::Marginal
        } else {
            llmfit_core::FitLevel::Good
        };
        let mut fit = Self {
            estimated_tps: None,
            usable_context,
            memory_required_gb: required,
            memory_available_gb: available,
            run_mode,
            level,
        };
        fit.estimated_tps = fit.speed(model, download, system, variant);
        Some(fit)
    }
}
