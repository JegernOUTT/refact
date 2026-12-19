//! Typed app datasets: manifest declarations, durable documents and CAS mutations.
//!
//! A dataset is a bounded table an app declares in its manifest. Its rows live in one
//! document per binding or standalone view, apart from UI state, under a revision that every
//! write must name. Everything here is pure: the store performs IO and the command layer
//! decides authority. Declarations grant nothing and nothing here runs app code.

use crate::dataset_query::{filter_matches, validate_filter, Filter};
use crate::validate_identifier;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

type Res<T> = Result<T, String>;

pub const MAX_DATASETS: usize = 16;
pub const MAX_DATASET_FIELDS: usize = 64;
pub const DEFAULT_MAX_ROWS: u32 = 5_000;
pub const MAX_DATASET_ROWS: u32 = 20_000;
pub const MAX_ENUM_VALUES: usize = 64;
pub const DEFAULT_STRING_LENGTH: u32 = 4_096;
pub const MAX_STRING_LENGTH: u32 = 16_384;
pub const MAX_JSON_FIELD_BYTES: usize = 16 * 1024;
pub const MAX_ROW_BYTES: usize = 64 * 1024;
pub const MAX_DATASET_DOCUMENT_BYTES: usize = 16 * 1024 * 1024;
/// Rows one mutation may write; a replacing transform adds one `clear` operation.
pub const MAX_MUTATION_ROWS: usize = 5_000;
pub const MAX_MUTATION_OPS: usize = MAX_MUTATION_ROWS + 1;
pub(crate) const MAX_DESCRIPTION_CHARS: usize = 1024;
const MAX_FIELD_DESCRIPTION_CHARS: usize = 512;
const MAX_FIELD_NAME: usize = 64;
const MAX_ENUM_VALUE_CHARS: usize = 80;
const MAX_JSON_DEPTH: usize = 16;
/// Largest integer every f64 bound represents exactly.
const MAX_EXACT_BOUND: f64 = 9_007_199_254_740_992.0;
const DOCUMENT_SCHEMA_VERSION: u32 = 1;

pub(crate) fn is_false(value: &bool) -> bool {
    !*value
}

/// Text authored in a manifest: bounded and free of control characters other than newline
/// and tab.
pub(crate) fn check_text(text: &str, max_chars: usize, what: &str) -> Res<()> {
    if text.len() > max_chars * 4
        || text.chars().count() > max_chars
        || text
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\t')
    {
        return Err(format!(
            "{what} must be at most {max_chars} characters without control characters"
        ));
    }
    Ok(())
}

/// Names a field or argument in an error only when it is a valid identifier.
pub(crate) fn shown(name: &str) -> &str {
    if validate_identifier(name).is_ok() {
        name
    } else {
        "<invalid name>"
    }
}

pub(crate) fn validate_field_name(name: &str) -> Res<()> {
    validate_identifier(name)?;
    if name.len() > MAX_FIELD_NAME || name.starts_with('_') {
        return Err(format!(
            "name '{name}' must be at most {MAX_FIELD_NAME} characters and not start with '_'"
        ));
    }
    Ok(())
}

