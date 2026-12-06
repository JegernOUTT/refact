//! V1 skill-tool manifest declarations and validation, independent of discovery.
//!
//! A manifest is a UTF-8 JSON object with `schema_version: 1` and a `tools` array.
//! Each declaration has an `id`, `description`, `entrypoint`, `input_schema`,
//! and `limits`, with an optional `output_schema`. Both schemas describe JSON
//! objects using the closed subset documented by [`ToolSchema`]. Manifest format and tool contract
//! versions are independent: a manifest can list several versions of a tool.
//!
//! ```
//! use refact_skills::tool_manifest::SkillToolManifest;
//!
//! let declarations = br#"{
//!   "schema_version": 1,
//!   "tools": [{
//!     "id": "library/list@v1",
//!     "description": "List titles in a fictional library.",
//!     "entrypoint": "examples/library.fixture",
//!     "input_schema": {"type": "object", "additionalProperties": false},
//!     "output_schema": {
//!       "type": "object", "additionalProperties": false,
//!       "properties": {"titles": {"type": "array", "items": {"type": "string"}}},
//!       "required": ["titles"]
//!     },
//!     "limits": {"timeout_ms": 100, "max_input_bytes": 256, "max_output_bytes": 512}
//!   }]
//! }"#;
//! let manifest = SkillToolManifest::parse(declarations)?;
//! assert_eq!(manifest.inventory()[0].id.as_str(), "library/list@v1");
//! # Ok::<(), refact_skills::tool_manifest::ManifestError>(())
//! ```
//!
//! There are no runtime, command-line, environment, or permission declarations.
//! Validation does not resolve a path, verify a source's identity, read a file,
//! or authorize any operation. The caller must bind the inventory to verified
//! skill provenance; a runner must independently resolve the entrypoint under
//! the authorized skill root and enforce its own policy and resource limits.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt;
use std::marker::PhantomData;
use std::str::FromStr;

use serde::de::value::MapAccessDeserializer;
use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

pub const TOOL_MANIFEST_VERSION: u32 = 1;
pub const MAX_MANIFEST_BYTES: usize = 64 * 1024;
pub const MAX_TOOLS_PER_MANIFEST: usize = 32;
pub const MAX_TIMEOUT_MS: u32 = 30_000;
pub const MAX_INPUT_BYTES: u32 = 64 * 1024;
pub const MAX_OUTPUT_BYTES: u32 = 256 * 1024;

const MAX_ID_SEGMENT_BYTES: usize = 63;
const MAX_DESCRIPTION_BYTES: usize = 1_024;
const MAX_ENTRYPOINT_BYTES: usize = 240;
const MAX_PATH_COMPONENT_BYTES: usize = 64;
const MAX_SCHEMA_DEPTH: usize = 12;
const MAX_SCHEMA_NODES: usize = 256;
const MAX_PROPERTY_BYTES: usize = 128;

/// A declared ID of the form `<namespace>/<name>@v<major>`.
///
/// Both name segments are lowercase ASCII alphanumeric with interior hyphens
/// (1–63 bytes apiece). The major version is a positive `u32` with no leading
/// zeros. The namespace is a label in the manifest, not a verified pack ID.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct SkillToolId(String);

impl SkillToolId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SkillToolId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An ID that does not follow the versioned tool ID grammar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidSkillToolId;

impl fmt::Display for InvalidSkillToolId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("expected <namespace>/<name>@v<positive u32> with lowercase ASCII name segments and no leading version zero")
    }
}

impl Error for InvalidSkillToolId {}

impl FromStr for SkillToolId {
    type Err = InvalidSkillToolId;

    fn from_str(id: &str) -> Result<Self, Self::Err> {
        validate_id(id)?;
        Ok(Self(id.to_owned()))
    }
}

impl TryFrom<String> for SkillToolId {
    type Error = InvalidSkillToolId;

    fn try_from(id: String) -> Result<Self, Self::Error> {
        validate_id(&id)?;
        Ok(Self(id))
    }
}

fn validate_id(id: &str) -> Result<(), InvalidSkillToolId> {
    fn valid_segment(value: &str) -> bool {
        let alphanumeric = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
        let bytes = value.as_bytes();
        bytes.len() <= MAX_ID_SEGMENT_BYTES
            && bytes.first().is_some_and(|b| alphanumeric(*b))
            && bytes.last().is_some_and(|b| alphanumeric(*b))
            && bytes.iter().all(|b| alphanumeric(*b) || *b == b'-')
    }

    let (qualified_name, major) = id.split_once("@v").ok_or(InvalidSkillToolId)?;
    let (namespace, name) = qualified_name.split_once('/').ok_or(InvalidSkillToolId)?;
    if !valid_segment(namespace)
        || !valid_segment(name)
        || major.starts_with('0')
        || !major.bytes().all(|b| b.is_ascii_digit())
        || major.parse::<u32>().is_err()
    {
        return Err(InvalidSkillToolId);
    }
    Ok(())
}

