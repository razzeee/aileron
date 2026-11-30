/// Hardware accelerator detection.
///
/// Probes the host once at daemon startup and returns the best available
/// image variant suffix to append to a base image ref:
///
///   `aileron/llama3.2-3b` → `aileron/llama3.2-3b:cuda`
///
/// Detection order (highest priority first):
///   1. `AILERON_VARIANT` env var — explicit override
///   2. CUDA  — `nvidia-smi` reports a GPU
///   3. ROCm  — ROCm userspace reports a GPU
///   4. Vulkan — `/dev/dri/renderD*` or `vulkaninfo` reports a hardware device
///   5. CPU   — no accelerator detected
use tracing::info;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Variant {
    Cpu,
    Cuda,
    Rocm,
    Vulkan,
}

impl Variant {
    pub fn from_tag(tag: &str) -> Option<Self> {
        match tag {
            "cpu" => Some(Variant::Cpu),
            "cuda" => Some(Variant::Cuda),
            "rocm" => Some(Variant::Rocm),
            "vulkan" => Some(Variant::Vulkan),
            _ => None,
        }
    }

    pub fn as_tag(&self) -> &'static str {
        match self {
            Variant::Cpu => "cpu",
            Variant::Cuda => "cuda",
            Variant::Rocm => "rocm",
            Variant::Vulkan => "vulkan",
        }
    }

    pub fn fallback_tags(&self) -> &'static [&'static str] {
        match self {
            Variant::Cpu => &["cpu"],
            Variant::Cuda => &["cuda", "vulkan", "cpu"],
            Variant::Rocm => &["rocm", "vulkan", "cpu"],
            Variant::Vulkan => &["vulkan", "cpu"],
        }
    }
}

/// Run the hardware probe and return the best variant.
/// This is cheap to call but involves subprocess spawns — call it once and
/// store the result in [`crate::state::Inner`].
pub fn detect() -> Variant {
    // Explicit override.
    if let Ok(v) = std::env::var("AILERON_VARIANT") {
        let variant = match v.to_lowercase().as_str() {
            "cuda" => Variant::Cuda,
            "rocm" => Variant::Rocm,
            "vulkan" => Variant::Vulkan,
            _ => Variant::Cpu,
        };
        info!(
            "hardware variant: {} (AILERON_VARIANT override)",
            variant.as_tag()
        );
        return variant;
    }

    if has_cuda() {
        info!("hardware variant: cuda (nvidia-smi detected GPU)");
        return Variant::Cuda;
    }
    if has_rocm() {
        info!("hardware variant: rocm (ROCm detected)");
        return Variant::Rocm;
    }
    if has_vulkan() {
        info!("hardware variant: vulkan (/dev/dri or vulkaninfo detected device)");
        return Variant::Vulkan;
    }

    info!("hardware variant: cpu (no GPU detected)");
    Variant::Cpu
}

pub fn total_memory_gb() -> Option<f64> {
    #[cfg(target_os = "linux")]
    {
        let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
        for line in meminfo.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                let kb = rest.split_whitespace().next()?.parse::<f64>().ok()?;
                return Some(kb / 1024.0 / 1024.0);
            }
        }
        None
    }

    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

fn run(cmd: &str, args: &[&str]) -> Option<String> {
    which(cmd)?;
    std::process::Command::new(cmd)
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
}

fn which(cmd: &str) -> Option<()> {
    std::process::Command::new("which")
        .arg(cmd)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .ok()
        .filter(|s| s.success())
        .map(|_| ())
}

fn has_cuda() -> bool {
    run("nvidia-smi", &["--query-gpu=name", "--format=csv,noheader"])
        .map(|out| !out.trim().is_empty())
        .unwrap_or(false)
}

fn has_rocm() -> bool {
    run("rocm-smi", &["--showproductname"])
        .or_else(|| run("rocminfo", &[]))
        .map(|out| {
            let lower = out.to_lowercase();
            lower.contains("gpu") || lower.contains("radeon") || lower.contains("gfx")
        })
        .unwrap_or(false)
}

fn has_vulkan() -> bool {
    has_dri_render_node()
        || run("vulkaninfo", &["--summary"])
            .map(|out| vulkaninfo_reports_hardware_device(&out))
            .unwrap_or(false)
}

