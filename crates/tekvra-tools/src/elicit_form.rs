//! Pure form-mode elicitation mapping.
//!
//! [`plan_elicitation`] turns the `params` of an MCP `elicitation/create` request into one
//! question per property (in server order) plus the typed shape each answer must take, and
//! [`apply_answers`] coerces the question host's free-text answers back into the `content`
//! object of an `accept` result. Nothing here performs I/O: `tekvra-tools` owns the mapping
//! because it already depends on `regex` and `url`, while the session crate only asks the
//! questions and reports the outcome.

use regex::Regex;
use serde_json::{Map, Value};

/// Longest server-supplied `pattern` accepted, in characters. JSON Schema patterns are regular
/// expressions over user input; capping their size keeps compilation predictable.
pub const MCP_ELICIT_PATTERN_MAX_CHARS: usize = 512;

/// Fallback intro used when the request carries no `message`.
const DEFAULT_MESSAGE: &str = "The MCP server requests input.";

/// Keys of a JSON Schema object that are not property names, used by the flat fallback.
const SCHEMA_KEYWORDS: [&str; 7] = [
    "$schema",
    "type",
    "title",
    "description",
    "required",
    "properties",
    "additionalProperties",
];

/// One planned elicitation: the server's intro message and its fields in server order.
#[derive(Debug, Clone)]
pub struct ElicitPlan {
    /// Intro text from `params.message`.
    pub message: String,
    /// One entry per `requestedSchema` property, in the order the server declared them.
    pub fields: Vec<Field>,
}

/// One form field: the answer shape, the question to show, and its optional default.
#[derive(Debug, Clone)]
pub struct Field {
    /// Property name in `requestedSchema.properties` (the key in the accepted `content`).
    pub key: String,
    /// `title` when present, else [`Field::key`].
    pub label: String,
    /// Answer shape the field expects.
    pub kind: Kind,
    /// Ready-to-display question for the host's free-text prompt.
    pub question: String,
    /// Schema `default`, recorded with the field's type.
    pub default: Option<Value>,
    /// Whether the property appears in the schema's `required` array.
    pub required: bool,
}

/// Answer shape of one field.
#[derive(Debug, Clone)]
pub enum Kind {
    /// Free-text string, optionally constrained by a format, length, or pattern.
    Text {
        /// Named string format (`email`, `uri`, `date`, `date-time`).
        format: Option<TextFormat>,
        /// Schema `minLength`.
        min_len: Option<usize>,
        /// Schema `maxLength`.
        max_len: Option<usize>,
        /// Compiled schema `pattern`.
        pattern: Option<Regex>,
    },
    /// `number`, or `integer` when `integer` is set.
    Number {
        /// Whether the JSON type is `integer`.
        integer: bool,
        /// Inclusive schema `minimum`.
        min: Option<f64>,
        /// Inclusive schema `maximum`.
        max: Option<f64>,
    },
    /// `boolean`.
    Boolean,
    /// A string chosen from a fixed set (`enum`/`enumNames` or `oneOf` with `const`/`title`).
    SingleSelect {
        /// `(value, label)` pairs in schema order.
        options: Vec<(String, String)>,
    },
    /// Several strings chosen from a fixed set (`type: array` with enum items).
    MultiSelect {
        /// `(value, label)` pairs in schema order.
        options: Vec<(String, String)>,
        /// Schema `minItems`.
        min_items: Option<usize>,
        /// Schema `maxItems`.
        max_items: Option<usize>,
    },
}

/// String formats this client understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextFormat {
    /// `email`: one `@` with non-empty sides.
    Email,
    /// `uri`: an absolute URL.
    Uri,
    /// `date`: `YYYY-MM-DD`.
    Date,
    /// `date-time`: RFC 3339 shape `YYYY-MM-DDTHH:MM:SS(Z|±HH:MM)`.
    DateTime,
}

impl TextFormat {
    /// Wire/display name of the format.
    const fn as_str(self) -> &'static str {
        match self {
            Self::Email => "email",
            Self::Uri => "uri",
            Self::Date => "date",
            Self::DateTime => "date-time",
        }
    }
}

/// Plans the form for one `elicitation/create` request.
///
/// # Errors
/// Returns a human-readable reason when the schema cannot be served as a flat form: no
/// properties, a nested object or non-enum array, an unknown type or string format, an enum
/// without string values, a `pattern` that is too long or does not compile, or a default that
/// does not match its field.
pub fn plan_elicitation(params: &Value) -> Result<ElicitPlan, String> {
    let message = params
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_MESSAGE)
        .to_string();
    let schema = params.get("requestedSchema");
    let properties = properties(schema)?;
    let required = required_keys(schema)?;
    let mut fields = Vec::with_capacity(properties.len());
    for (key, spec) in properties {
        let required = required.iter().any(|name| name == key);
        fields.push(plan_field(key, spec, required)?);
    }
    Ok(ElicitPlan { message, fields })
}

