//! Bounded dataset queries: filter, sort, project, aggregate and keyset pages.
//!
//! Queries are declarative and validated against the dataset definition before they run.
//! They read only rows that conform to the current definition and never execute app code.

use crate::datasets::{
    shown, validate_field_name, DatasetDefinition, DatasetDocument, DatasetField, FieldType,
    StoredRow,
};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

type Res<T> = Result<T, String>;

pub const DEFAULT_QUERY_LIMIT: u32 = 50;
pub const MAX_QUERY_LIMIT: u32 = 500;
/// Encoded rows one page may return; a page stops early, with a cursor, past this.
pub const MAX_RESULT_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_SORT_FIELDS: usize = 4;
pub const MAX_GROUP_BY: usize = 4;
pub const MAX_METRICS: usize = 8;
const MAX_FILTER_DEPTH: usize = 8;
const MAX_FILTER_NODES: usize = 64;
const MAX_FILTER_CHILDREN: usize = 32;
const MAX_IN_VALUES: usize = 256;
const MAX_FILTER_TEXT: usize = 4096;
const MAX_CURSOR_CHARS: usize = 8192;
/// Output key carrying a row's revision, usable as `expected_row_revision`. Field names
/// cannot start with '_'.
pub const ROW_REVISION_KEY: &str = "_revision";

/// A row predicate. Comparisons with a missing field are false, except `ne`, which is
/// exactly `not eq`. Text matching is case-insensitive unless `case_sensitive` is set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Filter {
    And {
        filters: Vec<Filter>,
    },
    Or {
        filters: Vec<Filter>,
    },
    Not {
        filter: Box<Filter>,
    },
    Eq {
        field: String,
        value: Value,
    },
    Ne {
        field: String,
        value: Value,
    },
    Lt {
        field: String,
        value: Value,
    },
    Lte {
        field: String,
        value: Value,
    },
    Gt {
        field: String,
        value: Value,
    },
    Gte {
        field: String,
        value: Value,
    },
    In {
        field: String,
        values: Vec<Value>,
    },
    Contains {
        field: String,
        value: Value,
        #[serde(default, skip_serializing_if = "crate::datasets::is_false")]
        case_sensitive: bool,
    },
    StartsWith {
        field: String,
        value: Value,
        #[serde(default, skip_serializing_if = "crate::datasets::is_false")]
        case_sensitive: bool,
    },
    /// The field is present and not null.
    Exists {
        field: String,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortDirection {
    #[default]
    Asc,
    Desc,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SortSpec {
    pub field: String,
    #[serde(default)]
    pub direction: SortDirection,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricOp {
    /// Rows, or rows where `field` is present.
    Count,
    Sum,
    Avg,
    Min,
    Max,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Metric {
    pub op: MetricOp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(rename = "as")]
    pub alias: String,
}

/// One output row per distinct `group_by` tuple (one row in total without `group_by`),
/// holding the group fields and each metric under its alias.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Aggregate {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub group_by: Vec<String>,
    pub metrics: Vec<Metric>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatasetQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<Filter>,
    /// Ties are broken by primary key (or group values), so pages are stable.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sort: Vec<SortSpec>,
    /// Output fields of plain queries; the primary key is always included.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aggregate: Option<Aggregate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// `next_cursor` of the previous page of the same filter, sort and aggregate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueryResult {
    pub dataset_id: String,
    /// The document revision that was read.
    pub revision: u64,
    /// Matching rows, or groups, across all pages.
    pub total: u64,
    pub rows: Vec<Map<String, Value>>,
    pub next_cursor: Option<String>,
    /// Stored rows skipped because they no longer satisfy the definition.
    pub nonconforming_rows: u64,
}

/// The parameter a tool template value refers to: `{"param": "<name>"}`.
pub fn param_ref(value: &Value) -> Option<&str> {
    match value {
        Value::Object(map) if map.len() == 1 => map.get("param").and_then(Value::as_str),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ValueRole {
    Equality,
    Order,
    Text,
}

fn declared<'a>(def: &'a DatasetDefinition, name: &str) -> Res<&'a DatasetField> {
    def.field(name).ok_or_else(|| {
        format!(
            "dataset '{}' has no field '{}'",
            def.dataset_id,
            shown(name)
        )
    })
}

fn scalar<'a>(def: &'a DatasetDefinition, name: &str) -> Res<&'a DatasetField> {
    let field = declared(def, name)?;
    if !field.field_type.is_scalar() {
        return Err(format!("json field '{name}' cannot be compared or sorted"));
    }
    Ok(field)
}

