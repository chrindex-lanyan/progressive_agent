use serde_json::Value;

/// Serialize arguments for a live fake provider tool call. Keep explicit
/// descriptions and leave non-object argument fixtures malformed.
pub fn tool_arguments(name: &str, mut arguments: Value) -> String {
    if let Some(fields) = arguments.as_object_mut() {
        fields
            .entry("description")
            .or_insert_with(|| Value::String(format!("Test {}", name.replace('_', " "))));
    }
    arguments.to_string()
}
