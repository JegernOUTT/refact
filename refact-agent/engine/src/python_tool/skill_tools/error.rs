use std::fmt;

#[derive(Debug)]
pub(crate) enum SkillToolError {
    Unverified,
    UnsupportedPlatform,
    Stale,
    UnknownTool,
    ManifestFile,
    Manifest(refact_skills::tool_manifest::ManifestError),
    Entrypoint(String),
    InputSchema,
    InputLimit,
    OutputSchema,
    OutputLimit,
    Denied(String),
    Cancelled,
    Timeout,
    Memory,
    NonJson,
    Script(&'static str),
    Worker,
    Source(String),
}

impl fmt::Display for SkillToolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedPlatform => f.write_str("skill tools require handle-relative file resolution, unavailable on this platform"),
            Self::Unverified => f.write_str("skill tool grant does not match the verified active skill and pinned files"),
            Self::Stale => f.write_str("skill tool activation is no longer current"),
            Self::UnknownTool => f.write_str("skill tool is not in the authorized inventory (use its exact qualified versioned ID)"),
            Self::ManifestFile => f.write_str("cannot read a bounded skill tools.json manifest from the authorized root"),
            Self::Manifest(detail) => write!(f, "invalid skill tool manifest: {detail}"),
            Self::Entrypoint(detail) => write!(f, "skill tool entrypoint must be a bounded UTF-8 .py regular file under the authorized root: {detail}"),
            Self::InputSchema => f.write_str("skill tool arguments do not match the declared input schema"),
            Self::InputLimit => f.write_str("skill tool arguments exceed the input budget"),
            Self::OutputSchema => f.write_str("skill tool result does not match the declared output schema"),
            Self::OutputLimit => f.write_str("skill tool exceeded its output budget (stdout is disabled)"),
            Self::Denied(detail) => write!(f, "skill tool execution was denied: {detail}"),
            Self::Cancelled => f.write_str("skill tool call was cancelled"),
            Self::Timeout => f.write_str("skill tool execution timed out"),
            Self::Memory => f.write_str("skill tool worker exceeded its memory budget"),
            Self::NonJson => f.write_str("skill tool returned a non-JSON value"),
            Self::Script(detail) => write!(f, "skill tool script failed ({detail})"),
            Self::Source(detail) => f.write_str(detail),
            Self::Worker => f.write_str("isolated skill tool worker was unavailable or returned an unexpected response"),
        }
    }
}

impl std::error::Error for SkillToolError {}
