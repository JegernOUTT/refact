//! Logical skill IDs and directory-name constraints.

use crate::CommandSource;

/// The namespace of skills an editor lends to one chat.
pub const EDITOR_NAMESPACE: &str = "ide";

pub(crate) fn candidate_id(source: &CommandSource, dir_name: &str) -> String {
    match source {
        CommandSource::InstalledPlugin(plugin) => format!("{plugin}:{dir_name}"),
        CommandSource::LentByEditor(_) => format!("{EDITOR_NAMESPACE}:{dir_name}"),
        _ => dir_name.to_owned(),
    }
}

/// Validates a canonical invocation ID (`name` or `plugin:name`).
/// This is not a filesystem path validator; use `validate_skill_id` for a single segment.
pub fn validate_skill_invocation_id(id: &str) -> Result<(), String> {
    if let Some((plugin, name)) = id.split_once(':') {
        validate_skill_id(plugin).map_err(|err| format!("invalid plugin namespace: {err}"))?;
        validate_skill_id(name)
    } else {
        validate_skill_id(id)
    }
}

pub(crate) fn validate_portable_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.len() > 64
        || name.starts_with('-')
        || name.ends_with('-')
        || name.contains("--")
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err("use 1–64 lowercase ASCII letters, digits, or hyphens, with no leading, trailing, or consecutive hyphens".into());
    }
    Ok(())
}

/// Validates a legacy skill directory name, not a canonical pack identity.
pub fn validate_skill_id(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("skill name cannot be empty".to_string());
    }
    if name.starts_with('.') {
        return Err("skill name cannot start with '.'".to_string());
    }
    if name.contains('/') || name.contains('\\') || name.contains("..") {
        return Err("skill name contains invalid path characters".to_string());
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
    {
        return Err("skill name must match [a-zA-Z0-9._-]+".to_string());
    }
    Ok(())
}

/// Checks portable length/trailing characters and Windows device names.
/// Callers still need to validate permitted characters for their own context.
pub(crate) fn portable_component(name: &str) -> bool {
    if name.is_empty() || name.len() > 255 || name.ends_with([' ', '.']) {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    !matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) && !stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|number| {
            matches!(
                number,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_skill_id_valid() {
        assert!(validate_skill_id("my-skill").is_ok());
        assert!(validate_skill_id("code_review").is_ok());
        assert!(validate_skill_id("test.v2").is_ok());
        assert!(validate_skill_id("Plugin-123").is_ok());
        assert!(validate_skill_id("abc").is_ok());
    }

    #[test]
    fn test_validate_skill_id_rejects_traversal() {
        assert!(validate_skill_id("../x").is_err());
        assert!(validate_skill_id("../../etc").is_err());
        assert!(validate_skill_id("/abs").is_err());
        assert!(validate_skill_id("x/y").is_err());
        assert!(validate_skill_id("x\\y").is_err());
        assert!(validate_skill_id(".hidden").is_err());
        assert!(validate_skill_id("").is_err());
        assert!(validate_skill_id("..").is_err());
        assert!(validate_skill_id("name with spaces").is_err());
    }
}