/// Converts free-text `answers` (one per [`ElicitPlan::fields`] entry, in order) into the
/// typed `content` object of an `accept` result.
///
/// An empty answer uses the field's default, otherwise omits it when optional and fails when
/// required. Validation failures name the offending field and never accept partial content.
///
/// # Errors
/// Returns a human-readable reason when a required field is unanswered, an answer does not
/// parse or validate against its field, or a selection is unknown or out of bounds.
pub fn apply_answers(plan: &ElicitPlan, answers: &[String]) -> Result<Value, String> {
    let mut content = Map::with_capacity(plan.fields.len());
    for (index, field) in plan.fields.iter().enumerate() {
        let answer = answers.get(index).map_or("", String::as_str).trim();
        if answer.is_empty() {
            if let Some(default) = &field.default {
                content.insert(field.key.clone(), default.clone());
            } else if field.required {
                return Err(format!("required field \"{}\" was not answered", field.key));
            }
            continue;
        }
        content.insert(field.key.clone(), coerce_answer(field, answer)?);
    }
    Ok(Value::Object(content))
}

/// Resolves the flat property map: `requestedSchema.properties` when present, else the schema
/// itself without its JSON Schema keywords (the historical flat fallback).
fn properties(schema: Option<&Value>) -> Result<Vec<(&String, &Value)>, String> {
    let Some(schema) = schema.and_then(Value::as_object) else {
        return Err("elicitation request has no `requestedSchema` object".to_string());
    };
    let properties: Vec<(&String, &Value)> =
        if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
            properties.iter().collect()
        } else {
            schema
                .iter()
                .filter(|(key, _)| !SCHEMA_KEYWORDS.contains(&key.as_str()))
                .collect()
        };
    if properties.is_empty() {
        return Err(
            "elicitation request has no `requestedSchema.properties` to ask about".to_string(),
        );
    }
    Ok(properties)
}

/// Reads the schema's `required` key array.
fn required_keys(schema: Option<&Value>) -> Result<Vec<String>, String> {
    let Some(required) = schema.and_then(|schema| schema.get("required")) else {
        return Ok(Vec::new());
    };
    if required.is_null() {
        return Ok(Vec::new());
    }
    let Some(required) = required.as_array() else {
        return Err("elicitation schema `required` is not an array of strings".to_string());
    };
    let mut keys = Vec::with_capacity(required.len());
    for key in required {
        let Some(key) = key.as_str() else {
            return Err("elicitation schema `required` is not an array of strings".to_string());
        };
        keys.push(key.to_string());
    }
    Ok(keys)
}

/// Plans one property.
fn plan_field(key: &str, spec: &Value, required: bool) -> Result<Field, String> {
    let Some(spec) = spec.as_object() else {
        return Err(format!(
            "elicitation field `{key}` is not a JSON Schema object"
        ));
    };
    let label = spec
        .get("title")
        .and_then(Value::as_str)
        .filter(|title| !title.is_empty())
        .unwrap_or(key)
        .to_string();
    let ty = spec.get("type").and_then(Value::as_str).unwrap_or("string");
    let kind = plan_kind(key, ty, spec)?;
    let default = plan_default(key, spec, &kind)?;
    let question = question_text(&label, ty, &kind, spec, default.as_ref());
    Ok(Field {
        key: key.to_string(),
        label,
        kind,
        question,
        default,
        required,
    })
}

/// Resolves the answer shape for one property.
fn plan_kind(key: &str, ty: &str, spec: &Map<String, Value>) -> Result<Kind, String> {
    match ty {
        "string" => {
            if let Some(options) = single_select_options(key, spec)? {
                return Ok(Kind::SingleSelect { options });
            }
            Ok(Kind::Text {
                format: text_format(key, spec)?,
                min_len: usize_field(key, spec, "minLength")?,
                max_len: usize_field(key, spec, "maxLength")?,
                pattern: compile_pattern(key, spec)?,
            })
        }
        "number" | "integer" => Ok(Kind::Number {
            integer: ty == "integer",
            min: f64_field(key, spec, "minimum")?,
            max: f64_field(key, spec, "maximum")?,
        }),
        "boolean" => Ok(Kind::Boolean),
        "array" => plan_multi_select(key, spec),
        other => Err(format!(
            "elicitation field `{key}` has unsupported type `{other}`"
        )),
    }
}

/// Resolves `enum`/`enumNames` or `oneOf`/`anyOf` const entries for a scalar property.
fn single_select_options(
    key: &str,
    spec: &Map<String, Value>,
) -> Result<Option<Vec<(String, String)>>, String> {
    if let Some(values) = spec.get("enum") {
        return enum_options(key, values, spec.get("enumNames")).map(Some);
    }
    for keyword in ["oneOf", "anyOf"] {
        if let Some(entries) = spec.get(keyword) {
            return const_options(key, entries, keyword).map(Some);
        }
    }
    Ok(None)
}

