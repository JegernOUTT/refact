//! Typed domain tools an app declares over its datasets.
//!
//! A tool is a named, typed entry point of one fixed kind: a query template over a dataset,
//! a declarative transform that maps input rows into a dataset mutation, or a reference to a
//! recipe the host registers. Declaring a tool grants nothing. The command layer decides who
//! may call it, and calling a recipe tool only yields a proposal for the host to confirm and
//! run; recipe ids are references, never commands.

use crate::dataset_query::{
    check_filter_value, param_ref, validate_filter, walk_filter, DatasetQuery, Filter, QueryResult,
    ValueRole, MAX_QUERY_LIMIT,
};
use crate::datasets::{
    check_text, is_false, shown, DatasetDefinition, DatasetField, DatasetMutation, FieldType,
    MutationOp, MutationOutcome, MAX_DESCRIPTION_CHARS, MAX_MUTATION_ROWS,
};
use crate::{validate_identifier, AppManifest};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

type Res<T> = Result<T, String>;

pub const MAX_TOOLS: usize = 32;
pub const MAX_TOOL_PARAMETERS: usize = 16;
pub const MAX_TOOL_ID: usize = 64;
pub const MAX_RECIPE_ID: usize = 128;
/// Argument names the tool kinds use for their own inputs.
pub const RESERVED_ARGUMENTS: [&str; 4] = ["limit", "cursor", "expected_revision", "rows"];
const MAX_MAPPING_TABLE: usize = 256;
const MAX_MAPPING_KEY_CHARS: usize = 256;
const MAX_SOURCE_PATH_SEGMENTS: usize = 4;
const MAX_SCALE: f64 = 1e9;
const MAX_EXACT_INTEGER: f64 = 9_007_199_254_740_992.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParameterType {
    String,
    Integer,
    Number,
    Boolean,
    Enum,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolParameter {
    pub name: String,
    #[serde(rename = "type")]
    pub param_type: ParameterType,
    #[serde(default, skip_serializing_if = "is_false")]
    pub required: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub values: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_length: Option<u32>,
}

impl ToolParameter {
    /// The parameter as a field, so arguments obey the same type rules as rows.
    pub fn as_field(&self) -> DatasetField {
        DatasetField {
            name: self.name.clone(),
            field_type: match self.param_type {
                ParameterType::String => FieldType::String,
                ParameterType::Integer => FieldType::Integer,
                ParameterType::Number => FieldType::Number,
                ParameterType::Boolean => FieldType::Boolean,
                ParameterType::Enum => FieldType::Enum,
            },
            required: self.required,
            description: self.description.clone(),
            values: self.values.clone(),
            max_length: self.max_length,
            min: None,
            max: None,
        }
    }

    fn validate(&self) -> Res<()> {
        if RESERVED_ARGUMENTS.contains(&self.name.as_str()) {
            return Err(format!("parameter name '{}' is reserved", self.name));
        }
        self.as_field()
            .validate()
            .map_err(|e| format!("parameter {e}"))
    }
}

/// Where a transform takes one field's value. Exactly one of `from`, `param` or `const`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FieldMapping {
    /// Dotted path into each input row, at most four identifier segments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// A declared tool parameter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub param: Option<String>,
    #[serde(default, rename = "const", skip_serializing_if = "Option::is_none")]
    pub constant: Option<Value>,
    /// Translates a string, boolean or number source, by its text, to a field value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub values: Option<BTreeMap<String, Value>>,
    /// Multiplies a numeric source; integer and timestamp fields round to the nearest integer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale: Option<f64>,
    /// Used when the source is missing or null, or is absent from `values`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransformMode {
    /// Writes each mapped row.
    Upsert,
    /// Replaces every row of the dataset with the mapped rows, atomically.
    Replace,
    /// Deletes the rows whose mapped primary keys are given.
    Delete,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ToolOperation {
    /// A query template; filter values may be `{"param": "<name>"}`.
    Query {
        dataset_id: String,
        #[serde(default)]
        query: DatasetQuery,
    },
    Transform {
        dataset_id: String,
        mode: TransformMode,
        map: BTreeMap<String, FieldMapping>,
    },
    /// A reference to a host-registered recipe. Calls return a proposal; the host confirms
    /// and runs it, and may feed its rows to `output_tool`, a transform of this app.
    Recipe {
        recipe_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_tool: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolDefinition {
    pub tool_id: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parameters: Vec<ToolParameter>,
    pub operation: ToolOperation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    Query,
    Transform,
    Recipe,
}

/// What calling a tool can do, for the host's authorization: read a dataset, write a
/// dataset, or propose a host recipe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolEffect {
    Read,
    Write,
    Recipe,
}

pub fn validate_recipe_id(recipe_id: &str) -> Res<()> {
    let segment_ok = |segment: &str| {
        !segment.is_empty()
            && !segment.starts_with('-')
            && segment
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    };
    if recipe_id.len() > MAX_RECIPE_ID || !recipe_id.split('.').all(segment_ok) {
        return Err(format!(
            "recipe_id must be at most {MAX_RECIPE_ID} characters of dotted lowercase segments"
        ));
    }
    Ok(())
}

/// Whether a parameter can stand in for a value of `field` in the given role.
fn parameter_fits(param: &ToolParameter, field: &DatasetField, role: ValueRole) -> bool {
    use ParameterType as P;
    let textual = matches!(param.param_type, P::String | P::Enum);
    match (role, field.field_type) {
        (ValueRole::Text, _) | (_, FieldType::String) => textual,
        (_, FieldType::Enum) => match param.param_type {
            P::Enum => {
                let allowed = field.values.as_deref().unwrap_or_default();
                param
                    .values
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .all(|value| allowed.contains(value))
            }
            P::String => true,
            _ => false,
        },
        (_, FieldType::Integer | FieldType::Timestamp) => param.param_type == P::Integer,
        (_, FieldType::Number) => matches!(param.param_type, P::Integer | P::Number),
        (_, FieldType::Boolean) => param.param_type == P::Boolean,
        (_, FieldType::Json) => false,
    }
}

fn dataset<'a>(manifest: &'a AppManifest, dataset_id: &str) -> Res<&'a DatasetDefinition> {
    manifest
        .dataset(dataset_id)
        .ok_or_else(|| format!("app declares no dataset '{}'", shown(dataset_id)))
}

fn path_segments(path: &str) -> Vec<&str> {
    path.split('.').collect()
}

impl ToolDefinition {
    pub fn kind(&self) -> ToolKind {
        match self.operation {
            ToolOperation::Query {
                ..
            } => ToolKind::Query,
            ToolOperation::Transform {
                ..
            } => ToolKind::Transform,
            ToolOperation::Recipe {
                ..
            } => ToolKind::Recipe,
        }
    }