/// A concrete filter operand: its type, and for equality on enums, membership.
pub(crate) fn check_filter_value(field: &DatasetField, role: ValueRole, value: &Value) -> Res<()> {
    let name = &field.name;
    let ok = match (role, field.field_type) {
        (ValueRole::Text, _) | (_, FieldType::String) => value
            .as_str()
            .is_some_and(|text| text.chars().count() <= MAX_FILTER_TEXT),
        (ValueRole::Equality, FieldType::Enum) => field
            .values
            .as_deref()
            .unwrap_or_default()
            .iter()
            .any(|allowed| value.as_str() == Some(allowed)),
        (_, FieldType::Enum) => value.is_string(),
        (_, FieldType::Integer) => value.as_i64().is_some(),
        (_, FieldType::Timestamp) => value.as_i64().is_some_and(|ms| ms >= 0),
        (_, FieldType::Number) => value.is_number(),
        (_, FieldType::Boolean) => value.is_boolean(),
        (_, FieldType::Json) => false,
    };
    if ok {
        Ok(())
    } else if param_ref(value).is_some() {
        Err(format!(
            "filter on '{name}' holds an unbound tool parameter"
        ))
    } else {
        Err(format!(
            "filter on '{name}' expects {}",
            field.field_type.label()
        ))
    }
}

type ValueCheck<'c> = dyn FnMut(&DatasetField, ValueRole, &Value, bool) -> Res<()> + 'c;

/// Walks a filter's structure and hands each comparison operand to `on_value` with whether
/// it sits in an and-only (conjunctive) position.
pub(crate) fn walk_filter(
    def: &DatasetDefinition,
    filter: &Filter,
    on_value: &mut ValueCheck<'_>,
) -> Res<()> {
    let mut nodes = 0;
    walk(def, filter, 1, true, &mut nodes, on_value)
}

fn walk(
    def: &DatasetDefinition,
    filter: &Filter,
    depth: usize,
    conjunctive: bool,
    nodes: &mut usize,
    on_value: &mut ValueCheck<'_>,
) -> Res<()> {
    *nodes += 1;
    if depth > MAX_FILTER_DEPTH || *nodes > MAX_FILTER_NODES {
        return Err(format!(
            "filters are limited to depth {MAX_FILTER_DEPTH} and {MAX_FILTER_NODES} nodes"
        ));
    }
    match filter {
        Filter::And {
            filters,
        }
        | Filter::Or {
            filters,
        } => {
            if filters.is_empty() || filters.len() > MAX_FILTER_CHILDREN {
                return Err(format!(
                    "and/or filters need 1..={MAX_FILTER_CHILDREN} filters"
                ));
            }
            let conjunctive = conjunctive && matches!(filter, Filter::And { .. });
            for child in filters {
                walk(def, child, depth + 1, conjunctive, nodes, on_value)?;
            }
        }
        Filter::Not {
            filter,
        } => walk(def, filter, depth + 1, false, nodes, on_value)?,
        Filter::Eq {
            field,
            value,
        }
        | Filter::Ne {
            field,
            value,
        } => on_value(scalar(def, field)?, ValueRole::Equality, value, conjunctive)?,
        Filter::Lt {
            field,
            value,
        }
        | Filter::Lte {
            field,
            value,
        }
        | Filter::Gt {
            field,
            value,
        }
        | Filter::Gte {
            field,
            value,
        } => {
            let target = declared(def, field)?;
            if !target.field_type.is_ordered() {
                return Err(format!("field '{field}' has no range order"));
            }
            on_value(target, ValueRole::Order, value, conjunctive)?;
        }
        Filter::In {
            field,
            values,
        } => {
            let target = scalar(def, field)?;
            if values.is_empty() || values.len() > MAX_IN_VALUES {
                return Err(format!("'in' needs 1..={MAX_IN_VALUES} values"));
            }
            for value in values {
                check_filter_value(target, ValueRole::Equality, value)?;
            }
        }
        Filter::Contains {
            field,
            value,
            ..
        }
        | Filter::StartsWith {
            field,
            value,
            ..
        } => {
            let target = declared(def, field)?;
            if !target.field_type.is_textual() {
                return Err(format!(
                    "text matching needs a string or enum field, not '{field}'"
                ));
            }
            on_value(target, ValueRole::Text, value, conjunctive)?;
        }
        Filter::Exists {
            field,
        } => {
            declared(def, field)?;
        }
    }
    Ok(())
}

/// Validates a filter whose operands are all concrete values.
pub fn validate_filter(def: &DatasetDefinition, filter: &Filter) -> Res<()> {
    walk_filter(def, filter, &mut |field, role, value, _| {
        check_filter_value(field, role, value)
    })
}

const U64_EXCLUSIVE_MAX: f64 = (1u128 << 64) as f64;

fn json_integer(i: i128) -> Value {
    if i < 0 {
        Value::from(i as i64)
    } else {
        Value::from(i as u64)
    }
}

fn whole_number(n: &serde_json::Number) -> Option<i128> {
    if let Some(i) = n.as_i64() {
        return Some(i.into());
    }
    if let Some(u) = n.as_u64() {
        return Some(u.into());
    }
    let f = n.as_f64()?;
    (f.fract() == 0.0 && f >= i64::MIN as f64 && f < U64_EXCLUSIVE_MAX).then_some(f as i128)
}