/// Plans `type: array` with enum items as a multi-select field.
fn plan_multi_select(key: &str, spec: &Map<String, Value>) -> Result<Kind, String> {
    let Some(items) = spec.get("items").and_then(Value::as_object) else {
        return Err(format!(
            "elicitation field `{key}` is an array without `items`"
        ));
    };
    let options = if let Some(values) = items.get("enum") {
        enum_options(key, values, items.get("enumNames"))?
    } else if let Some(entries) = items.get("anyOf").or_else(|| items.get("oneOf")) {
        const_options(key, entries, "anyOf")?
    } else {
        return Err(format!(
            "elicitation field `{key}` is an array whose items are not an enum of strings"
        ));
    };
    Ok(Kind::MultiSelect {
        options,
        min_items: usize_field(key, spec, "minItems")?,
        max_items: usize_field(key, spec, "maxItems")?,
    })
}

/// `enum` values with optional legacy `enumNames` labels.
fn enum_options(
    key: &str,
    values: &Value,
    names: Option<&Value>,
) -> Result<Vec<(String, String)>, String> {
    let Some(values) = values.as_array() else {
        return Err(format!("elicitation field `{key}` `enum` is not an array"));
    };
    if values.is_empty() {
        return Err(format!(
            "elicitation field `{key}` `enum` has no resolvable values"
        ));
    }
    let mut options = Vec::with_capacity(values.len());
    for value in values {
        let Some(value) = value.as_str() else {
            return Err(format!(
                "elicitation field `{key}` `enum` contains a non-string value"
            ));
        };
        options.push((value.to_string(), value.to_string()));
    }
    if let Some(names) = names {
        let Some(names) = names.as_array() else {
            return Err(format!(
                "elicitation field `{key}` `enumNames` is not an array of strings"
            ));
        };
        if names.len() != options.len() {
            return Err(format!(
                "elicitation field `{key}` `enumNames` does not match `enum`"
            ));
        }
        for (option, name) in options.iter_mut().zip(names) {
            let Some(name) = name.as_str() else {
                return Err(format!(
                    "elicitation field `{key}` `enumNames` is not an array of strings"
                ));
            };
            option.1 = name.to_string();
        }
    }
    Ok(options)
}

/// `oneOf`/`anyOf` entries shaped as `{ "const": "...", "title": "..." }`.
fn const_options(
    key: &str,
    entries: &Value,
    keyword: &str,
) -> Result<Vec<(String, String)>, String> {
    let Some(entries) = entries.as_array() else {
        return Err(format!(
            "elicitation field `{key}` `{keyword}` is not an array"
        ));
    };
    let mut options = Vec::with_capacity(entries.len());
    for entry in entries {
        let Some(entry) = entry.as_object() else {
            return Err(format!(
                "elicitation field `{key}` `{keyword}` entry is not an object"
            ));
        };
        let Some(value) = entry.get("const").and_then(Value::as_str) else {
            return Err(format!(
                "elicitation field `{key}` `{keyword}` entry has no string `const`"
            ));
        };
        let label = entry
            .get("title")
            .and_then(Value::as_str)
            .filter(|title| !title.is_empty())
            .unwrap_or(value);
        options.push((value.to_string(), label.to_string()));
    }
    if options.is_empty() {
        return Err(format!(
            "elicitation field `{key}` `{keyword}` has no resolvable values"
        ));
    }
    Ok(options)
}

/// Parses the string `format` keyword.
fn text_format(key: &str, spec: &Map<String, Value>) -> Result<Option<TextFormat>, String> {
    let Some(format) = spec.get("format") else {
        return Ok(None);
    };
    let Some(format) = format.as_str() else {
        return Err(format!(
            "elicitation field `{key}` has a non-string `format`"
        ));
    };
    let parsed = match format {
        "email" => TextFormat::Email,
        "uri" => TextFormat::Uri,
        "date" => TextFormat::Date,
        "date-time" => TextFormat::DateTime,
        other => {
            return Err(format!(
                "elicitation field `{key}` has unsupported string format `{other}`"
            ));
        }
    };
    Ok(Some(parsed))
}

/// Reads an unsigned integer keyword such as `minLength` or `minItems`.
fn usize_field(key: &str, spec: &Map<String, Value>, name: &str) -> Result<Option<usize>, String> {
    let Some(value) = spec.get(name) else {
        return Ok(None);
    };
    let Some(value) = value.as_u64() else {
        return Err(format!(
            "elicitation field `{key}` has a non-integer `{name}`"
        ));
    };
    Ok(Some(usize::try_from(value).unwrap_or(usize::MAX)))
}