    pub fn effect(&self) -> ToolEffect {
        match self.kind() {
            ToolKind::Query => ToolEffect::Read,
            ToolKind::Transform => ToolEffect::Write,
            ToolKind::Recipe => ToolEffect::Recipe,
        }
    }

    pub fn dataset_id(&self) -> Option<&str> {
        match &self.operation {
            ToolOperation::Query {
                dataset_id, ..
            }
            | ToolOperation::Transform {
                dataset_id, ..
            } => Some(dataset_id),
            ToolOperation::Recipe {
                ..
            } => None,
        }
    }

    pub fn parameter(&self, name: &str) -> Option<&ToolParameter> {
        self.parameters.iter().find(|param| param.name == name)
    }

    /// Validates the tool against the manifest's datasets and tools.
    pub fn validate(&self, manifest: &AppManifest) -> Res<()> {
        validate_identifier(&self.tool_id)?;
        let id = &self.tool_id;
        if id.len() > MAX_TOOL_ID {
            return Err(format!("tool_id must be at most {MAX_TOOL_ID} characters"));
        }
        self.validate_body(manifest)
            .map_err(|e| format!("tool '{id}': {e}"))
    }

    fn validate_body(&self, manifest: &AppManifest) -> Res<()> {
        if self.description.trim().is_empty() {
            return Err("a description is required".into());
        }
        check_text(&self.description, MAX_DESCRIPTION_CHARS, "tool description")?;
        if self.parameters.len() > MAX_TOOL_PARAMETERS {
            return Err(format!(
                "at most {MAX_TOOL_PARAMETERS} parameters are allowed"
            ));
        }
        let mut names = BTreeSet::new();
        for param in &self.parameters {
            param.validate()?;
            if !names.insert(param.name.as_str()) {
                return Err("a parameter is declared twice".into());
            }
        }
        match &self.operation {
            ToolOperation::Query {
                dataset_id,
                query,
            } => self.validate_query(dataset(manifest, dataset_id)?, query),
            ToolOperation::Transform {
                dataset_id,
                mode,
                map,
            } => self.validate_transform(dataset(manifest, dataset_id)?, *mode, map),
            ToolOperation::Recipe {
                recipe_id,
                output_tool,
            } => {
                validate_recipe_id(recipe_id)?;
                if let Some(output) = output_tool {
                    let target = manifest.tool(output).ok_or_else(|| {
                        format!("output_tool '{}' is not declared", shown(output))
                    })?;
                    if target.kind() != ToolKind::Transform {
                        return Err("output_tool must be a transform tool".into());
                    }
                }
                Ok(())
            }
        }
    }

    fn validate_query(&self, def: &DatasetDefinition, query: &DatasetQuery) -> Res<()> {
        if query.cursor.is_some() {
            return Err("a query template cannot hold a cursor".into());
        }
        query.validate_shape(def)?;
        let mut used = BTreeSet::new();
        if let Some(filter) = &query.filter {
            walk_filter(def, filter, &mut |field, role, value, conjunctive| {
                let Some(name) = param_ref(value) else {
                    return check_filter_value(field, role, value);
                };
                let param = self.parameter(name).ok_or_else(|| {
                    format!("filter refers to undeclared parameter '{}'", shown(name))
                })?;
                if !param.required && !conjunctive {
                    return Err(format!(
                        "optional parameter '{name}' must sit in an and-only filter position"
                    ));
                }
                if !parameter_fits(param, field, role) {
                    return Err(format!(
                        "parameter '{name}' does not fit field '{}'",
                        field.name
                    ));
                }
                used.insert(name.to_owned());
                Ok(())
            })?;
        }
        match self
            .parameters
            .iter()
            .find(|param| !used.contains(&param.name))
        {
            Some(unused) => Err(format!(
                "parameter '{}' is not used by the query",
                unused.name
            )),
            None => Ok(()),
        }
    }

    fn validate_transform(
        &self,
        def: &DatasetDefinition,
        mode: TransformMode,
        map: &BTreeMap<String, FieldMapping>,
    ) -> Res<()> {
        if !map.contains_key(&def.primary_key) {
            return Err("map must set the primary key".into());
        }
        if mode == TransformMode::Delete && map.len() != 1 {
            return Err("delete transforms map only the primary key".into());
        }
        for (name, mapping) in map {
            let field = def
                .field(name)
                .ok_or_else(|| format!("map names undeclared field '{}'", shown(name)))?;
            self.validate_mapping(field, mapping)
                .map_err(|e| format!("map '{name}': {e}"))?;
        }
        if mode != TransformMode::Delete {
            if let Some(field) = def
                .fields
                .iter()
                .find(|field| field.required && !map.contains_key(&field.name))
            {
                return Err(format!("required field '{}' is not mapped", field.name));
            }
        }
        let paths: Vec<Vec<&str>> = map
            .values()
            .filter_map(|mapping| mapping.from.as_deref().map(path_segments))
            .collect();
        for a in &paths {
            if paths
                .iter()
                .any(|b| b.len() > a.len() && b[..a.len()] == a[..])
            {
                return Err("one from path cannot lie inside another".into());
            }
        }
        if let Some(unused) = self
            .parameters
            .iter()
            .find(|param| !map.values().any(|m| m.param.as_ref() == Some(&param.name)))
        {
            return Err(format!(
                "parameter '{}' is not used by the map",
                unused.name
            ));
        }
        Ok(())
    }

    fn validate_mapping(&self, field: &DatasetField, mapping: &FieldMapping) -> Res<()> {
        let sources = [
            mapping.from.is_some(),
            mapping.param.is_some(),
            mapping.constant.is_some(),
        ];
        if sources.iter().filter(|source| **source).count() != 1 {
            return Err("exactly one of from, param or const is required".into());
        }
        if let Some(path) = &mapping.from {
            let segments = path_segments(path);
            if segments.len() > MAX_SOURCE_PATH_SEGMENTS
                || segments
                    .iter()
                    .any(|segment| validate_identifier(segment).is_err())
            {
                return Err(format!(
                    "from must be a dotted path of at most {MAX_SOURCE_PATH_SEGMENTS} identifiers"
                ));
            }
        }
        if let Some(name) = &mapping.param {
            let param = self
                .parameter(name)
                .ok_or_else(|| format!("map refers to undeclared parameter '{}'", shown(name)))?;
            if mapping.values.is_none()
                && mapping.scale.is_none()
                && !parameter_fits(param, field, ValueRole::Equality)
            {
                return Err(format!("parameter '{name}' does not fit the field"));
            }
        }
        if let Some(constant) = &mapping.constant {
            if mapping.values.is_some() || mapping.scale.is_some() || mapping.default.is_some() {
                return Err("const takes no values, scale or default".into());
            }
            field.check_value(constant)?;
        }
        if mapping.values.is_some() && mapping.scale.is_some() {
            return Err("values and scale cannot be combined".into());
        }
        if let Some(table) = &mapping.values {
            if table.is_empty() || table.len() > MAX_MAPPING_TABLE {
                return Err(format!("values needs 1..={MAX_MAPPING_TABLE} entries"));
            }
            for (key, value) in table {
                if key.chars().count() > MAX_MAPPING_KEY_CHARS {
                    return Err("a values key is too long".into());
                }
                field.check_value(value)?;
            }
        }
        if let Some(scale) = mapping.scale {
            if !scale.is_finite()
                || scale == 0.0
                || scale.abs() > MAX_SCALE
                || !matches!(
                    field.field_type,
                    FieldType::Integer | FieldType::Number | FieldType::Timestamp
                )
            {
                return Err("scale must be a finite nonzero factor for a numeric field".into());
            }
        }
        if let Some(default) = &mapping.default {
            field.check_value(default)?;
        }
        Ok(())
    }