/// A JSON Schema subset: explicitly closed objects, homogeneous arrays, and
/// scalar types. Objects declare `additionalProperties: false`; `properties`
/// and `required` may be omitted if empty. Arrays require `items`. Unknown
/// keywords (including `$ref`), type unions, and free-form object schemas are
/// not supported. Use [`ToolSchema::accepts`] to check a JSON instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ToolSchema {
    Object {
        #[serde(
            default,
            deserialize_with = "deserialize_unique_properties",
            skip_serializing_if = "BTreeMap::is_empty"
        )]
        properties: BTreeMap<String, ToolSchema>,
        #[serde(
            default,
            deserialize_with = "deserialize_unique_required",
            skip_serializing_if = "BTreeSet::is_empty"
        )]
        required: BTreeSet<String>,
        #[serde(rename = "additionalProperties")]
        additional_properties: bool,
    },
    Array {
        #[serde(deserialize_with = "deserialize_object")]
        items: Box<ToolSchema>,
    },
    String {},
    Boolean {},
    Integer {},
    Number {},
    Null {},
}

impl ToolSchema {
    /// Checks a JSON instance without coercions. In the V1 wire contract an integer
    /// is encoded as an integral JSON number, not as a float or a string.
    pub fn accepts(&self, value: &serde_json::Value) -> bool {
        use serde_json::Value;
        match (self, value) {
            (
                Self::Object {
                    properties,
                    required,
                    additional_properties: false,
                },
                Value::Object(object),
            ) => {
                required.iter().all(|key| object.contains_key(key))
                    && object.iter().all(|(key, value)| {
                        properties
                            .get(key)
                            .is_some_and(|schema| schema.accepts(value))
                    })
            }
            (
                Self::Array {
                    items,
                },
                Value::Array(array),
            ) => array.iter().all(|value| items.accepts(value)),
            (Self::Integer {}, Value::Number(n)) => n.is_i64() || n.is_u64(),
            (Self::String {}, Value::String(_))
            | (Self::Boolean {}, Value::Bool(_))
            | (Self::Number {}, Value::Number(_))
            | (Self::Null {}, Value::Null) => true,
            _ => false,
        }
    }
}

// Derived struct and internally tagged enum deserializers may accept sequences
// as positional fields. The V1 contract permits only objects at these sites.
fn deserialize_object<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct Object<T>(PhantomData<T>);
    impl<'de, T: Deserialize<'de>> Visitor<'de> for Object<T> {
        type Value = T;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an object")
        }

        fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
            T::deserialize(MapAccessDeserializer::new(map))
        }
    }
    deserializer.deserialize_map(Object(PhantomData))
}

#[derive(Debug, Deserialize)]
#[serde(bound(deserialize = "T: Deserialize<'de>"))]
struct ObjectOnly<T>(#[serde(deserialize_with = "deserialize_object")] T);

fn deserialize_unique_properties<'de, D>(
    deserializer: D,
) -> Result<BTreeMap<String, ToolSchema>, D::Error>
where
    D: Deserializer<'de>,
{
    struct Properties;
    impl<'de> Visitor<'de> for Properties {
        type Value = BTreeMap<String, ToolSchema>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a map of uniquely named properties")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut properties = BTreeMap::new();
            while let Some((key, ObjectOnly(schema))) = map.next_entry()? {
                if properties.insert(key, schema).is_some() {
                    return Err(de::Error::custom("duplicate schema property"));
                }
            }
            Ok(properties)
        }
    }
    deserializer.deserialize_map(Properties)
}

fn deserialize_unique_required<'de, D>(deserializer: D) -> Result<BTreeSet<String>, D::Error>
where
    D: Deserializer<'de>,
{
    struct Required;
    impl<'de> Visitor<'de> for Required {
        type Value = BTreeSet<String>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an array of unique required property names")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut required = BTreeSet::new();
            while let Some(name) = seq.next_element()? {
                if !required.insert(name) {
                    return Err(de::Error::custom("duplicate required property name"));
                }
            }
            Ok(required)
        }
    }
    deserializer.deserialize_seq(Required)
}