/// Reads a numeric keyword such as `minimum` or `maximum`.
fn f64_field(key: &str, spec: &Map<String, Value>, name: &str) -> Result<Option<f64>, String> {
    let Some(value) = spec.get(name) else {
        return Ok(None);
    };
    let Some(value) = value.as_f64().filter(|value| value.is_finite()) else {
        return Err(format!(
            "elicitation field `{key}` has a non-numeric `{name}`"
        ));
    };
    Ok(Some(value))
}

/// Compiles the `pattern` keyword after a length cap.
fn compile_pattern(key: &str, spec: &Map<String, Value>) -> Result<Option<Regex>, String> {
    let Some(pattern) = spec.get("pattern") else {
        return Ok(None);
    };
    let Some(pattern) = pattern.as_str() else {
        return Err(format!(
            "elicitation field `{key}` has a non-string `pattern`"
        ));
    };
    if pattern.chars().count() > MCP_ELICIT_PATTERN_MAX_CHARS {
        return Err(format!(
            "elicitation field `{key}` `pattern` is longer than {MCP_ELICIT_PATTERN_MAX_CHARS} characters"
        ));
    }
    Regex::new(pattern)
        .map(Some)
        .map_err(|error| format!("elicitation field `{key}` `pattern` does not compile: {error}"))
}

/// Records and validates the `default` keyword against the field's shape.
fn plan_default(
    key: &str,
    spec: &Map<String, Value>,
    kind: &Kind,
) -> Result<Option<Value>, String> {
    let Some(default) = spec.get("default") else {
        return Ok(None);
    };
    if default.is_null() {
        return Ok(None);
    }
    let value = match kind {
        Kind::Text {
            format,
            min_len,
            max_len,
            pattern,
        } => {
            let Some(text) = default.as_str() else {
                return Err(default_mismatch(key, "a string"));
            };
            check_text(key, text, *format, *min_len, *max_len, pattern.as_ref())?;
            Value::String(text.to_string())
        }
        Kind::Number { integer, min, max } => {
            let Some(number) = default.as_f64().filter(|number| number.is_finite()) else {
                return Err(default_mismatch(key, "a number"));
            };
            if *integer && number.fract() != 0.0 {
                return Err(default_mismatch(key, "an integer"));
            }
            check_range(key, number, *min, *max)?;
            if *integer {
                if !(i64::MIN as f64..=i64::MAX as f64).contains(&number) {
                    return Err(default_mismatch(key, "an integer"));
                }
                Value::from(number as i64)
            } else {
                default.clone()
            }
        }
        Kind::Boolean => {
            if !default.is_boolean() {
                return Err(default_mismatch(key, "a boolean"));
            }
            default.clone()
        }
        Kind::SingleSelect { options } => {
            let Some(text) = default.as_str() else {
                return Err(default_mismatch(key, "one of the declared options"));
            };
            let Some((value, _)) = find_option(options, text) else {
                return Err(format!(
                    "elicitation field `{key}` default `{text}` is not one of: {}",
                    options_text(options)
                ));
            };
            Value::String(value.to_string())
        }
        Kind::MultiSelect {
            options,
            min_items,
            max_items,
        } => {
            let Some(items) = default.as_array() else {
                return Err(default_mismatch(key, "an array of the declared options"));
            };
            let mut values: Vec<String> = Vec::with_capacity(items.len());
            for item in items {
                let Some(text) = item.as_str() else {
                    return Err(default_mismatch(key, "an array of the declared options"));
                };
                let Some((value, _)) = find_option(options, text) else {
                    return Err(format!(
                        "elicitation field `{key}` default `{text}` is not one of: {}",
                        options_text(options)
                    ));
                };
                if !values.iter().any(|existing| existing == value) {
                    values.push(value.to_string());
                }
            }
            check_selection_bounds(key, values.len(), *min_items, *max_items)?;
            Value::Array(values.into_iter().map(Value::String).collect())
        }
    };
    Ok(Some(value))
}