    /// Checks call arguments against the declared parameters. Null means absent.
    fn check_arguments(&self, args: &mut Map<String, Value>) -> Res<()> {
        args.retain(|_, value| !value.is_null());
        if let Some(unknown) = args.keys().find(|name| self.parameter(name).is_none()) {
            return Err(format!(
                "tool '{}' takes no argument '{}'",
                self.tool_id,
                shown(unknown)
            ));
        }
        for param in &self.parameters {
            match args.get(&param.name) {
                Some(value) => param
                    .as_field()
                    .check_value(value)
                    .map_err(|e| format!("argument '{}' is invalid: {e}", param.name))?,
                None if param.required => {
                    return Err(format!("argument '{}' is required", param.name))
                }
                None => {}
            }
        }
        Ok(())
    }

    /// Binds call arguments into a concrete, validated operation.
    pub fn prepare(&self, manifest: &AppManifest, arguments: &Value) -> Res<PreparedToolCall> {
        let mut args = match arguments {
            Value::Null => Map::new(),
            Value::Object(map) => map.clone(),
            _ => return Err("tool arguments must be an object".into()),
        };
        let tool_id = self.tool_id.clone();
        match &self.operation {
            ToolOperation::Query {
                dataset_id,
                query,
            } => {
                let def = dataset(manifest, dataset_id)?;
                let limit = match args.remove("limit") {
                    None | Some(Value::Null) => None,
                    Some(value) => Some(
                        value
                            .as_u64()
                            .filter(|limit| (1..=MAX_QUERY_LIMIT as u64).contains(limit))
                            .ok_or_else(|| format!("limit must be 1..={MAX_QUERY_LIMIT}"))?
                            as u32,
                    ),
                };
                let cursor = match args.remove("cursor") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(cursor)) => Some(cursor),
                    Some(_) => return Err("cursor must be a string".into()),
                };
                self.check_arguments(&mut args)?;
                let mut bound = query.clone();
                bound.filter = match &query.filter {
                    Some(filter) => bind_filter(filter, &args)?,
                    None => None,
                };
                if limit.is_some() {
                    bound.limit = limit;
                }
                bound.cursor = cursor;
                bound.validate(def)?;
                Ok(PreparedToolCall::Query {
                    tool_id,
                    dataset_id: dataset_id.clone(),
                    query: bound,
                })
            }
            ToolOperation::Transform {
                dataset_id,
                mode,
                map,
            } => {
                let def = dataset(manifest, dataset_id)?;
                let expected_revision = args
                    .remove("expected_revision")
                    .and_then(|value| value.as_u64())
                    .ok_or("expected_revision, the current dataset revision, is required")?;
                let rows = match args.remove("rows") {
                    Some(Value::Array(rows)) => rows,
                    _ => return Err("rows must be an array of objects".into()),
                };
                self.check_arguments(&mut args)?;
                if rows.len() > MAX_MUTATION_ROWS
                    || (rows.is_empty() && *mode != TransformMode::Replace)
                {
                    return Err(format!("rows must hold 1..={MAX_MUTATION_ROWS} objects"));
                }
                let mut ops = Vec::with_capacity(rows.len() + 1);
                if *mode == TransformMode::Replace {
                    ops.push(MutationOp::Clear);
                }
                for (index, input) in rows.iter().enumerate() {
                    let op = map_input(def, *mode, map, input, &args)
                        .map_err(|e| format!("rows[{index}]: {e}"))?;
                    ops.push(op);
                }
                Ok(PreparedToolCall::Transform {
                    tool_id,
                    dataset_id: dataset_id.clone(),
                    mutation: DatasetMutation {
                        expected_revision,
                        ops,
                    },
                })
            }
            ToolOperation::Recipe {
                recipe_id,
                output_tool,
            } => {
                self.check_arguments(&mut args)?;
                Ok(PreparedToolCall::Recipe(RecipeRequest {
                    tool_id,
                    recipe_id: recipe_id.clone(),
                    arguments: args,
                    output_tool: output_tool.clone(),
                }))
            }
        }
    }

    /// JSON Schema of the call arguments.
    pub fn input_schema(&self, manifest: &AppManifest) -> Value {
        let mut properties = Map::new();
        let mut required = Vec::new();
        for param in &self.parameters {
            properties.insert(param.name.clone(), field_schema(&param.as_field()));
            if param.required {
                required.push(param.name.clone());
            }
        }
        match &self.operation {
            ToolOperation::Query {
                ..
            } => {
                properties.insert(
                    "limit".into(),
                    json!({"type": "integer", "minimum": 1, "maximum": MAX_QUERY_LIMIT,
                        "description": "Rows per page"}),
                );
                properties.insert(
                    "cursor".into(),
                    json!({"type": "string", "description": "next_cursor of the previous page"}),
                );
            }
            ToolOperation::Transform {
                dataset_id,
                map,
                ..
            } => {
                properties.insert(
                    "expected_revision".into(),
                    json!({"type": "integer", "minimum": 0,
                        "description": "Current dataset revision; the write fails if it changed"}),
                );
                let items = manifest
                    .dataset(dataset_id)
                    .map(|def| row_input_schema(def, map))
                    .unwrap_or_else(|| json!({"type": "object"}));
                properties.insert(
                    "rows".into(),
                    json!({"type": "array", "maxItems": MAX_MUTATION_ROWS, "items": items}),
                );
                required.extend(["expected_revision".to_owned(), "rows".to_owned()]);
            }
            ToolOperation::Recipe {
                ..
            } => {}
        }
        json!({
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false,
        })
    }

    pub fn descriptor(&self, manifest: &AppManifest) -> ToolDescriptor {
        let (recipe_id, output_tool) = match &self.operation {
            ToolOperation::Recipe {
                recipe_id,
                output_tool,
            } => (Some(recipe_id.clone()), output_tool.clone()),
            _ => (None, None),
        };
        ToolDescriptor {
            tool_id: self.tool_id.clone(),
            description: self.description.clone(),
            kind: self.kind(),
            effect: self.effect(),
            dataset_id: self.dataset_id().map(str::to_owned),
            recipe_id,
            output_tool,
            input_schema: self.input_schema(manifest),
        }
    }
}