fn same_kind(a: &Value, b: &Value) -> Option<Ordering> {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => match (whole_number(x), whole_number(y)) {
            (Some(x), Some(y)) => Some(x.cmp(&y)),
            (Some(_), None) if y.as_f64()? >= U64_EXCLUSIVE_MAX => Some(Ordering::Less),
            (None, Some(_)) if x.as_f64()? >= U64_EXCLUSIVE_MAX => Some(Ordering::Greater),
            _ => x.as_f64()?.partial_cmp(&y.as_f64()?),
        },
        (Value::String(x), Value::String(y)) => Some(x.cmp(y)),
        (Value::Bool(x), Value::Bool(y)) => Some(x.cmp(y)),
        _ => None,
    }
}

fn equal(a: &Value, b: &Value) -> bool {
    same_kind(a, b) == Some(Ordering::Equal)
}

fn text_matches(
    actual: Option<&Value>,
    needle: &Value,
    case_sensitive: bool,
    test: fn(&str, &str) -> bool,
) -> bool {
    match (actual.and_then(Value::as_str), needle.as_str()) {
        (Some(haystack), Some(needle)) if case_sensitive => test(haystack, needle),
        (Some(haystack), Some(needle)) => test(&haystack.to_lowercase(), &needle.to_lowercase()),
        _ => false,
    }
}

/// Evaluates a validated filter against one stored row.
pub fn filter_matches(filter: &Filter, row: &Map<String, Value>) -> bool {
    let cmp = |field: &String, value: &Value| row.get(field).and_then(|v| same_kind(v, value));
    match filter {
        Filter::And {
            filters,
        } => filters.iter().all(|f| filter_matches(f, row)),
        Filter::Or {
            filters,
        } => filters.iter().any(|f| filter_matches(f, row)),
        Filter::Not {
            filter,
        } => !filter_matches(filter, row),
        Filter::Eq {
            field,
            value,
        } => cmp(field, value) == Some(Ordering::Equal),
        Filter::Ne {
            field,
            value,
        } => cmp(field, value) != Some(Ordering::Equal),
        Filter::Lt {
            field,
            value,
        } => cmp(field, value) == Some(Ordering::Less),
        Filter::Lte {
            field,
            value,
        } => matches!(cmp(field, value), Some(Ordering::Less | Ordering::Equal)),
        Filter::Gt {
            field,
            value,
        } => cmp(field, value) == Some(Ordering::Greater),
        Filter::Gte {
            field,
            value,
        } => matches!(cmp(field, value), Some(Ordering::Greater | Ordering::Equal)),
        Filter::In {
            field,
            values,
        } => row
            .get(field)
            .is_some_and(|actual| values.iter().any(|v| equal(actual, v))),
        Filter::Contains {
            field,
            value,
            case_sensitive,
        } => text_matches(row.get(field), value, *case_sensitive, |h, n| h.contains(n)),
        Filter::StartsWith {
            field,
            value,
            case_sensitive,
        } => text_matches(row.get(field), value, *case_sensitive, |h, n| {
            h.starts_with(n)
        }),
        Filter::Exists {
            field,
        } => row.get(field).is_some_and(|value| !value.is_null()),
    }
}

/// Total order of scalars: missing and null first, then booleans, numbers and strings.
fn order_values(a: &Value, b: &Value) -> Ordering {
    fn rank(value: &Value) -> u8 {
        match value {
            Value::Null => 0,
            Value::Bool(_) => 1,
            Value::Number(_) => 2,
            Value::String(_) => 3,
            Value::Array(_) => 4,
            Value::Object(_) => 5,
        }
    }
    rank(a)
        .cmp(&rank(b))
        .then_with(|| same_kind(a, b).unwrap_or(Ordering::Equal))
}

/// Compares sort keys; positions past `directions` (the tie-breakers) ascend.
fn compare_keys(a: &[Value], b: &[Value], directions: &[SortDirection]) -> Ordering {
    for (index, (x, y)) in a.iter().zip(b).enumerate() {
        let order = order_values(x, y);
        let order = if directions.get(index) == Some(&SortDirection::Desc) {
            order.reverse()
        } else {
            order
        };
        if order != Ordering::Equal {
            return order;
        }
    }
    a.len().cmp(&b.len())
}

impl Aggregate {
    fn validate(&self, def: &DatasetDefinition) -> Res<()> {
        if self.group_by.len() > MAX_GROUP_BY
            || self.metrics.is_empty()
            || self.metrics.len() > MAX_METRICS
        {
            return Err(format!(
                "aggregates take at most {MAX_GROUP_BY} group_by fields and 1..={MAX_METRICS} metrics"
            ));
        }
        let mut names = BTreeSet::new();
        for group in &self.group_by {
            scalar(def, group)?;
            if !names.insert(group.as_str()) {
                return Err("group_by repeats a field".into());
            }
        }
        for metric in &self.metrics {
            validate_field_name(&metric.alias).map_err(|e| format!("metric alias: {e}"))?;
            if !names.insert(metric.alias.as_str()) {
                return Err(format!(
                    "metric alias '{}' repeats a group field or alias",
                    metric.alias
                ));
            }
            let field = metric
                .field
                .as_deref()
                .map(|name| declared(def, name))
                .transpose()?;
            let fits = match (metric.op, field) {
                (MetricOp::Count, _) => true,
                (MetricOp::Sum | MetricOp::Avg, Some(field)) => field.field_type.is_numeric(),
                (MetricOp::Min | MetricOp::Max, Some(field)) => field.field_type.is_ordered(),
                (_, None) => false,
            };
            if !fits {
                return Err(format!(
                    "metric '{}' needs a numeric field for sum/avg or an ordered field for min/max",
                    metric.alias
                ));
            }
        }
        Ok(())
    }