/// Builds the host-facing question text, preserving the historical prompt shape.
fn question_text(
    label: &str,
    ty: &str,
    kind: &Kind,
    spec: &Map<String, Value>,
    default: Option<&Value>,
) -> String {
    let mut question = format!("[{label}] ({ty}");
    if let Kind::Text {
        format: Some(format),
        ..
    } = kind
    {
        question.push(' ');
        question.push_str(format.as_str());
    }
    if let Kind::Number { min, max, .. } = kind
        && (min.is_some() || max.is_some())
    {
        question.push(' ');
        question.push_str(&range_text(*min, *max));
    }
    question.push(')');
    match kind {
        Kind::SingleSelect { options } => {
            question.push_str(&format!(" one of: {}", options_text(options)));
        }
        Kind::MultiSelect {
            options,
            min_items,
            max_items,
        } => {
            question.push_str(&format!(" any of: {}", options_text(options)));
            match (min_items, max_items) {
                (Some(min), Some(max)) => question.push_str(&format!(" min {min}, max {max}")),
                (Some(min), None) => question.push_str(&format!(" min {min}")),
                (None, Some(max)) => question.push_str(&format!(" max {max}")),
                (None, None) => {}
            }
        }
        _ => {}
    }
    if let Some(description) = spec.get("description").and_then(Value::as_str) {
        question.push_str(&format!(" — {description}"));
    }
    if let Some(default) = default {
        question.push_str(&format!(" (default: {})", display_value(default)));
    }
    question
}

/// Renders a numeric range for the question: `1..10`, `1..`, `..10`.
fn range_text(min: Option<f64>, max: Option<f64>) -> String {
    match (min, max) {
        (Some(min), Some(max)) => format!("{}..{}", fmt_bound(min), fmt_bound(max)),
        (Some(min), None) => format!("{}..", fmt_bound(min)),
        (None, Some(max)) => format!("..{}", fmt_bound(max)),
        (None, None) => String::new(),
    }
}

/// Formats a bound without a trailing `.0` for integral values.
fn fmt_bound(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_992.0 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

/// Renders enum options as `value` or `label (value)` when a label is present.
fn options_text(options: &[(String, String)]) -> String {
    options
        .iter()
        .map(|(value, label)| {
            if value == label {
                value.clone()
            } else {
                format!("{label} ({value})")
            }
        })
        .collect::<Vec<_>>()
        .join(" | ")
}

/// Renders a default for the question suffix.
fn display_value(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => number.to_string(),
        Value::Array(items) => items
            .iter()
            .map(display_value)
            .collect::<Vec<_>>()
            .join(", "),
        Value::Null => "null".to_string(),
        other => other.to_string(),
    }
}

/// Coerces one non-empty answer to the field's typed value.
fn coerce_answer(field: &Field, answer: &str) -> Result<Value, String> {
    let key = &field.key;
    match &field.kind {
        Kind::Text {
            format,
            min_len,
            max_len,
            pattern,
        } => {
            check_text(key, answer, *format, *min_len, *max_len, pattern.as_ref())?;
            Ok(Value::String(answer.to_string()))
        }
        Kind::Number { integer, min, max } => {
            let number = parse_number(key, answer, *integer)?;
            check_range(key, number, *min, *max)?;
            if *integer {
                Ok(Value::from(number as i64))
            } else {
                serde_json::Number::from_f64(number)
                    .map(Value::Number)
                    .ok_or_else(|| {
                        format!("field `{key}` answer `{answer}` is not a finite number")
                    })
            }
        }
        Kind::Boolean => match answer.to_ascii_lowercase().as_str() {
            "true" | "yes" | "y" | "1" => Ok(Value::Bool(true)),
            "false" | "no" | "n" | "0" => Ok(Value::Bool(false)),
            _ => Err(format!(
                "field `{key}` expects true/false, yes/no, y/n, or 1/0, got `{answer}`"
            )),
        },
        Kind::SingleSelect { options } => {
            let Some((value, _)) = find_option(options, answer) else {
                return Err(format!(
                    "field `{key}` answer `{answer}` is not one of: {}",
                    options_text(options)
                ));
            };
            Ok(Value::String(value.to_string()))
        }
        Kind::MultiSelect {
            options,
            min_items,
            max_items,
        } => {
            let mut selected: Vec<&str> = Vec::new();
            let tokens: Vec<&str> = match find_option(options, answer) {
                Some((value, _)) => vec![value],
                None => answer
                    .split(',')
                    .map(str::trim)
                    .filter(|token| !token.is_empty())
                    .collect(),
            };
            if tokens.is_empty() {
                return Err(format!(
                    "field `{key}` answer `{answer}` is not one of: {}",
                    options_text(options)
                ));
            }
            for token in tokens {
                let Some((value, _)) = find_option(options, token) else {
                    return Err(format!(
                        "field `{key}` answer `{token}` is not one of: {}",
                        options_text(options)
                    ));
                };
                if !selected.contains(&value) {
                    selected.push(value);
                }
            }
            check_selection_bounds(key, selected.len(), *min_items, *max_items)?;
            Ok(Value::Array(
                selected
                    .into_iter()
                    .map(|value| Value::String(value.to_string()))
                    .collect(),
            ))
        }
    }
}