fn misplaced() -> String {
    "optional parameter outside an and-only filter position".into()
}

/// Substitutes arguments for parameter references. A comparison whose optional parameter
/// is absent is dropped; validation keeps such comparisons in and-only positions.
fn bind_filter(filter: &Filter, args: &Map<String, Value>) -> Res<Option<Filter>> {
    let bind = |value: &Value| match param_ref(value) {
        Some(name) => args.get(name).cloned(),
        None => Some(value.clone()),
    };
    let leaf = |field: &String, value: &Value, make: fn(String, Value) -> Filter| {
        bind(value).map(|value| make(field.clone(), value))
    };
    Ok(match filter {
        Filter::And {
            filters,
        } => {
            let mut kept = Vec::new();
            for child in filters {
                kept.extend(bind_filter(child, args)?);
            }
            (!kept.is_empty()).then_some(Filter::And {
                filters: kept,
            })
        }
        Filter::Or {
            filters,
        } => Some(Filter::Or {
            filters: filters
                .iter()
                .map(|child| bind_filter(child, args)?.ok_or_else(misplaced))
                .collect::<Res<_>>()?,
        }),
        Filter::Not {
            filter,
        } => Some(Filter::Not {
            filter: Box::new(bind_filter(filter, args)?.ok_or_else(misplaced)?),
        }),
        Filter::Eq {
            field,
            value,
        } => leaf(field, value, |field, value| Filter::Eq {
            field,
            value,
        }),
        Filter::Ne {
            field,
            value,
        } => leaf(field, value, |field, value| Filter::Ne {
            field,
            value,
        }),
        Filter::Lt {
            field,
            value,
        } => leaf(field, value, |field, value| Filter::Lt {
            field,
            value,
        }),
        Filter::Lte {
            field,
            value,
        } => leaf(field, value, |field, value| Filter::Lte {
            field,
            value,
        }),
        Filter::Gt {
            field,
            value,
        } => leaf(field, value, |field, value| Filter::Gt {
            field,
            value,
        }),
        Filter::Gte {
            field,
            value,
        } => leaf(field, value, |field, value| Filter::Gte {
            field,
            value,
        }),
        Filter::Contains {
            field,
            value,
            case_sensitive,
        } => bind(value).map(|value| Filter::Contains {
            field: field.clone(),
            value,
            case_sensitive: *case_sensitive,
        }),
        Filter::StartsWith {
            field,
            value,
            case_sensitive,
        } => bind(value).map(|value| Filter::StartsWith {
            field: field.clone(),
            value,
            case_sensitive: *case_sensitive,
        }),
        Filter::In {
            ..
        }
        | Filter::Exists {
            ..
        } => Some(filter.clone()),
    })
}

fn lookup<'a>(input: &'a Map<String, Value>, path: &str) -> Option<&'a Value> {
    let mut segments = path.split('.');
    let mut value = input.get(segments.next()?)?;
    for segment in segments {
        value = value.as_object()?.get(segment)?;
    }
    Some(value)
}