    fn output_names(&self) -> impl Iterator<Item = &String> {
        self.group_by
            .iter()
            .chain(self.metrics.iter().map(|metric| &metric.alias))
    }
}

impl DatasetQuery {
    pub fn validate(&self, def: &DatasetDefinition) -> Res<()> {
        if let Some(filter) = &self.filter {
            validate_filter(def, filter)?;
        }
        self.validate_shape(def)
    }

    /// Everything but the filter, which tool templates check against their parameters.
    pub(crate) fn validate_shape(&self, def: &DatasetDefinition) -> Res<()> {
        if self
            .limit
            .is_some_and(|limit| limit == 0 || limit > MAX_QUERY_LIMIT)
        {
            return Err(format!("limit must be 1..={MAX_QUERY_LIMIT}"));
        }
        if self
            .cursor
            .as_ref()
            .is_some_and(|cursor| cursor.len() > MAX_CURSOR_CHARS)
        {
            return Err("invalid cursor".into());
        }
        if self.sort.len() > MAX_SORT_FIELDS {
            return Err(format!("sort takes at most {MAX_SORT_FIELDS} fields"));
        }
        let mut sorted = BTreeSet::new();
        if self
            .sort
            .iter()
            .any(|spec| !sorted.insert(spec.field.as_str()))
        {
            return Err("sort repeats a field".into());
        }
        if let Some(aggregate) = &self.aggregate {
            if self.fields.is_some() {
                return Err("fields cannot be combined with aggregate".into());
            }
            aggregate.validate(def)?;
            for spec in &self.sort {
                if !aggregate.output_names().any(|name| name == &spec.field) {
                    return Err(format!(
                        "aggregate queries sort by group fields or metric aliases, not '{}'",
                        shown(&spec.field)
                    ));
                }
            }
        } else {
            if let Some(fields) = &self.fields {
                let mut seen = BTreeSet::new();
                for name in fields {
                    declared(def, name)?;
                    if !seen.insert(name.as_str()) {
                        return Err("fields repeats a field".into());
                    }
                }
            }
            for spec in &self.sort {
                scalar(def, &spec.field)?;
            }
        }
        Ok(())
    }

    fn digest(&self) -> Res<String> {
        let shape = serde_json::to_vec(&(&self.filter, &self.sort, &self.aggregate))
            .map_err(|e| e.to_string())?;
        Ok(hex::encode(&Sha256::digest(&shape)[..8]))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    query: String,
    after: Vec<Value>,
}

fn encode_cursor(query: &str, after: &[Value]) -> Res<String> {
    let body = serde_json::to_vec(&Cursor {
        query: query.into(),
        after: after.to_vec(),
    })
    .map_err(|e| e.to_string())?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(body))
}

fn decode_cursor(cursor: &str, query: &str, keys: usize) -> Res<Vec<Value>> {
    let invalid = || "invalid or mismatched cursor".to_string();
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(cursor)
        .map_err(|_| invalid())?;
    let cursor: Cursor = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    if cursor.query != query
        || cursor.after.len() != keys
        || cursor
            .after
            .iter()
            .any(|value| value.is_array() || value.is_object())
    {
        return Err(invalid());
    }
    Ok(cursor.after)
}

enum Accumulator {
    Count(u64),
    SumInt(i128),
    SumNumber(f64),
    Avg(f64, u64),
    Min(Option<Value>),
    Max(Option<Value>),
}

/// Keeps `value` when it orders `want` against the current best.
fn keep(best: &mut Option<Value>, value: Option<&Value>, want: Ordering) {
    if let Some(value) = value {
        if best
            .as_ref()
            .is_none_or(|current| order_values(value, current) == want)
        {
            *best = Some(value.clone());
        }
    }
}

impl Accumulator {
    fn new(metric: &Metric, def: &DatasetDefinition) -> Self {
        let integer = metric
            .field
            .as_deref()
            .and_then(|name| def.field(name))
            .is_some_and(|field| field.field_type == FieldType::Integer);
        match metric.op {
            MetricOp::Count => Self::Count(0),
            MetricOp::Sum if integer => Self::SumInt(0),
            MetricOp::Sum => Self::SumNumber(0.0),
            MetricOp::Avg => Self::Avg(0.0, 0),
            MetricOp::Min => Self::Min(None),
            MetricOp::Max => Self::Max(None),
        }
    }