/// Parses a numeric answer, requiring an integral value for `integer` fields.
fn parse_number(key: &str, answer: &str, integer: bool) -> Result<f64, String> {
    if integer {
        if let Ok(value) = answer.parse::<i64>() {
            return Ok(value as f64);
        }
        if let Ok(value) = answer.parse::<f64>()
            && value.is_finite()
            && value.fract() == 0.0
            && value.abs() <= 9_007_199_254_740_992.0
        {
            return Ok(value);
        }
        return Err(format!("field `{key}` expects an integer, got `{answer}`"));
    }
    answer
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())
        .ok_or_else(|| format!("field `{key}` expects a number, got `{answer}`"))
}

/// Range-checks a numeric value against inclusive bounds.
fn check_range(key: &str, value: f64, min: Option<f64>, max: Option<f64>) -> Result<(), String> {
    if let Some(min) = min
        && value < min
    {
        return Err(format!("field `{key}` must be at least {}", fmt_bound(min)));
    }
    if let Some(max) = max
        && value > max
    {
        return Err(format!("field `{key}` must be at most {}", fmt_bound(max)));
    }
    Ok(())
}

/// Validates one text answer against the field's format, length, and pattern constraints.
fn check_text(
    key: &str,
    value: &str,
    format: Option<TextFormat>,
    min_len: Option<usize>,
    max_len: Option<usize>,
    pattern: Option<&Regex>,
) -> Result<(), String> {
    let len = value.chars().count();
    if let Some(min) = min_len
        && len < min
    {
        return Err(format!("field `{key}` must be at least {min} characters"));
    }
    if let Some(max) = max_len
        && len > max
    {
        return Err(format!("field `{key}` must be at most {max} characters"));
    }
    if let Some(pattern) = pattern
        && !pattern.is_match(value)
    {
        return Err(format!(
            "field `{key}` does not match the required pattern `{}`",
            pattern.as_str()
        ));
    }
    if let Some(format) = format {
        let valid = match format {
            TextFormat::Email => is_email(value),
            TextFormat::Uri => url::Url::parse(value).is_ok(),
            TextFormat::Date => is_date(value),
            TextFormat::DateTime => is_date_time(value),
        };
        if !valid {
            return Err(format!("field `{key}` is not a valid {}", format.as_str()));
        }
    }
    Ok(())
}

/// Enforces a multi-select answer's option count.
fn check_selection_bounds(
    key: &str,
    count: usize,
    min_items: Option<usize>,
    max_items: Option<usize>,
) -> Result<(), String> {
    if let Some(min) = min_items
        && count < min
    {
        return Err(format!("field `{key}` needs at least {min} selections"));
    }
    if let Some(max) = max_items
        && count > max
    {
        return Err(format!("field `{key}` allows at most {max} selections"));
    }
    Ok(())
}

/// Finds an option by exact value or label (callers pass a trimmed answer).
fn find_option<'a>(options: &'a [(String, String)], answer: &str) -> Option<(&'a str, &'a str)> {
    options
        .iter()
        .find(|(value, label)| value == answer || label == answer)
        .map(|(value, label)| (value.as_str(), label.as_str()))
}

/// Default-does-not-match helper.
fn default_mismatch(key: &str, expected: &str) -> String {
    format!("elicitation field `{key}` default is not {expected}")
}

/// `email` shape check: exactly one `@` with non-empty sides.
fn is_email(value: &str) -> bool {
    let mut parts = value.split('@');
    let local = parts.next().unwrap_or_default();
    let domain = parts.next().unwrap_or_default();
    !local.is_empty() && !domain.is_empty() && parts.next().is_none()
}

/// `YYYY-MM-DD` shape check.
fn is_date(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| index == 4 || index == 7 || byte.is_ascii_digit())
}