fn table_key(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Bool(flag) => Some(flag.to_string()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn scaled(value: &Value, scale: f64, field: &DatasetField) -> Res<Value> {
    let number = value
        .as_f64()
        .filter(|_| value.is_number())
        .ok_or_else(|| format!("field '{}' scales only numbers", field.name))?
        * scale;
    if field.field_type == FieldType::Number {
        return serde_json::Number::from_f64(number)
            .map(Value::Number)
            .ok_or_else(|| format!("field '{}' scaled out of range", field.name));
    }
    let rounded = number.round();
    if !rounded.is_finite() || rounded.abs() > MAX_EXACT_INTEGER {
        return Err(format!("field '{}' scaled out of range", field.name));
    }
    Ok((rounded as i64).into())
}

/// Maps one input row through the transform into a validated mutation operation.
fn map_input(
    def: &DatasetDefinition,
    mode: TransformMode,
    map: &BTreeMap<String, FieldMapping>,
    input: &Value,
    args: &Map<String, Value>,
) -> Res<MutationOp> {
    let input = input.as_object().ok_or("each row must be an object")?;
    let mut row = Map::new();
    for (name, mapping) in map {
        let field = def
            .field(name)
            .ok_or_else(|| format!("field '{name}' is not declared"))?;
        let source = if let Some(path) = &mapping.from {
            lookup(input, path)
        } else if let Some(param) = &mapping.param {
            args.get(param)
        } else {
            mapping.constant.as_ref()
        };
        let value = match (source.filter(|value| !value.is_null()), &mapping.values) {
            (None, _) => mapping.default.clone(),
            (Some(value), Some(table)) => {
                let key = table_key(value).ok_or_else(|| {
                    format!("field '{name}' translates only strings, booleans or numbers")
                })?;
                Some(
                    table
                        .get(&key)
                        .or(mapping.default.as_ref())
                        .cloned()
                        .ok_or_else(|| {
                            format!("field '{name}' has no translation for its value")
                        })?,
                )
            }
            (Some(value), None) => Some(match mapping.scale {
                Some(scale) => scaled(value, scale, field)?,
                None => value.clone(),
            }),
        };
        if let Some(value) = value {
            row.insert(name.clone(), value);
        }
    }
    if mode == TransformMode::Delete {
        let key = row
            .remove(&def.primary_key)
            .ok_or("the primary key is missing")?;
        def.row_key(&key)?;
        return Ok(MutationOp::Delete {
            key,
            expected_row_revision: None,
        });
    }
    def.normalize_row(&row)?;
    Ok(MutationOp::Upsert {
        row,
        expected_row_revision: None,
    })
}

/// A field as JSON Schema, for tool inputs.
pub fn field_schema(field: &DatasetField) -> Value {
    let mut schema = match field.field_type {
        FieldType::String => json!({"type": "string", "maxLength": field.string_limit()}),
        FieldType::Enum => json!({"type": "string", "enum": field.values}),
        FieldType::Integer => json!({"type": "integer"}),
        FieldType::Timestamp => json!({"type": "integer", "minimum": 0}),
        FieldType::Number => json!({"type": "number"}),
        FieldType::Boolean => json!({"type": "boolean"}),
        FieldType::Json => json!({}),
    };
    let bound = |bound: f64| match field.field_type {
        FieldType::Number => json!(bound),
        _ => json!(bound as i64),
    };
    if let Some(min) = field.min {
        schema["minimum"] = bound(min);
    }
    if let Some(max) = field.max {
        schema["maximum"] = bound(max);
    }
    let mut description = field.description.clone();
    if field.field_type == FieldType::Timestamp {
        description = format!("{description} (Unix epoch milliseconds)")
            .trim()
            .to_owned();
    }
    if !description.is_empty() {
        schema["description"] = description.into();
    }
    schema
}

fn insert_path(root: &mut Value, path: &str, leaf: Value, required: bool) {
    let segments = path_segments(path);
    let mut leaf = Some(leaf);
    let mut node = root;
    for (index, segment) in segments.iter().enumerate() {
        let Some(object) = node.as_object_mut() else {
            return;
        };
        if required {
            if let Value::Array(list) = object
                .entry("required")
                .or_insert_with(|| Value::Array(Vec::new()))
            {
                if !list.iter().any(|name| name.as_str() == Some(*segment)) {
                    list.push((*segment).into());
                }
            }
        }
        let Some(properties) = object
            .entry("properties")
            .or_insert_with(|| json!({}))
            .as_object_mut()
        else {
            return;
        };
        if index + 1 == segments.len() {
            if let Some(leaf) = leaf.take() {
                properties.entry(segment.to_string()).or_insert(leaf);
            }
            return;
        }
        node = properties
            .entry(segment.to_string())
            .or_insert_with(|| json!({"type": "object", "properties": {}}));
    }
}

/// JSON Schema of one transform input row: the `from` paths with their field types.
/// Unmapped input keys are allowed and ignored.
fn row_input_schema(def: &DatasetDefinition, map: &BTreeMap<String, FieldMapping>) -> Value {
    let mut root = json!({"type": "object", "properties": {}});
    for (name, mapping) in map {
        let (Some(path), Some(field)) = (&mapping.from, def.field(name)) else {
            continue;
        };
        let leaf = match (&mapping.values, mapping.scale) {
            (Some(table), _) => json!({"enum": table.keys().collect::<Vec<_>>()}),
            (None, Some(scale)) => json!({"type": "number",
                "description": format!("Multiplied by {scale} into {name}")}),
            (None, None) => field_schema(field),
        };
        let required = (field.required || *name == def.primary_key) && mapping.default.is_none();
        insert_path(&mut root, path, leaf, required);
    }
    root
}

/// A recipe call: a proposal the host must confirm natively before running the registered
/// recipe. Nothing has run when this is returned.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecipeRequest {
    pub tool_id: String,
    pub recipe_id: String,
    pub arguments: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tool: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PreparedToolCall {
    Query {
        tool_id: String,
        dataset_id: String,
        query: DatasetQuery,
    },
    Transform {
        tool_id: String,
        dataset_id: String,
        mutation: DatasetMutation,
    },
    Recipe(RecipeRequest),
}

/// The reply to a tool call, tagged by `kind`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolCallResult {
    QueryResult(QueryResult),
    MutationResult(MutationOutcome),
    RecipeRequest(RecipeRequest),
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ToolDescriptor {
    pub tool_id: String,
    pub description: String,
    pub kind: ToolKind,
    pub effect: ToolEffect,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dataset_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recipe_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tool: Option<String>,
    pub input_schema: Value,
}

/// The `describe` reply: declared datasets and tools with their argument schemas.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CapabilityDescription {
    pub datasets: Vec<DatasetDefinition>,
    pub tools: Vec<ToolDescriptor>,
}

impl AppManifest {
    pub fn dataset(&self, dataset_id: &str) -> Option<&DatasetDefinition> {
        self.datasets
            .iter()
            .find(|dataset| dataset.dataset_id == dataset_id)
    }

    pub fn tool(&self, tool_id: &str) -> Option<&ToolDefinition> {
        self.tools.iter().find(|tool| tool.tool_id == tool_id)
    }

    pub fn prepare_tool_call(&self, tool_id: &str, arguments: &Value) -> Res<PreparedToolCall> {
        self.tool(tool_id)
            .ok_or_else(|| format!("app declares no tool '{}'", shown(tool_id)))?
            .prepare(self, arguments)
    }

    pub fn describe_capabilities(&self) -> CapabilityDescription {
        CapabilityDescription {
            datasets: self.datasets.clone(),
            tools: self
                .tools
                .iter()
                .map(|tool| tool.descriptor(self))
                .collect(),
        }
    }
}

/// A validated capability request from an app view. Scope, view identity and authority
/// are the command layer's; this only parses and validates against the manifest.
#[derive(Debug, Clone, PartialEq)]
pub enum CapabilityRequest {
    Query {
        dataset_id: String,
        query: DatasetQuery,
    },
    Mutate {
        dataset_id: String,
        mutation: DatasetMutation,
    },
    Call(PreparedToolCall),
    Describe,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpsertParams {
    expected_revision: u64,
    rows: Vec<Map<String, Value>>,
    #[serde(default)]
    merge: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteParams {
    expected_revision: u64,
    #[serde(default)]
    keys: Option<Vec<Value>>,
    #[serde(default)]
    filter: Option<Filter>,
    #[serde(default)]
    all: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CallParams {
    tool: String,
    #[serde(default)]
    arguments: Value,
}

fn take_dataset<'a>(
    manifest: &'a AppManifest,
    params: &mut Map<String, Value>,
) -> Res<&'a DatasetDefinition> {
    match params.remove("dataset") {
        Some(Value::String(id)) => dataset(manifest, &id),
        _ => Err("params.dataset must name a declared dataset".into()),
    }
}

fn parse<T: for<'de> Deserialize<'de>>(params: Map<String, Value>, what: &str) -> Res<T> {
    serde_json::from_value(Value::Object(params)).map_err(|e| format!("invalid {what} params: {e}"))
}

/// Parses `params` of a capability `op`: query, upsert, delete, call or describe.
pub fn parse_capability(
    manifest: &AppManifest,
    op: &str,
    params: &Value,
) -> Res<CapabilityRequest> {
    let mut params = match params {
        Value::Null => Map::new(),
        Value::Object(map) => map.clone(),
        _ => return Err("capability params must be an object".into()),
    };
    match op {
        "describe" => {
            if !params.is_empty() {
                return Err("describe takes no params".into());
            }
            Ok(CapabilityRequest::Describe)
        }
        "query" => {
            let def = take_dataset(manifest, &mut params)?;
            let query: DatasetQuery = parse(params, "query")?;
            query.validate(def)?;
            Ok(CapabilityRequest::Query {
                dataset_id: def.dataset_id.clone(),
                query,
            })
        }
        "upsert" => {
            let def = take_dataset(manifest, &mut params)?;
            let upsert: UpsertParams = parse(params, "upsert")?;
            if upsert.rows.is_empty() || upsert.rows.len() > MAX_MUTATION_ROWS {
                return Err(format!("rows must hold 1..={MAX_MUTATION_ROWS} rows"));
            }
            let ops = upsert
                .rows
                .into_iter()
                .map(|row| {
                    if upsert.merge {
                        MutationOp::Merge {
                            row,
                            expected_row_revision: None,
                        }
                    } else {
                        MutationOp::Upsert {
                            row,
                            expected_row_revision: None,
                        }
                    }
                })
                .collect();
            Ok(CapabilityRequest::Mutate {
                dataset_id: def.dataset_id.clone(),
                mutation: DatasetMutation {
                    expected_revision: upsert.expected_revision,
                    ops,
                },
            })
        }
        "delete" => {
            let def = take_dataset(manifest, &mut params)?;
            let delete: DeleteParams = parse(params, "delete")?;
            let ops = match (delete.keys, delete.filter, delete.all) {
                (Some(keys), None, false) => {
                    if keys.is_empty() || keys.len() > MAX_MUTATION_ROWS {
                        return Err(format!("keys must hold 1..={MAX_MUTATION_ROWS} keys"));
                    }
                    keys.into_iter()
                        .map(|key| MutationOp::Delete {
                            key,
                            expected_row_revision: None,
                        })
                        .collect()
                }
                (None, Some(filter), false) => {
                    validate_filter(def, &filter)?;
                    vec![MutationOp::DeleteWhere {
                        filter,
                    }]
                }
                (None, None, true) => vec![MutationOp::Clear],
                _ => return Err("delete takes exactly one of keys, filter or all: true".into()),
            };
            Ok(CapabilityRequest::Mutate {
                dataset_id: def.dataset_id.clone(),
                mutation: DatasetMutation {
                    expected_revision: delete.expected_revision,
                    ops,
                },
            })
        }
        "call" => {
            let call: CallParams = parse(params, "call")?;
            Ok(CapabilityRequest::Call(
                manifest.prepare_tool_call(&call.tool, &call.arguments)?,
            ))
        }
        _ => Err("unsupported capability operation".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::datasets::{apply_mutation, DatasetDocument};
    use crate::{run_query, test_explorer_manifest, TEST_EXPLORER_RECIPE_ID};
    use serde_json::json;
    use uuid::Uuid;

    fn explorer() -> AppManifest {
        test_explorer_manifest(Uuid::new_v4(), "Test Explorer").unwrap()
    }

    fn with_tool(tool: Value) -> Result<(), String> {
        let mut manifest = serde_json::to_value(explorer()).unwrap();
        manifest["tools"].as_array_mut().unwrap().push(tool);
        serde_json::from_value::<AppManifest>(manifest)
            .map_err(|e| e.to_string())?
            .validate()
    }

    fn query_tool(parameters: Value, filter: Value) -> Value {
        json!({"tool_id": "probe", "description": "probe", "parameters": parameters,
            "operation": {"type": "query", "dataset_id": "tests", "query": {"filter": filter}}})
    }

    fn record(
        manifest: &AppManifest,
        doc: &DatasetDocument,
        tool: &str,
        rows: Value,
    ) -> DatasetDocument {
        let call = manifest
            .prepare_tool_call(
                tool,
                &json!({"expected_revision": doc.revision, "rows": rows}),
            )
            .unwrap();
        let PreparedToolCall::Transform {
            mutation,
            dataset_id,
            ..
        } = call
        else {
            panic!("not a transform");
        };
        apply_mutation(manifest.dataset(&dataset_id).unwrap(), doc, &mutation)
            .unwrap()
            .0
            .unwrap()
    }

    fn call_query(
        manifest: &AppManifest,
        doc: &DatasetDocument,
        tool: &str,
        args: Value,
    ) -> QueryResult {
        let PreparedToolCall::Query {
            dataset_id,
            query,
            ..
        } = manifest.prepare_tool_call(tool, &args).unwrap()
        else {
            panic!("not a query");
        };
        run_query(manifest.dataset(&dataset_id).unwrap(), doc, &query).unwrap()
    }

    #[test]
    fn manifests_without_datasets_or_tools_serialize_as_before() {
        let json = json!({"schema_version": 1, "app_id": Uuid::new_v4(), "name": "Old",
            "description": "", "icon": null, "entrypoint": "ui/index.html",
            "sources": [], "actions": [], "permissions": []});
        let manifest: AppManifest = serde_json::from_value(json.clone()).unwrap();
        manifest.validate().unwrap();
        assert!(manifest.datasets.is_empty() && manifest.tools.is_empty());
        assert_eq!(serde_json::to_value(&manifest).unwrap(), json);
    }

    #[test]
    fn test_explorer_records_queries_and_summarizes_results() {
        let manifest = explorer();
        let round_trip: AppManifest =
            serde_json::from_value(serde_json::to_value(&manifest).unwrap()).unwrap();
        round_trip.validate().unwrap();

        let doc = record(
            &manifest,
            &DatasetDocument::default(),
            "record_results",
            json!([
                {"id": "core::parse", "suite": "core", "name": "parse", "status": "pass", "duration_ms": 12},
                {"id": "core::lex", "suite": "core", "name": "lex", "status": "fail",
                    "duration_ms": 340, "message": "expected token", "file": "src/lex.rs", "line": 7},
                {"id": "net::fetch", "suite": "net", "name": "fetch", "status": "ignored"}
            ]),
        );
        assert_eq!(doc.revision, 1);

        let failing = call_query(&manifest, &doc, "list_tests", json!({"status": "failed"}));
        assert_eq!(failing.rows.len(), 1);
        assert_eq!(failing.rows[0]["message"], "expected token");
        let everything = call_query(&manifest, &doc, "list_tests", json!({}));
        let order: Vec<&str> = everything
            .rows
            .iter()
            .map(|r| r["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            order,
            ["core::lex", "core::parse", "net::fetch"],
            "failures first"
        );
        let searched = call_query(
            &manifest,
            &doc,
            "list_tests",
            json!({"search": "FET", "suite": "net"}),
        );
        assert_eq!(searched.total, 1);

        let summary = call_query(&manifest, &doc, "test_summary", json!({"suite": "core"}));
        assert_eq!(
            Value::Array(summary.rows.into_iter().map(Value::Object).collect()),
            json!([
                {"status": "failed", "tests": 1, "total_duration_ms": 340, "slowest_ms": 340},
                {"status": "passed", "tests": 1, "total_duration_ms": 12, "slowest_ms": 12}
            ])
        );
        let slowest = call_query(&manifest, &doc, "slowest_tests", json!({"limit": 1}));
        assert_eq!(slowest.rows[0]["id"], "core::lex");
        assert!(
            slowest.rows[0].get("message").is_none(),
            "projection applies"
        );
        assert!(slowest.next_cursor.is_some());

        let replaced = record(
            &manifest,
            &doc,
            "replace_results",
            json!([{"id": "core::parse", "suite": "core", "name": "parse", "status": "ok", "duration_ms": 12}]),
        );
        assert_eq!(replaced.rows.keys().collect::<Vec<_>>(), ["core::parse"]);
        assert_eq!(
            replaced.rows["core::parse"].revision, 1,
            "unchanged row kept its revision"
        );
    }

    #[test]
    fn tool_arguments_are_typed_and_closed() {
        let manifest = explorer();
        for (tool, args) in [
            ("list_tests", json!({"status": "flaky"})),
            ("list_tests", json!({"unknown": 1})),
            ("list_tests", json!({"limit": 0})),
            ("list_tests", json!({"cursor": 5})),
            ("list_tests", json!({"expected_revision": 1})),
            ("list_tests", json!([1])),
            ("record_results", json!({"rows": []})),
            (
                "record_results",
                json!({"expected_revision": 0, "rows": []}),
            ),
            (
                "record_results",
                json!({"expected_revision": 0, "rows": [1]}),
            ),
            (
                "record_results",
                json!({"expected_revision": 0, "reported_at": "now",
                "rows": [{"id": "a", "name": "a", "status": "pass"}]}),
            ),
            ("run_tests", json!({"target": "all"})),
            ("missing_tool", json!({})),
        ] {
            assert!(
                manifest.prepare_tool_call(tool, &args).is_err(),
                "{tool} {args}"
            );
        }
        let untranslated = manifest
            .prepare_tool_call(
                "record_results",
                &json!({"expected_revision": 0,
                    "rows": [{"id": "a", "name": "a", "status": "pass"}, {"id": "b", "name": "b", "status": "weird"}]}),
            )
            .unwrap_err();
        assert!(untranslated.starts_with("rows[1]:"), "{untranslated}");
        let missing_name = manifest
            .prepare_tool_call(
                "record_results",
                &json!({"expected_revision": 0, "rows": [{"id": "a", "status": "pass"}]}),
            )
            .unwrap_err();
        assert!(missing_name.contains("'name'"), "{missing_name}");
    }

    #[test]
    fn transforms_map_params_and_scale_and_replace_first_clears() {
        let manifest = explorer();
        let PreparedToolCall::Transform {
            mutation, ..
        } = manifest
            .prepare_tool_call(
                "replace_results",
                &json!({"expected_revision": 4, "reported_at": 1700000000000_i64,
                    "rows": [{"id": "a", "name": "a", "status": "success", "extra": "ignored"}]}),
            )
            .unwrap()
        else {
            panic!("not a transform");
        };
        assert_eq!(mutation.expected_revision, 4);
        assert_eq!(mutation.ops[0], MutationOp::Clear);
        let MutationOp::Upsert {
            row, ..
        } = &mutation.ops[1]
        else {
            panic!("expected upsert");
        };
        assert_eq!(
            Value::Object(row.clone()),
            json!({"id": "a", "name": "a", "status": "passed", "updated_at": 1700000000000_i64})
        );

        let mut manifest = serde_json::to_value(explorer()).unwrap();
        manifest["tools"].as_array_mut().unwrap().push(json!({
            "tool_id": "ingest_seconds", "description": "seconds",
            "operation": {"type": "transform", "dataset_id": "tests", "mode": "upsert", "map": {
                "id": {"from": "case.id"}, "name": {"from": "case.name"},
                "status": {"from": "ok", "values": {"true": "passed", "false": "failed"}},
                "duration_ms": {"from": "time", "scale": 1000}
            }}
        }));
        let manifest: AppManifest = serde_json::from_value(manifest).unwrap();
        manifest.validate().unwrap();
        let PreparedToolCall::Transform {
            mutation, ..
        } = manifest
            .prepare_tool_call(
                "ingest_seconds",
                &json!({"expected_revision": 0,
                    "rows": [{"case": {"id": "x", "name": "x"}, "ok": false, "time": 1.5}]}),
            )
            .unwrap()
        else {
            panic!("not a transform");
        };
        assert_eq!(
            mutation.ops,
            [MutationOp::Upsert {
                row: json!({"id": "x", "name": "x", "status": "failed", "duration_ms": 1500})
                    .as_object()
                    .unwrap()
                    .clone(),
                expected_row_revision: None,
            }]
        );
        let schema = manifest
            .tool("ingest_seconds")
            .unwrap()
            .input_schema(&manifest);
        assert_eq!(
            schema["properties"]["rows"]["items"]["properties"]["case"]["required"],
            json!(["id", "name"])
        );
        assert_eq!(schema["required"], json!(["expected_revision", "rows"]));
    }

    #[test]
    fn recipe_calls_are_proposals_with_fixed_ids() {
        let manifest = explorer();
        let call = manifest
            .prepare_tool_call("run_tests", &Value::Null)
            .unwrap();
        let PreparedToolCall::Recipe(request) = call else {
            panic!("not a recipe");
        };
        assert_eq!(request.recipe_id, TEST_EXPLORER_RECIPE_ID);
        assert!(request.arguments.is_empty());
        assert_eq!(
            serde_json::to_value(ToolCallResult::RecipeRequest(request.clone())).unwrap(),
            json!({"kind": "recipe_request", "tool_id": "run_tests", "recipe_id": "tests.run",
                "arguments": {}, "output_tool": "record_results"})
        );
        let round: ToolCallResult = serde_json::from_value(
            serde_json::to_value(ToolCallResult::RecipeRequest(request.clone())).unwrap(),
        )
        .unwrap();
        assert_eq!(round, ToolCallResult::RecipeRequest(request));
        let described = serde_json::to_value(manifest.describe_capabilities()).unwrap();
        let run = described["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["tool_id"] == "run_tests")
            .unwrap();
        assert_eq!(run["effect"], "recipe");
        assert_eq!(run["input_schema"]["properties"], json!({}));
        assert_eq!(run["input_schema"]["additionalProperties"], false);
    }

    #[test]
    fn tool_declarations_are_validated_against_datasets_and_parameters() {
        let status = json!([{"name": "status", "type": "enum", "values": ["passed"]}]);
        let eq_status = json!({"op": "eq", "field": "status", "value": {"param": "status"}});
        with_tool(query_tool(status.clone(), eq_status.clone())).unwrap();
        for (tool, why) in [
            (
                query_tool(
                    status.clone(),
                    json!({"op": "or", "filters": [eq_status.clone()]}),
                ),
                "optional param under or",
            ),
            (
                query_tool(
                    status.clone(),
                    json!({"op": "not", "filter": eq_status.clone()}),
                ),
                "optional param under not",
            ),
            (query_tool(json!([]), eq_status.clone()), "undeclared param"),
            (
                query_tool(status.clone(), json!({"op": "exists", "field": "status"})),
                "unused param",
            ),
            (
                query_tool(
                    json!([{"name": "status", "type": "enum", "values": ["green"]}]),
                    eq_status.clone(),
                ),
                "enum outside field values",
            ),
            (
                query_tool(
                    json!([{"name": "n", "type": "integer"}]),
                    json!({"op": "eq", "field": "name", "value": {"param": "n"}}),
                ),
                "integer param on string field",
            ),
            (
                query_tool(
                    json!([{"name": "limit", "type": "integer"}]),
                    json!({"op": "eq", "field": "line", "value": {"param": "limit"}}),
                ),
                "reserved name",
            ),
            (
                json!({"tool_id": "probe", "description": "", "operation": {"type": "query", "dataset_id": "tests"}}),
                "empty description",
            ),
            (
                json!({"tool_id": "probe", "description": "x", "operation": {"type": "query", "dataset_id": "nope"}}),
                "unknown dataset",
            ),
            (
                json!({"tool_id": "list_tests", "description": "x", "operation": {"type": "query", "dataset_id": "tests"}}),
                "duplicate id",
            ),
            (
                json!({"tool_id": "probe", "description": "x", "operation": {"type": "query", "dataset_id": "tests",
                "query": {"cursor": "abc"}}}),
                "template cursor",
            ),
            (
                json!({"tool_id": "probe", "description": "x", "operation": {"type": "transform", "dataset_id": "tests",
                "mode": "upsert", "map": {"id": {"from": "id"}, "status": {"const": "passed"}}}}),
                "required name unmapped",
            ),
            (
                json!({"tool_id": "probe", "description": "x", "operation": {"type": "transform", "dataset_id": "tests",
                "mode": "delete", "map": {"id": {"from": "id"}, "name": {"from": "name"}}}}),
                "delete maps more than key",
            ),
            (
                json!({"tool_id": "probe", "description": "x", "operation": {"type": "transform", "dataset_id": "tests",
                "mode": "upsert", "map": {"id": {"from": "id", "const": "x"}, "name": {"from": "id"}, "status": {"const": "passed"}}}}),
                "two sources",
            ),
            (
                json!({"tool_id": "probe", "description": "x", "operation": {"type": "transform", "dataset_id": "tests",
                "mode": "upsert", "map": {"id": {"from": "a"}, "name": {"from": "a.b"}, "status": {"const": "passed"}}}}),
                "nested path overlap",
            ),
            (
                json!({"tool_id": "probe", "description": "x", "operation": {"type": "transform", "dataset_id": "tests",
                "mode": "upsert", "map": {"id": {"from": "id"}, "name": {"from": "id"}, "status": {"const": "green"}}}}),
                "const outside enum",
            ),
            (
                json!({"tool_id": "probe", "description": "x", "operation": {"type": "recipe", "recipe_id": "Tests.Run"}}),
                "recipe id case",
            ),
            (
                json!({"tool_id": "probe", "description": "x", "operation": {"type": "recipe", "recipe_id": "rm -rf"}}),
                "recipe id command",
            ),
            (
                json!({"tool_id": "probe", "description": "x", "operation": {"type": "recipe", "recipe_id": "tests.run",
                "output_tool": "list_tests"}}),
                "output tool not a transform",
            ),
            (
                json!({"tool_id": "probe", "description": "x", "operation": {"type": "shell", "command": "ls"}}),
                "unknown operation",
            ),
        ] {
            assert!(with_tool(tool).is_err(), "{why} accepted");
        }
    }

    #[test]
    fn capability_requests_parse_into_validated_operations() {
        let manifest = explorer();
        let parse = |op: &str, params: Value| parse_capability(&manifest, op, &params);
        assert_eq!(
            parse("describe", Value::Null).unwrap(),
            CapabilityRequest::Describe
        );
        assert!(parse("describe", json!({"x": 1})).is_err());
        assert!(parse("resource", json!({"resource": "x"})).is_err());
        assert!(
            parse("query", json!({"filter": null})).is_err(),
            "dataset required"
        );
        assert!(parse("query", json!({"dataset": "tests", "limit": 0})).is_err());
        assert!(parse("query", json!({"dataset": "tests", "unknown": 0})).is_err());
        assert!(
            parse("upsert", json!({"dataset": "tests", "rows": [{}]})).is_err(),
            "revision required"
        );
        assert!(parse(
            "delete",
            json!({"dataset": "tests", "expected_revision": 0})
        )
        .is_err());
        assert!(parse(
            "delete",
            json!({"dataset": "tests", "expected_revision": 0, "all": true, "keys": ["a"]})
        )
        .is_err());

        let CapabilityRequest::Mutate {
            mutation, ..
        } = parse(
            "upsert",
            json!({"dataset": "tests", "expected_revision": 0,
                "rows": [{"id": "a", "name": "a", "status": "failed"}]}),
        )
        .unwrap()
        else {
            panic!("not a mutation");
        };
        let def = manifest.dataset("tests").unwrap();
        let (doc, _) = apply_mutation(def, &DatasetDocument::default(), &mutation).unwrap();
        let doc = doc.unwrap();
        let CapabilityRequest::Mutate {
            mutation, ..
        } = parse(
            "upsert",
            json!({"dataset": "tests", "expected_revision": 1, "merge": true,
                "rows": [{"id": "a", "status": "passed"}]}),
        )
        .unwrap()
        else {
            panic!("not a mutation");
        };
        let (doc, outcome) = apply_mutation(def, &doc, &mutation).unwrap();
        assert_eq!(outcome.updated, 1);
        let doc = doc.unwrap();
        let CapabilityRequest::Query { query, .. } = parse(
            "query",
            json!({"dataset": "tests", "filter": {"op": "eq", "field": "status", "value": "passed"}}),
        )
        .unwrap() else {
            panic!("not a query");
        };
        let result = run_query(def, &doc, &query).unwrap();
        assert_eq!(result.rows[0]["name"], "a", "merge kept the name");
        let CapabilityRequest::Mutate {
            mutation, ..
        } = parse(
            "delete",
            json!({"dataset": "tests", "expected_revision": 2,
                "filter": {"op": "eq", "field": "status", "value": "passed"}}),
        )
        .unwrap()
        else {
            panic!("not a mutation");
        };
        let (doc, outcome) = apply_mutation(def, &doc, &mutation).unwrap();
        assert_eq!((outcome.deleted, doc.unwrap().rows.len()), (1, 0));
        assert!(matches!(
            parse("call", json!({"tool": "run_tests"})).unwrap(),
            CapabilityRequest::Call(PreparedToolCall::Recipe(_))
        ));
    }
}
