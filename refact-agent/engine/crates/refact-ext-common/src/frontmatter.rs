//! Markdown frontmatter parsing shared by skills and commands.

pub fn parse_frontmatter_and_body(content: &str) -> (serde_yaml::Value, String) {
    let empty_map = serde_yaml::Value::Mapping(serde_yaml::Mapping::new());
    if !content.starts_with("---") {
        return (empty_map, content.to_string());
    }
    let after_dashes = &content[3..];
    let rest = if after_dashes.starts_with('\n') {
        &after_dashes[1..]
    } else if after_dashes.starts_with("\r\n") {
        &after_dashes[2..]
    } else {
        return (empty_map, content.to_string());
    };
    let (frontmatter_str, body) = if rest.starts_with("---") {
        let after_close = &rest[3..];
        let body = if after_close.starts_with('\n') {
            &after_close[1..]
        } else if after_close.starts_with("\r\n") {
            &after_close[2..]
        } else {
            after_close
        };
        ("", body)
    } else {
        let end_marker = "\n---";
        match rest.find(end_marker) {
            Some(end_pos) => {
                let fm = &rest[..end_pos];
                let after_end = &rest[end_pos + end_marker.len()..];
                let body = if after_end.starts_with('\n') {
                    &after_end[1..]
                } else if after_end.starts_with("\r\n") {
                    &after_end[2..]
                } else {
                    after_end
                };
                (fm, body)
            }
            None => return (empty_map, content.to_string()),
        }
    };
    if frontmatter_str.is_empty() {
        return (empty_map, body.to_string());
    }
    match serde_yaml::from_str::<serde_yaml::Value>(frontmatter_str) {
        Ok(v) => (v, body.to_string()),
        Err(e) => {
            tracing::warn!("Failed to parse frontmatter YAML: {}", e);
            (empty_map, body.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_frontmatter_no_closing() {
        let content = "---\ndescription: unclosed\nno closing dashes";
        let (_, body) = parse_frontmatter_and_body(content);
        assert_eq!(body, content);
    }
}