/// RFC 3339 shape check: `YYYY-MM-DDTHH:MM:SS(Z|±HH:MM)`.
fn is_date_time(value: &str) -> bool {
    if !value.is_ascii() {
        return false;
    }
    let bytes = value.as_bytes();
    if bytes.len() < 20 || !is_date(&value[..10]) || (bytes[10] != b'T' && bytes[10] != b't') {
        return false;
    }
    let digits = |range: std::ops::Range<usize>| bytes[range].iter().all(u8::is_ascii_digit);
    if !(digits(11..13)
        && bytes[13] == b':'
        && digits(14..16)
        && bytes[16] == b':'
        && digits(17..19))
    {
        return false;
    }
    match bytes[19] {
        b'Z' | b'z' => bytes.len() == 20,
        b'+' | b'-' => bytes.len() == 25 && digits(20..22) && bytes[22] == b':' && digits(23..25),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{ElicitPlan, Kind, TextFormat, apply_answers, plan_elicitation};

    fn answers(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    /// Builds an answer list in the plan's actual field order (serde_json maps are sorted).
    fn answers_in_plan_order(plan: &ElicitPlan, values: &[(&str, &str)]) -> Vec<String> {
        plan.fields
            .iter()
            .map(|field| {
                values
                    .iter()
                    .find(|(key, _)| *key == field.key)
                    .map(|(_, value)| (*value).to_string())
                    .unwrap_or_default()
            })
            .collect()
    }

    #[test]
    fn plans_flat_primitive_schema_with_question_shape() {
        let params = json!({
            "message": "Please fill this in",
            "requestedSchema": {
                "type": "object",
                "required": ["name"],
                "properties": {
                    "name": {
                        "type": "string",
                        "title": "Full name",
                        "description": "As on your ID",
                        "pattern": "^[A-Z].*$"
                    },
                    "age": { "type": "integer", "minimum": 18 },
                    "score": { "type": "number", "minimum": 0, "maximum": 10 },
                    "newsletter": { "type": "boolean", "default": true },
                    "plan": {
                        "type": "string",
                        "oneOf": [
                            { "const": "free", "title": "Free" },
                            { "const": "pro", "title": "Pro" }
                        ]
                    },
                    "tags": {
                        "type": "array",
                        "items": { "enum": ["a", "b"], "enumNames": ["Option A", "Option B"] },
                        "minItems": 1,
                        "maxItems": 2
                    }
                }
            }
        });
        let plan = plan_elicitation(&params).expect("plan");
        assert_eq!(plan.message, "Please fill this in");
        assert_eq!(plan.fields.len(), 6);
        let field = |key: &str| {
            plan.fields
                .iter()
                .find(|field| field.key == key)
                .unwrap_or_else(|| panic!("missing field {key}"))
        };
        assert!(field("name").required);
        assert!(!field("age").required);
        assert_eq!(field("name").label, "Full name");
        assert_eq!(
            field("name").question,
            "[Full name] (string) — As on your ID"
        );
        assert_eq!(field("age").question, "[age] (integer 18..)");
        assert_eq!(field("score").question, "[score] (number 0..10)");
        assert_eq!(
            field("newsletter").question,
            "[newsletter] (boolean) (default: true)"
        );
        assert_eq!(
            field("plan").question,
            "[plan] (string) one of: Free (free) | Pro (pro)"
        );
        assert_eq!(
            field("tags").question,
            "[tags] (array) any of: Option A (a) | Option B (b) min 1, max 2"
        );
    }

    #[test]
    fn flat_fallback_skips_schema_keywords() {
        let params = json!({
            "message": "Fill",
            "requestedSchema": { "ok": { "type": "boolean" } }
        });
        let plan = plan_elicitation(&params).expect("plan");
        assert_eq!(plan.fields.len(), 1);
        assert_eq!(plan.fields[0].key, "ok");
    }

    #[test]
    fn applies_typed_answers_defaults_and_omissions() {
        let plan = ElicitPlan {
            message: "x".to_string(),
            fields: vec![
                field(
                    "name",
                    Kind::Text {
                        format: None,
                        min_len: None,
                        max_len: None,
                        pattern: None,
                    },
                    true,
                    None,
                ),
                field(
                    "age",
                    Kind::Number {
                        integer: true,
                        min: Some(18.0),
                        max: None,
                    },
                    true,
                    None,
                ),
                field("ok", Kind::Boolean, false, None),
                field(
                    "plan",
                    Kind::SingleSelect {
                        options: vec![("free".into(), "Free".into()), ("pro".into(), "Pro".into())],
                    },
                    false,
                    None,
                ),
                field(
                    "tags",
                    Kind::MultiSelect {
                        options: vec![("a".into(), "A".into()), ("b".into(), "B".into())],
                        min_items: None,
                        max_items: None,
                    },
                    false,
                    None,
                ),
                field(
                    "theme",
                    Kind::Text {
                        format: None,
                        min_len: None,
                        max_len: None,
                        pattern: None,
                    },
                    false,
                    Some(json!("dark")),
                ),
                field(
                    "note",
                    Kind::Text {
                        format: None,
                        min_len: None,
                        max_len: None,
                        pattern: None,
                    },
                    false,
                    None,
                ),
            ],
        };
        let content = apply_answers(
            &plan,
            &answers(&["Monalisa", "30", "yes", "Pro", "a, b", "", ""]),
        )
        .expect("accepted");
        assert_eq!(
            content,
            json!({
                "name": "Monalisa",
                "age": 30,
                "ok": true,
                "plan": "pro",
                "tags": ["a", "b"],
                "theme": "dark"
            })
        );
    }

    #[test]
    fn applies_legacy_enum_names_and_dedupes_multi_select() {
        let plan = plan_elicitation(&json!({
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "color": { "type": "string", "enum": ["#FF0000", "#00FF00"], "enumNames": ["Red", "Green"] },
                    "tags": { "type": "array", "items": { "enum": ["a", "b", "c"] } }
                }
            }
        }))
        .expect("plan");
        assert_eq!(
            plan.fields[0].question,
            "[color] (string) one of: Red (#FF0000) | Green (#00FF00)"
        );
        let content = apply_answers(&plan, &answers(&["Green", "a, b, a"])).expect("accepted");
        assert_eq!(content, json!({ "color": "#00FF00", "tags": ["a", "b"] }));
    }

    #[test]
    fn validation_failures_name_the_field() {
        let plan = plan_elicitation(&json!({
            "requestedSchema": {
                "type": "object",
                "required": ["name", "age", "email"],
                "properties": {
                    "name": { "type": "string" },
                    "age": { "type": "integer", "minimum": 18 },
                    "email": { "type": "string", "format": "email" }
                }
            }
        }))
        .expect("plan");
        let err = apply_answers(&plan, &answers(&["", "", ""])).expect_err("required");
        assert!(err.contains("required field"), "{err}");
        assert!(err.contains("was not answered"), "{err}");
        let err = apply_answers(
            &plan,
            &answers_in_plan_order(&plan, &[("name", "N"), ("age", "abc"), ("email", "a@b")]),
        )
        .expect_err("integer");
        assert!(err.contains("`age`"), "{err}");
        let err = apply_answers(
            &plan,
            &answers_in_plan_order(&plan, &[("name", "N"), ("age", "17"), ("email", "a@b")]),
        )
        .expect_err("minimum");
        assert!(err.contains("at least 18"), "{err}");
        let err = apply_answers(
            &plan,
            &answers_in_plan_order(&plan, &[("name", "N"), ("age", "30"), ("email", "nope")]),
        )
        .expect_err("email");
        assert!(err.contains("valid email"), "{err}");
        // Every required field answered: all three are submitted.
        assert!(
            apply_answers(
                &plan,
                &answers_in_plan_order(&plan, &[("name", "N"), ("age", "30"), ("email", "a@b")])
            )
            .is_ok()
        );
    }

    #[test]
    fn unsupportable_schemas_decline_with_reasons() {
        let nested = json!({
            "requestedSchema": {
                "type": "object",
                "properties": { "user": { "type": "object", "properties": { "id": { "type": "string" } } } }
            }
        });
        let err = plan_elicitation(&nested).expect_err("nested object");
        assert!(err.contains("`user`") && err.contains("object"), "{err}");

        let array = json!({
            "requestedSchema": {
                "type": "object",
                "properties": { "tags": { "type": "array", "items": { "type": "string" } } }
            }
        });
        let err = plan_elicitation(&array).expect_err("non-enum array");
        assert!(err.contains("`tags`"), "{err}");

        let format = json!({
            "requestedSchema": {
                "type": "object",
                "properties": { "when": { "type": "string", "format": "uuid" } }
            }
        });
        let err = plan_elicitation(&format).expect_err("unknown format");
        assert!(err.contains("`when`") && err.contains("uuid"), "{err}");

        let pattern = json!({
            "requestedSchema": {
                "type": "object",
                "properties": { "value": { "type": "string", "pattern": "(" } }
            }
        });
        let err = plan_elicitation(&pattern).expect_err("broken pattern");
        assert!(
            err.contains("`value`") && err.contains("does not compile"),
            "{err}"
        );
    }

    #[test]
    fn format_shape_checks() {
        let plan = plan_elicitation(&json!({
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "when": { "type": "string", "format": "date-time" },
                    "day": { "type": "string", "format": "date" },
                    "site": { "type": "string", "format": "uri" }
                }
            }
        }))
        .expect("plan");
        let valid = |when: &str, day: &str, site: &str| {
            answers_in_plan_order(&plan, &[("when", when), ("day", day), ("site", site)])
        };
        assert!(
            apply_answers(
                &plan,
                &valid("2025-11-25T10:00:00Z", "2025-11-25", "https://example.com")
            )
            .is_ok()
        );
        assert!(
            apply_answers(
                &plan,
                &valid("2025-11-25 10:00:00", "2025-11-25", "https://example.com")
            )
            .is_err()
        );
        assert!(
            apply_answers(
                &plan,
                &valid("2025-11-25T10:00:00Z", "25-11-2025", "https://example.com")
            )
            .is_err()
        );
        assert!(
            apply_answers(
                &plan,
                &valid("2025-11-25T10:00:00Z", "2025-11-25", "/relative")
            )
            .is_err()
        );
    }

    #[test]
    fn text_format_enum_is_stable() {
        assert_eq!(TextFormat::DateTime.as_str(), "date-time");
    }

    fn field(
        key: &str,
        kind: Kind,
        required: bool,
        default: Option<serde_json::Value>,
    ) -> super::Field {
        super::Field {
            key: key.to_string(),
            label: key.to_string(),
            kind,
            question: String::new(),
            default,
            required,
        }
    }
}