    fn add(&mut self, value: Option<&Value>, counts_row: bool) {
        let value = value.filter(|value| !value.is_null());
        match self {
            Self::Count(count) => {
                if counts_row || value.is_some() {
                    *count += 1;
                }
            }
            Self::SumInt(sum) => *sum += value.and_then(Value::as_i64).unwrap_or(0) as i128,
            Self::SumNumber(sum) => *sum += value.and_then(Value::as_f64).unwrap_or(0.0),
            Self::Avg(sum, count) => {
                if let Some(number) = value.and_then(Value::as_f64) {
                    *sum += number;
                    *count += 1;
                }
            }
            Self::Min(best) => keep(best, value, Ordering::Less),
            Self::Max(best) => keep(best, value, Ordering::Greater),
        }
    }

    fn finish(self) -> Value {
        let float = |number: f64| {
            serde_json::Number::from_f64(number)
                .map(Value::Number)
                .unwrap_or(Value::Null)
        };
        match self {
            Self::Count(count) => count.into(),
            Self::SumInt(sum) => match i64::try_from(sum) {
                Ok(sum) => sum.into(),
                Err(_) => float(sum as f64),
            },
            Self::SumNumber(sum) => float(sum),
            Self::Avg(_, 0) => Value::Null,
            Self::Avg(sum, count) => float(sum / count as f64),
            Self::Min(best) | Self::Max(best) => best.unwrap_or(Value::Null),
        }
    }
}

/// Groups rows and computes metrics; returns each group's values with its output row.
fn aggregate_rows(
    def: &DatasetDefinition,
    aggregate: &Aggregate,
    rows: &[&StoredRow],
) -> Res<Vec<(Vec<Value>, Map<String, Value>)>> {
    let mut groups: BTreeMap<String, (Vec<Value>, Vec<Accumulator>)> = BTreeMap::new();
    let fresh = || {
        aggregate
            .metrics
            .iter()
            .map(|metric| Accumulator::new(metric, def))
            .collect::<Vec<_>>()
    };
    if aggregate.group_by.is_empty() {
        // Without group_by there is exactly one group, even over no rows.
        groups.insert("[]".into(), (Vec::new(), fresh()));
    }
    for row in rows {
        let values: Vec<Value> = aggregate
            .group_by
            .iter()
            .map(|name| row.value.get(name).cloned().unwrap_or(Value::Null))
            .collect();
        let canonical = values
            .iter()
            .map(|value| match value {
                Value::Number(n) => whole_number(n)
                    .map(json_integer)
                    .unwrap_or_else(|| value.clone()),
                _ => value.clone(),
            })
            .collect::<Vec<_>>();
        let id = serde_json::to_string(&canonical).map_err(|e| e.to_string())?;
        let (_, accumulators) = groups.entry(id).or_insert_with(|| (values, fresh()));
        for (accumulator, metric) in accumulators.iter_mut().zip(&aggregate.metrics) {
            let value = metric.field.as_ref().and_then(|name| row.value.get(name));
            accumulator.add(value, metric.field.is_none());
        }
    }
    Ok(groups
        .into_values()
        .map(|(values, accumulators)| {
            let mut out = Map::new();
            for (name, value) in aggregate.group_by.iter().zip(&values) {
                out.insert(name.clone(), value.clone());
            }
            for (metric, accumulator) in aggregate.metrics.iter().zip(accumulators) {
                out.insert(metric.alias.clone(), accumulator.finish());
            }
            (values, out)
        })
        .collect())
}

fn project(
    def: &DatasetDefinition,
    fields: Option<&Vec<String>>,
    row: &StoredRow,
) -> Map<String, Value> {
    let mut out = Map::new();
    for field in &def.fields {
        let wanted = field.name == def.primary_key
            || fields.is_none_or(|fields| fields.contains(&field.name));
        if let Some(value) = row.value.get(&field.name).filter(|_| wanted) {
            out.insert(field.name.clone(), value.clone());
        }
    }
    out.insert(ROW_REVISION_KEY.into(), row.revision.into());
    out
}

enum Item<'a> {
    Row(&'a StoredRow),
    Group(Map<String, Value>),
}