/// Explicit instance byte and wall-clock budgets requested by the declaration.
/// Acceptance only checks them against the manifest ceilings; it does not
/// promise that a runner will grant or enforce these exact budgets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillToolLimits {
    pub timeout_ms: u32,
    pub max_input_bytes: u32,
    pub max_output_bytes: u32,
}

// Omission is allowed; an explicitly supplied output schema must still be an object.
fn deserialize_optional_schema<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<ToolSchema>, D::Error> {
    deserialize_object(deserializer).map(Some)
}

/// Inventory metadata, not an authorized or resolved tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillToolDeclaration {
    pub id: SkillToolId,
    pub description: String,
    /// Skill-directory-relative spelling, not a resolved path. Components use
    /// ASCII letters, digits, dots, hyphens and underscores, separated by `/`.
    /// Empty components, `.`/`..`, trailing dots, and Windows device names are
    /// rejected on every platform. No extension or executable type is inferred.
    pub entrypoint: String,
    #[serde(deserialize_with = "deserialize_object")]
    pub input_schema: ToolSchema,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_schema",
        skip_serializing_if = "Option::is_none"
    )]
    pub output_schema: Option<ToolSchema>,
    #[serde(deserialize_with = "deserialize_object")]
    pub limits: SkillToolLimits,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifest {
    schema_version: u32,
    tools: Vec<ObjectOnly<SkillToolDeclaration>>,
}

/// A validated manifest whose immutable inventory is sorted by the full ID's
/// ASCII spelling. Schema properties and required names also have stable order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SkillToolManifest {
    schema_version: u32,
    tools: Vec<SkillToolDeclaration>,
}

impl SkillToolManifest {
    /// Parses and validates one complete JSON document, rejecting oversized
    /// input before decoding it. The caller supplies bytes; no paths are read.
    /// Unknown fields and duplicate object keys are rejected. An empty inventory
    /// is valid; one invalid declaration rejects the entire manifest.
    pub fn parse(bytes: &[u8]) -> Result<Self, ManifestError> {
        if bytes.len() > MAX_MANIFEST_BYTES {
            return Err(ManifestError::TooLarge {
                bytes: bytes.len(),
            });
        }
        let ObjectOnly(raw): ObjectOnly<RawManifest> =
            serde_json::from_slice(bytes).map_err(ManifestError::InvalidJson)?;
        if raw.schema_version != TOOL_MANIFEST_VERSION {
            return Err(invalid(
                "schema_version",
                format!(
                    "unsupported version {}; expected {TOOL_MANIFEST_VERSION}",
                    raw.schema_version
                ),
            ));
        }
        if raw.tools.len() > MAX_TOOLS_PER_MANIFEST {
            return Err(invalid(
                "tools",
                format!("must declare at most {MAX_TOOLS_PER_MANIFEST} tools"),
            ));
        }
        let mut seen = BTreeSet::new();
        for (i, ObjectOnly(tool)) in raw.tools.iter().enumerate() {
            let field = format!("tools[{i}]");
            if !seen.insert(&tool.id) {
                return Err(invalid(
                    format!("{field}.id"),
                    format!("duplicate ID {}", tool.id),
                ));
            }
            validate_tool(tool, &field)?;
        }
        let mut tools: Vec<_> = raw.tools.into_iter().map(|ObjectOnly(tool)| tool).collect();
        tools.sort_unstable_by(|left, right| left.id.cmp(&right.id));
        Ok(Self {
            schema_version: raw.schema_version,
            tools,
        })
    }

    pub fn schema_version(&self) -> u32 {
        self.schema_version
    }

    /// All declarations, sorted by full tool ID.
    pub fn inventory(&self) -> &[SkillToolDeclaration] {
        &self.tools
    }

    /// Exact versioned lookup, with no version fallback.
    pub fn get(&self, id: &SkillToolId) -> Option<&SkillToolDeclaration> {
        let i = self.tools.binary_search_by(|tool| tool.id.cmp(id)).ok()?;
        Some(&self.tools[i])
    }
}

#[derive(Debug)]
pub enum ManifestError {
    TooLarge {
        bytes: usize,
    },
    /// Decoding failed (including a malformed or unknown field).
    InvalidJson(serde_json::Error),
    InvalidDeclaration {
        field: String,
        message: String,
    },
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge {
                bytes,
            } => {
                write!(
                    f,
                    "tool manifest has {bytes} bytes (maximum {MAX_MANIFEST_BYTES})"
                )
            }
            Self::InvalidJson(error) => write!(f, "invalid tool manifest JSON: {error}"),
            Self::InvalidDeclaration {
                field,
                message,
            } => write!(f, "{field}: {message}"),
        }
    }
}

