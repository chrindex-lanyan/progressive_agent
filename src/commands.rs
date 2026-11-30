//! User controls are not model-visible messages or tool permissions.
use crate::wire::RpcError;
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UserCommand {
    Stop,
    Compact,
    /// Select one skill for subsequent steps; None clears the selection.
    Skill {
        selector: Option<String>,
    },
}
/// Slash command identifiers are reserved. Paths with further slashes and
/// quoted/fenced text remain ordinary, unmodified model input.
pub fn parse(input: &str) -> Result<Option<UserCommand>, RpcError> {
    let text = input.trim();
    let first = text.split_whitespace().next().unwrap_or("");
    let Some(name) = first.strip_prefix('/') else {
        return Ok(None);
    };
    if name.is_empty()
        || !name.as_bytes()[0].is_ascii_alphabetic()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
    {
        return Ok(None);
    }
    if input.len() > 4096 {
        return Err(RpcError::invalid_params("user command exceeds 4 KiB"));
    }
    match name {
        "stop" if text == "/stop" => Ok(Some(UserCommand::Stop)),
        "stop" => Err(RpcError::invalid_params(
            "/stop takes no arguments and requests a boundary stop",
        )),
        "compact" if text == "/compact" => Ok(Some(UserCommand::Compact)),
        "compact" => Err(RpcError::invalid_params(
            "/compact takes no arguments and queues one manual compaction",
        )),
        "skill" => {
            let parts: Vec<_> = text.split_whitespace().collect();
            if parts.len() != 2
                || text
                    .chars()
                    .any(|character| character.is_control() && !character.is_whitespace())
                || parts[1].len() > crate::skills::MAX_SELECTOR_BYTES
                || !parts[1]
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:".contains(&byte))
            {
                return Err(RpcError::invalid_params(
                    "use /skill <source:name> or /skill clear",
                ));
            }
            Ok(Some(UserCommand::Skill {
                selector: (parts[1] != "clear").then(|| parts[1].to_owned()),
            }))
        }
        _ => Err(RpcError::new(-32601, "unsupported user command")),
    }
}
#[cfg(test)]
#[path = "../tests/unit/common/commands.rs"]
mod tests;
