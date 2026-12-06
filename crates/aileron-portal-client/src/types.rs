use serde::{Deserialize, Serialize};
use zbus::Type;

#[derive(Debug, Deserialize, Type)]
pub struct Availability {
    pub is_available: bool,
    pub status: String,
    pub reason: String,
}

#[derive(Debug)]
pub struct Embedding {
    pub vector: Vec<f64>,
    pub embedding_pipeline_id: String,
}

#[derive(Debug)]
pub struct PortalError {
    pub code: u32,
    pub error_name: Option<String>,
    pub message: Option<String>,
}

impl std::fmt::Display for PortalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.message {
            Some(message) => f.write_str(message),
            None => write!(f, "portal request failed with response {}", self.code),
        }
    }
}

impl std::error::Error for PortalError {}

impl PortalError {
    pub fn context_window_exceeded(&self) -> bool {
        matches!(
            self.error_name.as_deref(),
            Some("org.freedesktop.portal.Error.ContextWindowExceeded" | "ContextWindowExceeded")
        ) || self
            .message
            .as_deref()
            .is_some_and(|message| message.starts_with("aileron.Inference.ContextWindowExceeded:"))
    }
}

#[derive(Debug, Clone, Serialize, Type)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub schema_json: String,
}

#[derive(Debug, Clone, Deserialize, Type)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments_json: String,
}

#[derive(Debug, Clone, Serialize, Type)]
pub struct ToolResult {
    pub id: String,
    pub content: String,
    pub content_json: String,
}

#[derive(Debug, Clone, Deserialize, Type)]
pub struct VisionDetection {
    pub label: String,
    pub confidence: f64,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, Deserialize, Type)]
pub struct VisionMask {
    pub label: String,
    pub confidence: f64,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub mask_base64: String,
    pub mask_width: i32,
    pub mask_height: i32,
}

#[derive(Debug, Clone, Deserialize, Type)]
pub struct VisionDepthMap {
    pub width: i32,
    pub height: i32,
    pub values: Vec<f64>,
    pub unit: String,
    pub minimum: f64,
    pub maximum: f64,
}
