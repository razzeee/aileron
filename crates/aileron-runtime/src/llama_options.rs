use std::collections::HashMap;

pub const CONTEXT: &str = "N_CTX";
pub const GPU_LAYERS: &str = "N_GPU_LAYERS";

pub fn apply_fit_defaults(options: &mut HashMap<String, String>, context: u32, cpu_only: bool) {
    if context > 0 {
        options
            .entry(CONTEXT.into())
            .or_insert_with(|| context.to_string());
    }
    if cpu_only {
        options
            .entry(GPU_LAYERS.into())
            .or_insert_with(|| "0".into());
    }
}
