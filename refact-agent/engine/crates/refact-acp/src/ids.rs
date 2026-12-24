use std::{fmt, str::FromStr};

const PROJECT_PREFIX: usize = 16;

/// The ACP session id of a Refact chat: `<chat id>.<first 16 characters of the project id>`.
///
/// `session/delete`, `_session/rename` and `_session/batch_get` carry no directory, so the id itself
/// has to name the project.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SessionId {
    chat_id: String,
    project: String,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("not a Refact session id")]
pub struct InvalidSessionId;

impl SessionId {
    pub fn new(chat_id: &str, project_id: &str) -> Result<Self, InvalidSessionId> {
        let project: String = project_id.chars().take(PROJECT_PREFIX).collect();
        format!("{chat_id}.{project}").parse()
    }

    pub fn chat_id(&self) -> &str {
        &self.chat_id
    }

    /// Whether `project_id` is the project this id names.
    pub fn in_project(&self, project_id: &str) -> bool {
        project_id.starts_with(&self.project)
            && (self.project.len() == PROJECT_PREFIX || project_id.len() == self.project.len())
    }
}

fn is_id(part: &str) -> bool {
    !part.is_empty()
        && part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl FromStr for SessionId {
    type Err = InvalidSessionId;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (chat_id, project) = value.split_once('.').ok_or(InvalidSessionId)?;
        if !is_id(chat_id) || !is_id(project) || project.len() > PROJECT_PREFIX {
            return Err(InvalidSessionId);
        }
        Ok(Self {
            chat_id: chat_id.to_owned(),
            project: project.to_owned(),
        })
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.chat_id, self.project)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROJECT: &str = "a5ef23b532caf0f6c1d2e3f4a5b6c7d8a5ef23b532caf0f6c1d2e3f4a5b6c7d8";

    #[test]
    fn a_session_id_names_its_chat_and_project() {
        let id = SessionId::new("c6aeb26c-01c6", PROJECT).unwrap();
        assert_eq!(id.to_string(), "c6aeb26c-01c6.a5ef23b532caf0f6");
        let parsed: SessionId = id.to_string().parse().unwrap();
        assert_eq!(parsed, id);
        assert_eq!(parsed.chat_id(), "c6aeb26c-01c6");
        assert!(parsed.in_project(PROJECT));
        assert!(!parsed.in_project("b5ef23b532caf0f6c1d2e3f4a5b6c7d8"));
    }

    #[test]
    fn a_short_project_id_matches_only_itself() {
        let id = SessionId::new("chat", "demo").unwrap();
        assert!(id.in_project("demo"));
        assert!(!id.in_project("demo-2"));
    }

    #[test]
    fn foreign_ids_are_refused() {
        for value in [
            "",
            "chat",
            ".p",
            "chat.",
            "a/b.p",
            "chat.p.q",
            "chat.0123456789abcdef0",
        ] {
            assert!(value.parse::<SessionId>().is_err(), "{value}");
        }
    }
}