/// Runs a query over one document. Rows that no longer conform to `def` are skipped and
/// counted; pages continue from `cursor` by sort keys, so writes between pages neither
/// repeat nor skip the rows that stayed.
pub fn run_query(
    def: &DatasetDefinition,
    doc: &DatasetDocument,
    query: &DatasetQuery,
) -> Res<QueryResult> {
    def.validate()?;
    query.validate(def)?;
    let mut nonconforming_rows = 0;
    let mut matched = Vec::new();
    for (key, row) in &doc.rows {
        if !def.row_conforms(key, &row.value) {
            nonconforming_rows += 1;
        } else if query
            .filter
            .as_ref()
            .is_none_or(|filter| filter_matches(filter, &row.value))
        {
            matched.push(row);
        }
    }
    let sort_key = |source: &Map<String, Value>| -> Vec<Value> {
        query
            .sort
            .iter()
            .map(|spec| source.get(&spec.field).cloned().unwrap_or(Value::Null))
            .collect()
    };
    let mut items: Vec<(Vec<Value>, Item<'_>)> = match &query.aggregate {
        Some(aggregate) => aggregate_rows(def, aggregate, &matched)?
            .into_iter()
            .map(|(group, out)| {
                let mut keys = sort_key(&out);
                keys.extend(group);
                (keys, Item::Group(out))
            })
            .collect(),
        None => matched
            .iter()
            .map(|row| {
                let mut keys = sort_key(&row.value);
                keys.push(row.value[&def.primary_key].clone());
                (keys, Item::Row(*row))
            })
            .collect(),
    };
    let directions: Vec<SortDirection> = query.sort.iter().map(|spec| spec.direction).collect();
    items.sort_by(|a, b| compare_keys(&a.0, &b.0, &directions));
    let total = items.len() as u64;
    let digest = query.digest()?;
    let start = match &query.cursor {
        Some(cursor) => {
            let tie_breakers = match &query.aggregate {
                Some(aggregate) => aggregate.group_by.len(),
                None => 1,
            };
            let after = decode_cursor(cursor, &digest, query.sort.len() + tie_breakers)?;
            items.partition_point(|item| {
                compare_keys(&item.0, &after, &directions) != Ordering::Greater
            })
        }
        None => 0,
    };
    let limit = query.limit.unwrap_or(DEFAULT_QUERY_LIMIT) as usize;
    let mut rows = Vec::new();
    let mut bytes = 0;
    let mut last_keys = None;
    let mut remaining = items.into_iter().skip(start).peekable();
    while rows.len() < limit {
        let Some((keys, item)) = remaining.peek() else {
            break;
        };
        let out = match item {
            Item::Row(row) => project(def, query.fields.as_ref(), row),
            Item::Group(out) => out.clone(),
        };
        let size = serde_json::to_vec(&out).map_err(|e| e.to_string())?.len();
        if !rows.is_empty() && bytes + size > MAX_RESULT_BYTES {
            break;
        }
        bytes += size;
        last_keys = Some(keys.clone());
        rows.push(out);
        remaining.next();
    }
    let next_cursor = match (remaining.peek(), last_keys) {
        (Some(_), Some(keys)) => Some(encode_cursor(&digest, &keys)?),
        _ => None,
    };
    Ok(QueryResult {
        dataset_id: def.dataset_id.clone(),
        revision: doc.revision,
        total,
        rows,
        next_cursor,
        nonconforming_rows,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::datasets::{apply_mutation, DatasetMutation, MutationOp};
    use serde_json::json;

    fn def() -> DatasetDefinition {
        serde_json::from_value(json!({
            "dataset_id": "tests",
            "primary_key": "id",
            "fields": [
                {"name": "id", "type": "integer"},
                {"name": "name", "type": "string"},
                {"name": "status", "type": "enum", "required": true,
                    "values": ["passed", "failed", "skipped"]},
                {"name": "duration_ms", "type": "integer"},
                {"name": "score", "type": "number"},
                {"name": "flaky", "type": "boolean"},
                {"name": "data", "type": "json"}
            ]
        }))
        .unwrap()
    }

    fn doc(rows: Value) -> DatasetDocument {
        let ops = rows
            .as_array()
            .unwrap()
            .iter()
            .map(|row| MutationOp::Upsert {
                row: row.as_object().unwrap().clone(),
                expected_row_revision: None,
            })
            .collect();
        apply_mutation(
            &def(),
            &DatasetDocument::default(),
            &DatasetMutation {
                expected_revision: 0,
                ops,
            },
        )
        .unwrap()
        .0
        .unwrap()
    }

    fn sample() -> DatasetDocument {
        doc(json!([
            {"id": 1, "name": "Parser handles UTF-8", "status": "passed", "duration_ms": 30, "score": 0.5},
            {"id": 2, "name": "parser rejects junk", "status": "failed", "duration_ms": 120, "flaky": true},
            {"id": 3, "name": "lexer", "status": "failed", "duration_ms": 30},
            {"id": 4, "name": "network", "status": "skipped"},
            {"id": 5, "name": "Lexer unicode", "status": "passed", "duration_ms": 5, "score": 1.5}
        ]))
    }

    fn query(value: Value) -> DatasetQuery {
        serde_json::from_value(value).unwrap()
    }

    fn ids(result: &QueryResult) -> Vec<i64> {
        result
            .rows
            .iter()
            .map(|row| row["id"].as_i64().unwrap())
            .collect()
    }

    fn run(value: Value) -> QueryResult {
        run_query(&def(), &sample(), &query(value)).unwrap()
    }

    #[test]
    fn numeric_groups_have_the_same_equality_as_filters_and_cursor_keys() {
        let rows = doc(json!([
            {"id":1,"score":1,"status":"passed"},
            {"id":2,"score":1.0,"status":"passed"},
            {"id":3,"score":-0.0,"status":"passed"},
            {"id":4,"score":0,"status":"passed"},
            {"id":5,"score":9007199254740992.0,"status":"passed"},
            {"id":6,"score":9007199254740993_i64,"status":"passed"}
        ]));
        let mut request = query(
            json!({"aggregate":{"group_by":["score"],"metrics":[{"op":"count","as":"n"}]},"limit":1}),
        );
        for (index, count) in [2, 2, 1, 1].into_iter().enumerate() {
            let page = run_query(&def(), &rows, &request).unwrap();
            assert_eq!(page.total, 4);
            assert_eq!(page.rows.len(), 1);
            assert_eq!(page.rows[0]["n"], count);
            assert_eq!(page.next_cursor.is_some(), index < 3);
            request.cursor = page.next_cursor;
        }
        let zero = query(json!({"filter":{"op":"eq","field":"score","value":0}}));
        assert_eq!(ids(&run_query(&def(), &rows, &zero).unwrap()), [3, 4]);
    }

    #[test]
    fn filters_follow_documented_semantics() {
        let cases = [
            (
                json!({"op": "eq", "field": "status", "value": "failed"}),
                vec![2, 3],
            ),
            (
                json!({"op": "ne", "field": "flaky", "value": true}),
                vec![1, 3, 4, 5],
            ),
            (
                json!({"op": "gte", "field": "duration_ms", "value": 30}),
                vec![1, 2, 3],
            ),
            (json!({"op": "lt", "field": "score", "value": 1}), vec![1]),
            (
                json!({"op": "in", "field": "id", "values": [1, 4, 9]}),
                vec![1, 4],
            ),
            (
                json!({"op": "contains", "field": "name", "value": "PARSER"}),
                vec![1, 2],
            ),
            (
                json!({"op": "contains", "field": "name", "value": "Parser", "case_sensitive": true}),
                vec![1],
            ),
            (
                json!({"op": "starts_with", "field": "name", "value": "lexer"}),
                vec![3, 5],
            ),
            (json!({"op": "exists", "field": "score"}), vec![1, 5]),
            (
                json!({"op": "not", "filter": {"op": "exists", "field": "duration_ms"}}),
                vec![4],
            ),
            (
                json!({"op": "or", "filters": [
                    {"op": "eq", "field": "status", "value": "skipped"},
                    {"op": "and", "filters": [
                        {"op": "eq", "field": "status", "value": "passed"},
                        {"op": "gt", "field": "duration_ms", "value": 10}
                    ]}
                ]}),
                vec![1, 4],
            ),
        ];
        for (filter, expected) in cases {
            let result = run(json!({"filter": filter.clone(), "sort": [{"field": "id"}]}));
            assert_eq!(ids(&result), expected, "{filter}");
            assert_eq!(result.total, expected.len() as u64);
        }
    }

    #[test]
    fn invalid_queries_are_refused_before_running() {
        for invalid in [
            json!({"filter": {"op": "eq", "field": "missing", "value": 1}}),
            json!({"filter": {"op": "eq", "field": "status", "value": "flaky"}}),
            json!({"filter": {"op": "eq", "field": "id", "value": "1"}}),
            json!({"filter": {"op": "lt", "field": "flaky", "value": true}}),
            json!({"filter": {"op": "contains", "field": "id", "value": "1"}}),
            json!({"filter": {"op": "eq", "field": "data", "value": 1}}),
            json!({"filter": {"op": "eq", "field": "name", "value": {"param": "x"}}}),
            json!({"filter": {"op": "and", "filters": []}}),
            json!({"filter": {"op": "in", "field": "id", "values": []}}),
            json!({"sort": [{"field": "data"}]}),
            json!({"sort": [{"field": "id"}, {"field": "id"}]}),
            json!({"fields": ["nope"]}),
            json!({"limit": 0}),
            json!({"limit": MAX_QUERY_LIMIT + 1}),
            json!({"aggregate": {"metrics": [{"op": "sum", "field": "name", "as": "x"}]}}),
            json!({"aggregate": {"group_by": ["status"], "metrics": [{"op": "count", "as": "status"}]}}),
            json!({"aggregate": {"metrics": [{"op": "count", "as": "n"}]}, "fields": ["id"]}),
            json!({"aggregate": {"metrics": [{"op": "count", "as": "n"}]}, "sort": [{"field": "id"}]}),
        ] {
            assert!(
                run_query(&def(), &sample(), &query(invalid.clone())).is_err(),
                "{invalid}"
            );
        }
        let mut deep = json!({"op": "exists", "field": "id"});
        for _ in 0..MAX_FILTER_DEPTH {
            deep = json!({"op": "not", "filter": deep});
        }
        assert!(run_query(&def(), &sample(), &query(json!({"filter": deep}))).is_err());
        assert!(serde_json::from_value::<DatasetQuery>(json!({"filters": []})).is_err());
    }

    #[test]
    fn keyset_pages_cover_every_row_once_and_survive_writes() {
        let shape = json!({"sort": [{"field": "duration_ms", "direction": "desc"}], "limit": 2});
        let first = run(shape.clone());
        // Missing durations sort first ascending, so last descending; ties break by id.
        assert_eq!(ids(&first), [2, 1]);
        assert_eq!(first.total, 5);
        let cursor = first.next_cursor.clone().unwrap();

        // A row inserted ahead of the cursor and one changed behind it between pages.
        let mut changed = sample();
        changed = apply_mutation(
            &def(),
            &changed,
            &DatasetMutation {
                expected_revision: changed.revision,
                ops: vec![
                    MutationOp::Upsert {
                        row: json!({"id": 9, "status": "failed", "duration_ms": 500})
                            .as_object()
                            .unwrap()
                            .clone(),
                        expected_row_revision: None,
                    },
                    MutationOp::Delete {
                        key: json!(3),
                        expected_row_revision: None,
                    },
                ],
            },
        )
        .unwrap()
        .0
        .unwrap();
        let mut page = query(shape.clone());
        page.cursor = Some(cursor);
        let second = run_query(&def(), &changed, &page).unwrap();
        assert_eq!(
            ids(&second),
            [5, 4],
            "row 9 sorts before the cursor, row 3 is gone"
        );
        assert!(second.next_cursor.is_none());

        let mut all = Vec::new();
        let mut cursor = None;
        loop {
            let mut page = query(json!({"sort": [{"field": "status"}], "limit": 2}));
            page.cursor = cursor;
            let result = run_query(&def(), &sample(), &page).unwrap();
            all.extend(ids(&result));
            cursor = result.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(all, [2, 3, 1, 5, 4]);
    }

    #[test]
    fn cursors_bind_to_their_query() {
        let first = run(json!({"sort": [{"field": "id"}], "limit": 1}));
        let cursor = first.next_cursor.unwrap();
        let mut other = query(json!({"sort": [{"field": "name"}], "limit": 1}));
        other.cursor = Some(cursor.clone());
        assert!(run_query(&def(), &sample(), &other).is_err());
        let mut tampered = query(json!({"sort": [{"field": "id"}], "limit": 1}));
        tampered.cursor = Some(format!("{cursor}x"));
        assert!(run_query(&def(), &sample(), &tampered).is_err());
        tampered.cursor = Some(cursor);
        assert_eq!(ids(&run_query(&def(), &sample(), &tampered).unwrap()), [2]);
    }

    #[test]
    fn aggregates_group_and_sort_by_metrics() {
        let result = run(json!({
            "aggregate": {"group_by": ["status"], "metrics": [
                {"op": "count", "as": "tests"},
                {"op": "count", "field": "duration_ms", "as": "timed"},
                {"op": "sum", "field": "duration_ms", "as": "total"},
                {"op": "avg", "field": "score", "as": "mean_score"},
                {"op": "min", "field": "name", "as": "first_name"},
                {"op": "max", "field": "duration_ms", "as": "slowest"}
            ]},
            "sort": [{"field": "total", "direction": "desc"}]
        }));
        assert_eq!(
            Value::Array(result.rows.into_iter().map(Value::Object).collect()),
            json!([
                {"status": "failed", "tests": 2, "timed": 2, "total": 150, "mean_score": null,
                    "first_name": "lexer", "slowest": 120},
                {"status": "passed", "tests": 2, "timed": 2, "total": 35, "mean_score": 1.0,
                    "first_name": "Lexer unicode", "slowest": 30},
                {"status": "skipped", "tests": 1, "timed": 0, "total": 0, "mean_score": null,
                    "first_name": "network", "slowest": null}
            ])
        );
        let empty = run(json!({
            "filter": {"op": "eq", "field": "id", "value": 99},
            "aggregate": {"metrics": [{"op": "count", "as": "n"}, {"op": "avg", "field": "score", "as": "avg"}]}
        }));
        assert_eq!(empty.total, 1);
        assert_eq!(
            Value::Object(empty.rows[0].clone()),
            json!({"n": 0, "avg": null})
        );
    }

    #[test]
    fn projection_keeps_key_and_revision() {
        let result = run(json!({"fields": ["name"], "sort": [{"field": "id"}], "limit": 1}));
        assert_eq!(
            Value::Object(result.rows[0].clone()),
            json!({"id": 1, "name": "Parser handles UTF-8", "_revision": 1})
        );
    }

    #[test]
    fn rows_that_no_longer_conform_are_skipped_and_counted() {
        let mut narrowed = def();
        narrowed.fields[2].values = Some(vec!["passed".into(), "failed".into()]);
        let result = run_query(&narrowed, &sample(), &query(json!({}))).unwrap();
        assert_eq!(result.nonconforming_rows, 1);
        assert_eq!(result.total, 4);
        assert!(!ids(&result).contains(&4));
    }

    #[test]
    fn pages_stop_at_the_result_byte_bound() {
        // 15,000 four-byte characters: about 60 KB per row, 6 MB in all.
        let big = "\u{1F600}".repeat(15_000);
        let mut wide = def();
        wide.fields[1].max_length = Some(crate::datasets::MAX_STRING_LENGTH);
        let ops = (0..100)
            .map(|id| MutationOp::Upsert {
                row: json!({"id": id, "name": big, "status": "passed"})
                    .as_object()
                    .unwrap()
                    .clone(),
                expected_row_revision: None,
            })
            .collect();
        let mutation = DatasetMutation {
            expected_revision: 0,
            ops,
        };
        let document = apply_mutation(&wide, &DatasetDocument::default(), &mutation)
            .unwrap()
            .0
            .unwrap();
        let result = run_query(&wide, &document, &query(json!({"limit": 100}))).unwrap();
        assert!(result.rows.len() < 100 && !result.rows.is_empty());
        assert!(result.next_cursor.is_some());
    }
}
