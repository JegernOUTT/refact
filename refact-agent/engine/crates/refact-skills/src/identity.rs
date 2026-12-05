//! Skill names and, eventually, canonical pack identities.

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