fn vulkaninfo_reports_hardware_device(output: &str) -> bool {
    let lines: Vec<_> = output.lines().map(str::trim).collect();
    lines
        .split(|line| line.starts_with("GPU") && line.ends_with(':'))
        .any(|device| {
            let mut has_hardware_name = false;
            let mut has_gpu_type = false;
            for line in device {
                let Some((key, value)) = line.split_once('=') else {
                    continue;
                };
                let value = value.trim();
                match key.trim() {
                    "deviceName" if !value.is_empty() => {
                        let name = value.to_ascii_lowercase();
                        if [
                            "llvmpipe",
                            "lavapipe",
                            "swiftshader",
                            "software rasterizer",
                            "microsoft basic render driver",
                        ]
                        .iter()
                        .any(|marker| name.contains(marker))
                        {
                            return false;
                        }
                        // RADV can include the CPU model in an integrated GPU's name.
                        has_hardware_name = !name.contains("core processor");
                    }
                    "deviceType" => {
                        let kind = value
                            .trim_start_matches("VK_PHYSICAL_DEVICE_TYPE_")
                            .trim_start_matches("PHYSICAL_DEVICE_TYPE_");
                        if kind == "CPU" {
                            return false;
                        }
                        has_gpu_type =
                            matches!(kind, "DISCRETE_GPU" | "INTEGRATED_GPU" | "VIRTUAL_GPU");
                    }
                    _ => {}
                }
            }
            has_gpu_type || has_hardware_name
        })
}

#[cfg(target_os = "linux")]
fn has_dri_render_node() -> bool {
    has_dri_render_node_in(std::path::Path::new("/dev/dri"))
}

#[cfg(not(target_os = "linux"))]
fn has_dri_render_node() -> bool {
    false
}

#[cfg(target_os = "linux")]
fn has_dri_render_node_in(dir: &std::path::Path) -> bool {
    std::fs::read_dir(dir)
        .ok()
        .into_iter()
        .flat_map(|entries| entries.filter_map(Result::ok))
        .any(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("renderD"))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use hegel::TestCase;
    use hegel::generators as gs;

    #[hegel::test]
    fn fallback_tags_always_include_detected_variant(tc: TestCase) {
        let variant = tc.draw(gs::sampled_from(vec![
            Variant::Cpu,
            Variant::Cuda,
            Variant::Rocm,
            Variant::Vulkan,
        ]));

        assert!(variant.fallback_tags().contains(&variant.as_tag()));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn detects_dri_render_node_for_vulkan() {
        let temp = test_dir("detects_dri_render_node_for_vulkan");
        std::fs::create_dir_all(&temp).expect("tempdir");
        std::fs::File::create(temp.join("renderD128")).expect("render node fixture");

        assert!(has_dri_render_node_in(&temp));

        std::fs::remove_dir_all(temp).expect("cleanup");
    }

    #[test]
    fn detects_intel_vulkaninfo_device_summary() {
        let output = r#"
Devices:
========
GPU0:
    deviceName        = Intel(R) Arc(tm) Graphics
    deviceType        = PHYSICAL_DEVICE_TYPE_DISCRETE_GPU
"#;

        assert!(vulkaninfo_reports_hardware_device(output));
    }

    #[test]
    fn ignores_empty_vulkaninfo_summary() {
        assert!(!vulkaninfo_reports_hardware_device(
            "========\nVULKANINFO\n========"
        ));
    }

    #[test]
    fn ignores_vulkan_cpu_type_and_software_names() {
        assert!(!vulkaninfo_reports_hardware_device(
            "GPU0:\n deviceName = Generic device\n deviceType = PHYSICAL_DEVICE_TYPE_CPU"
        ));
        for name in [
            "llvmpipe (LLVM 17.0.0, 256 bits)",
            "Lavapipe",
            "SwiftShader Device",
            "Software Rasterizer",
            "Microsoft Basic Render Driver",
        ] {
            let output = format!(
                "GPU0:\n deviceType = PHYSICAL_DEVICE_TYPE_INTEGRATED_GPU\n deviceName = {name}"
            );
            assert!(!vulkaninfo_reports_hardware_device(&output), "{name}");
        }
        assert!(!vulkaninfo_reports_hardware_device(
            "GPU0:\n deviceName = AMD Ryzen 7 9800X3D 8-Core Processor"
        ));
    }

    #[test]
    fn detects_hardware_alongside_software_in_either_order() {
        let software = "deviceType = PHYSICAL_DEVICE_TYPE_CPU\n deviceName = llvmpipe";
        let hardware = "deviceType = PHYSICAL_DEVICE_TYPE_INTEGRATED_GPU\n deviceName = AMD Ryzen 7 9800X3D 8-Core Processor (RADV RAPHAEL_MENDOCINO)";
        for (first, second) in [(software, hardware), (hardware, software)] {
            let output = format!("GPU0:\n {first}\nGPU1:\n {second}");
            assert!(vulkaninfo_reports_hardware_device(&output));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ignores_non_render_dri_entries() {
        let temp = test_dir("ignores_non_render_dri_entries");
        std::fs::create_dir_all(&temp).expect("tempdir");
        std::fs::File::create(temp.join("card0")).expect("card fixture");

        assert!(!has_dri_render_node_in(&temp));

        std::fs::remove_dir_all(temp).expect("cleanup");
    }

    #[cfg(target_os = "linux")]
    fn test_dir(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "aileron-{name}-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ))
    }
}