/// Dataset ids name files, so they are lowercase to stay distinct on case-insensitive disks.
pub fn validate_dataset_id(dataset_id: &str) -> Res<()> {
    validate_identifier(dataset_id)?;
    if dataset_id.bytes().any(|b| b.is_ascii_uppercase()) || dataset_id.starts_with('-') {
        return Err("dataset_id must be lowercase and not start with '-'".into());
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldType {
    String,
    Integer,
    Number,
    Boolean,
    Enum,
    /// Unix epoch milliseconds as a non-negative integer.
    Timestamp,
    /// Bounded opaque JSON; it cannot be filtered, sorted or grouped.
    Json,
}

impl FieldType {
    pub fn label(self) -> &'static str {
        match self {
            Self::String => "a string",
            Self::Integer => "an integer",
            Self::Number => "a number",
            Self::Boolean => "a boolean",
            Self::Enum => "one of the declared values",
            Self::Timestamp => "a non-negative integer of epoch milliseconds",
            Self::Json => "bounded JSON",
        }
    }
    /// Fields that can be compared, grouped and sorted.
    pub fn is_scalar(self) -> bool {
        !matches!(self, Self::Json)
    }
    /// Fields with a meaningful range order.
    pub fn is_ordered(self) -> bool {
        matches!(
            self,
            Self::String | Self::Integer | Self::Number | Self::Timestamp
        )
    }
    pub fn is_numeric(self) -> bool {
        matches!(self, Self::Integer | Self::Number)
    }
    pub fn is_textual(self) -> bool {
        matches!(self, Self::String | Self::Enum)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatasetField {
    pub name: String,
    #[serde(rename = "type")]
    pub field_type: FieldType,
    #[serde(default, skip_serializing_if = "is_false")]
    pub required: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Allowed values of an enum field, required for enums and refused elsewhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub values: Option<Vec<String>>,
    /// Maximum characters of a string field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_length: Option<u32>,
    /// Inclusive bounds of an integer, number or timestamp field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
}

impl DatasetField {
    pub fn validate(&self) -> Res<()> {
        validate_field_name(&self.name)?;
        let name = &self.name;
        check_text(
            &self.description,
            MAX_FIELD_DESCRIPTION_CHARS,
            "field description",
        )?;
        let kind = self.field_type;
        if self.values.is_some() != (kind == FieldType::Enum) {
            return Err(format!(
                "field '{name}': values are required for enum fields and allowed only there"
            ));
        }
        if let Some(values) = &self.values {
            if values.is_empty() || values.len() > MAX_ENUM_VALUES {
                return Err(format!(
                    "field '{name}' needs 1..={MAX_ENUM_VALUES} enum values"
                ));
            }
            let mut seen = BTreeSet::new();
            for value in values {
                if value.is_empty()
                    || value.chars().count() > MAX_ENUM_VALUE_CHARS
                    || value.chars().any(char::is_control)
                    || !seen.insert(value)
                {
                    return Err(format!(
                        "field '{name}' has an empty, duplicate, control or over-long enum value"
                    ));
                }
            }
        }
        match self.max_length {
            Some(_) if kind != FieldType::String => {
                return Err(format!(
                    "field '{name}': max_length applies only to string fields"
                ))
            }
            Some(n) if n == 0 || n > MAX_STRING_LENGTH => {
                return Err(format!(
                    "field '{name}': max_length must be 1..={MAX_STRING_LENGTH}"
                ))
            }
            _ => {}
        }
        if self.min.is_some() || self.max.is_some() {
            if !matches!(
                kind,
                FieldType::Integer | FieldType::Number | FieldType::Timestamp
            ) {
                return Err(format!(
                    "field '{name}': min and max apply only to integer, number and timestamp fields"
                ));
            }
            for bound in [self.min, self.max].into_iter().flatten() {
                if !bound.is_finite()
                    || (kind != FieldType::Number
                        && (bound.fract() != 0.0 || bound.abs() > MAX_EXACT_BOUND))
                {
                    return Err(format!(
                        "field '{name}': bounds must be finite and integral for integer fields"
                    ));
                }
            }
            if let (Some(min), Some(max)) = (self.min, self.max) {
                if min > max {
                    return Err(format!("field '{name}': min exceeds max"));
                }
            }
        }
        Ok(())
    }

    pub fn string_limit(&self) -> usize {
        self.max_length.unwrap_or(DEFAULT_STRING_LENGTH) as usize
    }

    /// A stored or written value: its type and every declared constraint.
    pub fn check_value(&self, value: &Value) -> Res<()> {
        let name = &self.name;
        let wrong = || {
            Err(format!(
                "field '{name}' expects {}",
                self.field_type.label()
            ))
        };
        match self.field_type {
            FieldType::String => {
                let Some(text) = value.as_str() else {
                    return wrong();
                };
                let limit = self.string_limit();
                if text.len() > limit * 4 || text.chars().count() > limit {
                    return Err(format!("field '{name}' is longer than {limit} characters"));
                }
            }
            FieldType::Enum => {
                let allowed = self.values.as_deref().unwrap_or_default();
                if !value
                    .as_str()
                    .is_some_and(|text| allowed.iter().any(|v| v == text))
                {
                    return wrong();
                }
            }
            FieldType::Integer | FieldType::Timestamp => {
                let Some(number) = value.as_i64() else {
                    return wrong();
                };
                if self.field_type == FieldType::Timestamp && number < 0 {
                    return wrong();
                }
                let below = self.min.is_some_and(|min| (number as i128) < min as i128);
                let above = self.max.is_some_and(|max| (number as i128) > max as i128);
                if below || above {
                    return Err(format!("field '{name}' is out of its declared range"));
                }
            }
            FieldType::Number => {
                let Some(number) = value.as_f64().filter(|_| value.is_number()) else {
                    return wrong();
                };
                if self.min.is_some_and(|min| number < min)
                    || self.max.is_some_and(|max| number > max)
                {
                    return Err(format!("field '{name}' is out of its declared range"));
                }
            }
            FieldType::Boolean => {
                if !value.is_boolean() {
                    return wrong();
                }
            }
            FieldType::Json => {
                if json_depth(value) > MAX_JSON_DEPTH
                    || serde_json::to_vec(value).map_err(|e| e.to_string())?.len()
                        > MAX_JSON_FIELD_BYTES
                {
                    return Err(format!(
                        "field '{name}' exceeds {MAX_JSON_FIELD_BYTES} bytes or depth {MAX_JSON_DEPTH}"
                    ));
                }
            }
        }
        Ok(())
    }
}

fn json_depth(value: &Value) -> usize {
    match value {
        Value::Array(items) => 1 + items.iter().map(json_depth).max().unwrap_or(0),
        Value::Object(map) => 1 + map.values().map(json_depth).max().unwrap_or(0),
        _ => 0,
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatasetDefinition {
    pub dataset_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// A declared string or integer field that identifies each row.
    pub primary_key: String,
    pub fields: Vec<DatasetField>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_rows: Option<u32>,
}

impl DatasetDefinition {
    pub fn validate(&self) -> Res<()> {
        validate_dataset_id(&self.dataset_id)?;
        let id = &self.dataset_id;
        check_text(
            &self.description,
            MAX_DESCRIPTION_CHARS,
            "dataset description",
        )?;
        if self.fields.is_empty() || self.fields.len() > MAX_DATASET_FIELDS {
            return Err(format!(
                "dataset '{id}' needs 1..={MAX_DATASET_FIELDS} fields"
            ));
        }
        let mut names = BTreeSet::new();
        for field in &self.fields {
            field
                .validate()
                .map_err(|e| format!("dataset '{id}': {e}"))?;
            if !names.insert(field.name.as_str()) {
                return Err(format!("dataset '{id}' declares a field twice"));
            }
        }
        let key = self
            .field(&self.primary_key)
            .ok_or_else(|| format!("dataset '{id}': primary_key must name a declared field"))?;
        if !matches!(key.field_type, FieldType::String | FieldType::Integer) {
            return Err(format!(
                "dataset '{id}': primary_key must be a string or integer field"
            ));
        }
        if self
            .max_rows
            .is_some_and(|rows| rows == 0 || rows > MAX_DATASET_ROWS)
        {
            return Err(format!(
                "dataset '{id}': max_rows must be 1..={MAX_DATASET_ROWS}"
            ));
        }
        Ok(())
    }

    pub fn field(&self, name: &str) -> Option<&DatasetField> {
        self.fields.iter().find(|field| field.name == name)
    }

    pub fn row_limit(&self) -> usize {
        self.max_rows.unwrap_or(DEFAULT_MAX_ROWS) as usize
    }

    fn key_field(&self) -> Res<&DatasetField> {
        self.field(&self.primary_key)
            .ok_or_else(|| "primary key field is not declared".into())
    }

    /// The canonical document key of a primary key value.
    pub fn row_key(&self, value: &Value) -> Res<String> {
        self.key_field()?.check_value(value)?;
        match value {
            Value::String(text) => Ok(text.clone()),
            Value::Number(number) if number.as_i64().is_some() => Ok(number.to_string()),
            _ => Err("primary key must be a string or integer".into()),
        }
    }

    /// Validates a written row and returns its key and canonical value: declared fields in
    /// declaration order, nulls omitted.
    pub fn normalize_row(&self, row: &Map<String, Value>) -> Res<(String, Map<String, Value>)> {
        if let Some(unknown) = row.keys().find(|name| self.field(name).is_none()) {
            return Err(format!(
                "dataset '{}' has no field '{}'",
                self.dataset_id,
                shown(unknown)
            ));
        }
        let mut out = Map::new();
        for field in &self.fields {
            match row.get(&field.name) {
                Some(value) if !value.is_null() => {
                    field.check_value(value)?;
                    out.insert(field.name.clone(), value.clone());
                }
                _ if field.required || field.name == self.primary_key => {
                    return Err(format!("required field '{}' is missing", field.name));
                }
                _ => {}
            }
        }
        let key = self.row_key(&out[&self.primary_key])?;
        let size = serde_json::to_vec(&out).map_err(|e| e.to_string())?.len();
        if size > MAX_ROW_BYTES {
            return Err(format!("row exceeds {MAX_ROW_BYTES} bytes"));
        }
        Ok((key, out))
    }

    /// Whether a stored row still satisfies this definition. Rows written under an older
    /// definition may not; queries skip and count them. Fields no longer declared are ignored.
    pub fn row_conforms(&self, key: &str, row: &Map<String, Value>) -> bool {
        self.fields.iter().all(|field| match row.get(&field.name) {
            None | Some(Value::Null) => !(field.required || field.name == self.primary_key),
            Some(value) => field.check_value(value).is_ok(),
        }) && row
            .get(&self.primary_key)
            .and_then(|value| self.row_key(value).ok())
            .is_some_and(|stored| stored == key)
    }
}

/// Where a dataset document lives: one binding or the standalone view. Datasets have no
/// shared scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum DatasetScope {
    Binding { binding_id: Uuid },
    Standalone,
}

/// The document path relative to an app's `.local` directory, apart from UI `state/`.
pub fn dataset_document_path(scope: &DatasetScope, dataset_id: &str) -> Res<String> {
    validate_dataset_id(dataset_id)?;
    Ok(match scope {
        DatasetScope::Binding {
            binding_id,
        } => {
            if binding_id.is_nil() {
                return Err("dataset binding id must not be nil".into());
            }
            format!("datasets/binding-{binding_id}/{dataset_id}.json")
        }
        DatasetScope::Standalone => format!("datasets/standalone/{dataset_id}.json"),
    })
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredRow {
    /// Document revision that last changed this row.
    pub revision: u64,
    pub value: Map<String, Value>,
}

/// The durable rows of one dataset in one scope. Revision 0 with no rows is the state of a
/// dataset never written.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatasetDocument {
    pub schema_version: u32,
    pub revision: u64,
    #[serde(default)]
    pub rows: BTreeMap<String, StoredRow>,
}

impl Default for DatasetDocument {
    fn default() -> Self {
        Self {
            schema_version: DOCUMENT_SCHEMA_VERSION,
            revision: 0,
            rows: BTreeMap::new(),
        }
    }
}

impl DatasetDocument {
    pub fn decode(bytes: &[u8]) -> Res<Self> {
        if bytes.len() > MAX_DATASET_DOCUMENT_BYTES {
            return Err("dataset document exceeds its size limit".into());
        }
        let document: Self =
            serde_json::from_slice(bytes).map_err(|e| format!("invalid dataset document: {e}"))?;
        document.check()?;
        Ok(document)
    }

    fn check(&self) -> Res<()> {
        if self.schema_version != DOCUMENT_SCHEMA_VERSION
            || self.rows.len() > MAX_DATASET_ROWS as usize
            || self
                .rows
                .values()
                .any(|row| row.revision == 0 || row.revision > self.revision)
        {
            return Err("corrupt dataset document".into());
        }
        Ok(())
    }

    /// Bytes of this document as the direct successor of `previous`, for the store to write
    /// in the same transaction that read `previous`.
    pub fn encode_successor(&self, previous: &Self) -> Res<Vec<u8>> {
        if previous.revision.checked_add(1) != Some(self.revision) {
            return Err("dataset revision conflict".into());
        }
        self.check()?;
        let bytes = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        if bytes.len() > MAX_DATASET_DOCUMENT_BYTES {
            return Err(format!(
                "dataset exceeds the {} MiB document limit",
                MAX_DATASET_DOCUMENT_BYTES / (1024 * 1024)
            ));
        }
        Ok(bytes)
    }
}

/// An all-or-nothing change, applied only when `expected_revision` is the document's
/// current revision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatasetMutation {
    pub expected_revision: u64,
    pub ops: Vec<MutationOp>,
}

/// `expected_row_revision`: 0 requires the row to be absent, n requires its revision to be n.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum MutationOp {
    /// Writes the whole row, replacing any row with the same key.
    Upsert {
        row: Map<String, Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_row_revision: Option<u64>,
    },
    /// Sets the given fields of the row with this key (null removes a field) or inserts it.
    /// Fields of the existing row that the definition no longer declares are dropped.
    Merge {
        row: Map<String, Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_row_revision: Option<u64>,
    },
    Delete {
        key: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_row_revision: Option<u64>,
    },
    /// Deletes every conforming row the filter matches.
    DeleteWhere { filter: Filter },
    /// Deletes every row, conforming or not.
    Clear,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MutationOutcome {
    pub dataset_id: String,
    /// The document revision after the mutation; unchanged when nothing changed.
    pub revision: u64,
    pub changed: bool,
    pub inserted: u64,
    pub updated: u64,
    pub deleted: u64,
    /// Deletes whose key had no row.
    pub missing: u64,
}

fn check_row_revision(current: Option<u64>, expected: Option<u64>) -> Res<()> {
    match (expected, current) {
        (None, _) | (Some(0), None) => Ok(()),
        (Some(0), Some(_)) => Err("row already exists".into()),
        (Some(_), None) => Err("row not found".into()),
        (Some(expected), Some(current)) if expected == current => Ok(()),
        (Some(_), Some(_)) => Err("row revision conflict".into()),
    }
}

type WorkingRows = BTreeMap<String, (u64, Map<String, Value>)>;

fn apply_op(
    def: &DatasetDefinition,
    rows: &mut WorkingRows,
    op: &MutationOp,
    next: u64,
    missing: &mut u64,
) -> Res<()> {
    match op {
        MutationOp::Upsert {
            row,
            expected_row_revision,
        } => {
            let (key, value) = def.normalize_row(row)?;
            check_row_revision(rows.get(&key).map(|r| r.0), *expected_row_revision)?;
            rows.insert(key, (next, value));
        }
        MutationOp::Merge {
            row,
            expected_row_revision,
        } => {
            if let Some(unknown) = row.keys().find(|name| def.field(name).is_none()) {
                return Err(format!(
                    "dataset '{}' has no field '{}'",
                    def.dataset_id,
                    shown(unknown)
                ));
            }
            let key_value = row
                .get(&def.primary_key)
                .filter(|value| !value.is_null())
                .ok_or("merge row must include the primary key")?;
            let key = def.row_key(key_value)?;
            let current = rows.get(&key);
            check_row_revision(current.map(|r| r.0), *expected_row_revision)?;
            let mut merged: Map<String, Value> = current
                .map(|(_, value)| {
                    value
                        .iter()
                        .filter(|(name, _)| def.field(name).is_some())
                        .map(|(name, value)| (name.clone(), value.clone()))
                        .collect()
                })
                .unwrap_or_default();
            for (name, value) in row {
                if value.is_null() {
                    merged.remove(name);
                } else {
                    merged.insert(name.clone(), value.clone());
                }
            }
            let (key, value) = def.normalize_row(&merged)?;
            rows.insert(key, (next, value));
        }
        MutationOp::Delete {
            key,
            expected_row_revision,
        } => {
            let key = def.row_key(key)?;
            check_row_revision(rows.get(&key).map(|r| r.0), *expected_row_revision)?;
            if rows.remove(&key).is_none() {
                *missing += 1;
            }
        }
        MutationOp::DeleteWhere {
            filter,
        } => {
            validate_filter(def, filter)?;
            rows.retain(|key, (_, value)| {
                !(def.row_conforms(key, value) && filter_matches(filter, value))
            });
        }
        MutationOp::Clear => rows.clear(),
    }
    Ok(())
}

/// Applies `mutation` to `doc`. Returns the next document, or `None` when no row changed so
/// nothing needs writing. A row that ends identical to its stored value keeps its revision.
pub fn apply_mutation(
    def: &DatasetDefinition,
    doc: &DatasetDocument,
    mutation: &DatasetMutation,
) -> Res<(Option<DatasetDocument>, MutationOutcome)> {
    def.validate()?;
    if mutation.ops.is_empty() || mutation.ops.len() > MAX_MUTATION_OPS {
        return Err(format!(
            "a mutation needs 1..={MAX_MUTATION_OPS} operations"
        ));
    }
    if mutation.expected_revision != doc.revision {
        return Err("dataset revision conflict".into());
    }
    let next = doc
        .revision
        .checked_add(1)
        .ok_or("dataset revision overflow")?;
    let mut rows: WorkingRows = doc
        .rows
        .iter()
        .map(|(key, row)| (key.clone(), (row.revision, row.value.clone())))
        .collect();
    let mut missing = 0;
    for (index, op) in mutation.ops.iter().enumerate() {
        apply_op(def, &mut rows, op, next, &mut missing)
            .map_err(|e| format!("operation {index}: {e}"))?;
    }
    let limit = def.row_limit();
    if rows.len() > limit && rows.len() > doc.rows.len() {
        return Err(format!(
            "dataset '{}' is limited to {limit} rows",
            def.dataset_id
        ));
    }
    let mut outcome = MutationOutcome {
        dataset_id: def.dataset_id.clone(),
        revision: doc.revision,
        changed: false,
        inserted: 0,
        updated: 0,
        deleted: 0,
        missing,
    };
    let mut kept = BTreeMap::new();
    for (key, (_, value)) in rows {
        let row = match doc.rows.get(&key) {
            Some(old) if old.value == value => old.clone(),
            old => {
                if old.is_some() {
                    outcome.updated += 1;
                } else {
                    outcome.inserted += 1;
                }
                StoredRow {
                    revision: next,
                    value,
                }
            }
        };
        kept.insert(key, row);
    }
    outcome.deleted = doc
        .rows
        .keys()
        .filter(|key| !kept.contains_key(*key))
        .count() as u64;
    if outcome.inserted + outcome.updated + outcome.deleted == 0 {
        return Ok((None, outcome));
    }
    outcome.changed = true;
    outcome.revision = next;
    Ok((
        Some(DatasetDocument {
            schema_version: DOCUMENT_SCHEMA_VERSION,
            revision: next,
            rows: kept,
        }),
        outcome,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn def() -> DatasetDefinition {
        serde_json::from_value(json!({
            "dataset_id": "tests",
            "primary_key": "id",
            "max_rows": 3,
            "fields": [
                {"name": "id", "type": "string", "max_length": 8},
                {"name": "status", "type": "enum", "required": true,
                    "values": ["passed", "failed"]},
                {"name": "duration_ms", "type": "integer", "min": 0, "max": 1000},
                {"name": "note", "type": "string"},
                {"name": "data", "type": "json"}
            ]
        }))
        .unwrap()
    }

    fn row(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    fn upsert(value: Value) -> MutationOp {
        MutationOp::Upsert {
            row: row(value),
            expected_row_revision: None,
        }
    }

    fn apply(
        doc: &DatasetDocument,
        ops: Vec<MutationOp>,
    ) -> Res<(Option<DatasetDocument>, MutationOutcome)> {
        apply_mutation(
            &def(),
            doc,
            &DatasetMutation {
                expected_revision: doc.revision,
                ops,
            },
        )
    }

    fn seeded() -> DatasetDocument {
        apply(
            &DatasetDocument::default(),
            vec![
                upsert(json!({"id": "a", "status": "passed", "duration_ms": 5})),
                upsert(json!({"id": "b", "status": "failed", "note": "boom"})),
            ],
        )
        .unwrap()
        .0
        .unwrap()
    }

    #[test]
    fn definitions_refuse_inconsistent_declarations() {
        def().validate().unwrap();
        let invalid = |patch: &dyn Fn(&mut Value)| {
            let mut value = serde_json::to_value(def()).unwrap();
            patch(&mut value);
            serde_json::from_value::<DatasetDefinition>(value)
                .map_err(|e| e.to_string())
                .and_then(|d| d.validate())
                .unwrap_err()
        };
        invalid(&|v| v["dataset_id"] = json!("Tests"));
        invalid(&|v| v["primary_key"] = json!("missing"));
        invalid(&|v| v["primary_key"] = json!("status"));
        invalid(&|v| v["max_rows"] = json!(MAX_DATASET_ROWS + 1));
        invalid(&|v| v["fields"][1]["values"] = json!(null));
        invalid(&|v| v["fields"][1]["values"] = json!(["passed", "passed"]));
        invalid(&|v| v["fields"][3]["values"] = json!(["x"]));
        invalid(&|v| v["fields"][3]["name"] = json!("_revision"));
        invalid(&|v| v["fields"][3]["name"] = json!("status"));
        invalid(&|v| v["fields"][2]["min"] = json!(0.5));
        invalid(&|v| v["fields"][2]["min"] = json!(2000));
        invalid(&|v| v["fields"][3]["min"] = json!(1));
        invalid(&|v| v["fields"][0]["extra"] = json!(1));
    }

    #[test]
    fn rows_are_typed_bounded_and_canonical() {
        let d = def();
        let (key, value) = d
            .normalize_row(&row(
                json!({"note": null, "duration_ms": 7, "status": "passed", "id": "k"}),
            ))
            .unwrap();
        assert_eq!(key, "k");
        assert_eq!(
            value.keys().collect::<Vec<_>>(),
            ["id", "status", "duration_ms"],
            "declaration order, nulls dropped"
        );
        for (bad, why) in [
            (
                json!({"id": "k", "status": "passed", "other": 1}),
                "unknown",
            ),
            (json!({"id": "k"}), "required status"),
            (json!({"status": "passed"}), "primary key"),
            (json!({"id": "k", "status": "flaky"}), "enum"),
            (
                json!({"id": "k", "status": "passed", "duration_ms": 1.5}),
                "integer",
            ),
            (
                json!({"id": "k", "status": "passed", "duration_ms": 1001}),
                "range",
            ),
            (
                json!({"id": "k", "status": "passed", "duration_ms": -1}),
                "range",
            ),
            (json!({"id": "123456789", "status": "passed"}), "max_length"),
            (json!({"id": 7, "status": "passed"}), "key type"),
            (
                json!({"id": "k", "status": "passed", "data": "x".repeat(MAX_JSON_FIELD_BYTES)}),
                "json size",
            ),
        ] {
            assert!(d.normalize_row(&row(bad)).is_err(), "{why} accepted");
        }
        let mut deep = json!(1);
        for _ in 0..=MAX_JSON_DEPTH {
            deep = json!([deep]);
        }
        assert!(d
            .normalize_row(&row(json!({"id": "k", "status": "passed", "data": deep})))
            .is_err());
    }

    #[test]
    fn mutations_require_the_current_revision_and_are_all_or_nothing() {
        let doc = seeded();
        assert_eq!(doc.revision, 1);
        let stale = apply_mutation(
            &def(),
            &doc,
            &DatasetMutation {
                expected_revision: 0,
                ops: vec![upsert(json!({"id": "c", "status": "passed"}))],
            },
        );
        assert_eq!(stale.unwrap_err(), "dataset revision conflict");
        let failed = apply(
            &doc,
            vec![
                upsert(json!({"id": "c", "status": "passed"})),
                upsert(json!({"id": "d", "status": "unknown"})),
            ],
        )
        .unwrap_err();
        assert!(failed.starts_with("operation 1:"), "{failed}");
        assert!(apply(&doc, vec![]).is_err());
    }

    #[test]
    fn unchanged_rows_keep_revisions_and_no_op_writes_nothing() {
        let doc = seeded();
        let (same, outcome) = apply(
            &doc,
            vec![upsert(
                json!({"id": "a", "status": "passed", "duration_ms": 5}),
            )],
        )
        .unwrap();
        assert!(same.is_none());
        assert_eq!((outcome.changed, outcome.revision), (false, 1));

        let (next, outcome) = apply(
            &doc,
            vec![
                MutationOp::Clear,
                upsert(json!({"id": "a", "status": "passed", "duration_ms": 5})),
                upsert(json!({"id": "c", "status": "failed"})),
            ],
        )
        .unwrap();
        let next = next.unwrap();
        assert_eq!(
            (
                outcome.inserted,
                outcome.updated,
                outcome.deleted,
                outcome.revision
            ),
            (1, 0, 1, 2)
        );
        assert_eq!(
            next.rows["a"].revision, 1,
            "rewritten identical row kept its revision"
        );
        assert_eq!(next.rows["c"].revision, 2);
        assert!(!next.rows.contains_key("b"));
    }

    #[test]
    fn row_revisions_guard_individual_rows() {
        let doc = seeded();
        let guarded = |key: &str, expected: u64| MutationOp::Delete {
            key: json!(key),
            expected_row_revision: Some(expected),
        };
        assert_eq!(
            apply(&doc, vec![guarded("a", 7)]).unwrap_err(),
            "operation 0: row revision conflict"
        );
        assert_eq!(
            apply(&doc, vec![guarded("zz", 1)]).unwrap_err(),
            "operation 0: row not found"
        );
        let create_only = MutationOp::Upsert {
            row: row(json!({"id": "a", "status": "failed"})),
            expected_row_revision: Some(0),
        };
        assert_eq!(
            apply(&doc, vec![create_only]).unwrap_err(),
            "operation 0: row already exists"
        );
        let (next, outcome) = apply(&doc, vec![guarded("a", 1), guarded("zz", 0)]).unwrap();
        assert_eq!((outcome.deleted, outcome.missing), (1, 1));
        assert!(!next.unwrap().rows.contains_key("a"));
    }

    #[test]
    fn merge_sets_fields_and_null_removes_them() {
        let mut doc = seeded();
        doc.rows
            .get_mut("b")
            .unwrap()
            .value
            .insert("retired".into(), json!(1));
        let (next, outcome) = apply(
            &doc,
            vec![MutationOp::Merge {
                row: row(json!({"id": "b", "status": "passed", "note": null})),
                expected_row_revision: Some(1),
            }],
        )
        .unwrap();
        assert_eq!(outcome.updated, 1);
        assert_eq!(
            Value::Object(next.unwrap().rows["b"].value.clone()),
            json!({"id": "b", "status": "passed"}),
            "merge dropped the removed field and the undeclared stale field"
        );
        assert!(apply(
            &doc,
            vec![MutationOp::Merge {
                row: row(json!({"id": "b", "status": null})),
                expected_row_revision: None,
            }]
        )
        .is_err());
        assert!(apply(
            &doc,
            vec![MutationOp::Merge {
                row: row(json!({"status": "passed"})),
                expected_row_revision: None,
            }]
        )
        .is_err());
    }

    #[test]
    fn delete_where_and_row_limit() {
        let doc = seeded();
        let (next, outcome) = apply(
            &doc,
            vec![MutationOp::DeleteWhere {
                filter: serde_json::from_value(
                    json!({"op": "eq", "field": "status", "value": "failed"}),
                )
                .unwrap(),
            }],
        )
        .unwrap();
        assert_eq!(outcome.deleted, 1);
        assert_eq!(next.unwrap().rows.keys().collect::<Vec<_>>(), ["a"]);
        let over = apply(
            &doc,
            vec![
                upsert(json!({"id": "c", "status": "passed"})),
                upsert(json!({"id": "d", "status": "passed"})),
            ],
        )
        .unwrap_err();
        assert!(over.contains("limited to 3 rows"), "{over}");
        apply(&doc, vec![upsert(json!({"id": "c", "status": "passed"}))]).unwrap();
    }

    #[test]
    fn documents_round_trip_and_refuse_corruption() {
        let first = seeded();
        let bytes = first.encode_successor(&DatasetDocument::default()).unwrap();
        assert_eq!(DatasetDocument::decode(&bytes).unwrap(), first);
        assert_eq!(
            first.encode_successor(&first).unwrap_err(),
            "dataset revision conflict"
        );
        let mut corrupt = serde_json::to_value(&first).unwrap();
        corrupt["rows"]["a"]["revision"] = json!(9);
        assert!(DatasetDocument::decode(&serde_json::to_vec(&corrupt).unwrap()).is_err());
        corrupt["rows"]["a"]["revision"] = json!(1);
        corrupt["schema_version"] = json!(2);
        assert!(DatasetDocument::decode(&serde_json::to_vec(&corrupt).unwrap()).is_err());
        corrupt["schema_version"] = json!(1);
        corrupt["extra"] = json!(true);
        assert!(DatasetDocument::decode(&serde_json::to_vec(&corrupt).unwrap()).is_err());
    }

    #[test]
    fn document_paths_are_scoped_and_separate_from_state() {
        let binding = Uuid::new_v4();
        assert_eq!(
            dataset_document_path(
                &DatasetScope::Binding {
                    binding_id: binding
                },
                "tests"
            )
            .unwrap(),
            format!("datasets/binding-{binding}/tests.json")
        );
        assert_eq!(
            dataset_document_path(&DatasetScope::Standalone, "tests").unwrap(),
            "datasets/standalone/tests.json"
        );
        for id in ["../x", "a/b", "Tests", "", "a.json"] {
            assert!(
                dataset_document_path(&DatasetScope::Standalone, id).is_err(),
                "{id}"
            );
        }
        assert!(dataset_document_path(
            &DatasetScope::Binding {
                binding_id: Uuid::nil()
            },
            "tests"
        )
        .is_err());
        let scope: DatasetScope = serde_json::from_value(json!({"type": "standalone"})).unwrap();
        assert_eq!(scope, DatasetScope::Standalone);
        assert!(serde_json::from_value::<DatasetScope>(json!({"type": "shared"})).is_err());
    }
}
