use serde::{Deserialize, Serialize};
use zbus::Type;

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