impl Error for ManifestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidJson(error) => Some(error),
            _ => None,
        }
    }
}

fn invalid(field: impl Into<String>, message: impl Into<String>) -> ManifestError {
    ManifestError::InvalidDeclaration {
        field: field.into(),
        message: message.into(),
    }
}

fn validate_tool(tool: &SkillToolDeclaration, field: &str) -> Result<(), ManifestError> {
    if tool.description.trim().is_empty()
        || tool.description.len() > MAX_DESCRIPTION_BYTES
        || tool.description.chars().any(char::is_control)
    {
        return Err(invalid(
            format!("{field}.description"),
            format!(
                "expected non-blank text without controls (maximum {MAX_DESCRIPTION_BYTES} bytes)"
            ),
        ));
    }
    if !valid_entrypoint(&tool.entrypoint) {
        return Err(invalid(
            format!("{field}.entrypoint"),
            "expected a portable skill-relative path with forward slashes and no dot or parent components",
        ));
    }
    for (name, value, max) in [
        ("timeout_ms", tool.limits.timeout_ms, MAX_TIMEOUT_MS),
        (
            "max_input_bytes",
            tool.limits.max_input_bytes,
            MAX_INPUT_BYTES,
        ),
        (
            "max_output_bytes",
            tool.limits.max_output_bytes,
            MAX_OUTPUT_BYTES,
        ),
    ] {
        if !(1..=max).contains(&value) {
            return Err(invalid(
                format!("{field}.limits.{name}"),
                format!("must be between 1 and {max}"),
            ));
        }
    }
    for (name, schema) in std::iter::once(("input_schema", &tool.input_schema)).chain(
        tool.output_schema
            .as_ref()
            .map(|schema| ("output_schema", schema)),
    ) {
        let field = format!("{field}.{name}");
        if !matches!(schema, ToolSchema::Object { .. }) {
            return Err(invalid(field, "schema root must be an object"));
        }
        let mut remaining_nodes = MAX_SCHEMA_NODES;
        validate_schema(schema, &field, 1, &mut remaining_nodes)?;
    }
    Ok(())
}

// Host-independent spelling checks: using Path::components alone would miss
// Windows prefixes on Unix and normalize dot/repeated separator components.
fn valid_entrypoint(path: &str) -> bool {
    path.len() <= MAX_ENTRYPOINT_BYTES
        && path.split('/').all(|component| {
            if component.is_empty()
                || component.len() > MAX_PATH_COMPONENT_BYTES
                || component.ends_with('.')
                || !component
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            {
                return false;
            }
            let stem = component
                .split('.')
                .next()
                .unwrap_or_default()
                .to_ascii_uppercase();
            !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
                && !(stem.len() == 4
                    && (stem.starts_with("COM") || stem.starts_with("LPT"))
                    && stem.as_bytes()[3].is_ascii_digit())
        })
}

fn validate_schema(
    schema: &ToolSchema,
    field: &str,
    depth: usize,
    remaining_nodes: &mut usize,
) -> Result<(), ManifestError> {
    if depth > MAX_SCHEMA_DEPTH {
        return Err(invalid(
            field,
            format!("schema exceeds {MAX_SCHEMA_DEPTH} levels"),
        ));
    }
    *remaining_nodes = remaining_nodes
        .checked_sub(1)
        .ok_or_else(|| invalid(field, format!("schema exceeds {MAX_SCHEMA_NODES} nodes")))?;
    match schema {
        ToolSchema::Object {
            properties,
            required,
            additional_properties,
        } => {
            if *additional_properties {
                return Err(invalid(
                    format!("{field}.additionalProperties"),
                    "must be false",
                ));
            }
            if required.iter().any(|key| !properties.contains_key(key)) {
                return Err(invalid(
                    format!("{field}.required"),
                    "must name only declared properties",
                ));
            }
            for (key, value) in properties {
                if key.is_empty()
                    || key.len() > MAX_PROPERTY_BYTES
                    || key.chars().any(char::is_control)
                {
                    return Err(invalid(
                        format!("{field}.properties"),
                        "invalid property name",
                    ));
                }
                validate_schema(
                    value,
                    &format!("{field}.properties[{key:?}]"),
                    depth + 1,
                    remaining_nodes,
                )?;
            }
        }
        ToolSchema::Array {
            items,
        } => validate_schema(items, &format!("{field}.items"), depth + 1, remaining_nodes)?,
        _ => {}
    }
    Ok(())
}
