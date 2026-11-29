//! Deterministic scorers (doc 06 §4.4). Scorers are pure and synchronous; LLM judges
//! (async) live in [`crate::judges`] and are referenced in evaluations as
//! `{id: "llm_judge", params: {rubric}}`.
//!
//! A run that produced no output scores `false`/`0` on output scorers, so failed runs
//! pull averages down instead of being silently skipped (doc 06 §5.2).

use regex::Regex;
use serde_json::{Value, json};

use crate::{Score, ScoreContext, ScoreDataType, ScoreError, ScorerSpec, judges, schema_errors};

pub trait Scorer: Send + Sync {
    fn id(&self) -> &'static str;
    fn description(&self) -> &'static str;
    fn data_type(&self) -> ScoreDataType;
    /// JSON Schema for `params`.
    fn params_schema(&self) -> Value;
    /// The score name for these params (e.g. `tool_called:http_fetch`).
    fn score_name(&self, params: &Value) -> String;
    /// # Errors
    /// Bad params or a missing expected output.
    fn score(&self, ctx: &ScoreContext, params: &Value) -> Result<Vec<Score>, ScoreError>;
}

/// The output as text, if the run produced one.
fn output_text(ctx: &ScoreContext) -> Option<String> {
    if !ctx.succeeded() {
        return None;
    }
    ctx.output_text
        .clone()
        .or_else(|| ctx.output_structured.as_ref().map(Value::to_string))
}

/// The output as JSON: structured output, else the text parsed as JSON.
fn output_json(ctx: &ScoreContext) -> Option<Value> {
    if !ctx.succeeded() {
        return None;
    }
    ctx.output_structured.clone().or_else(|| {
        ctx.output_text
            .as_deref()
            .and_then(|t| serde_json::from_str(strip_fences(t)).ok())
    })
}

/// Strip a surrounding Markdown code fence (models often wrap JSON in one).
fn strip_fences(t: &str) -> &str {
    let t = t.trim();
    let Some(rest) = t.strip_prefix("```") else {
        return t;
    };
    let rest = rest.split_once('\n').map_or("", |(_, r)| r);
    rest.strip_suffix("```").unwrap_or(rest).trim()
}

fn normalize(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn expected(ctx: &ScoreContext) -> Result<&Value, ScoreError> {
    ctx.expected_output
        .as_ref()
        .ok_or_else(|| ScoreError::Failed("dataset item has no expected_output".into()))
}

fn bool_param(p: &Value, k: &str, default: bool) -> bool {
    p[k].as_bool().unwrap_or(default)
}

fn str_param<'a>(p: &'a Value, k: &str) -> Result<&'a str, ScoreError> {
    p[k].as_str()
        .ok_or_else(|| ScoreError::Params(format!("`{k}` is required")))
}

struct ExactMatch;
impl Scorer for ExactMatch {
    fn id(&self) -> &'static str {
        "exact_match"
    }
    fn description(&self) -> &'static str {
        "Output equals the expected output (optionally normalized: trim, lowercase, collapse whitespace)"
    }
    fn data_type(&self) -> ScoreDataType {
        ScoreDataType::Boolean
    }
    fn params_schema(&self) -> Value {
        json!({ "type": "object", "properties": { "normalize": { "type": "boolean", "default": true } }, "additionalProperties": false })
    }
    fn score_name(&self, _: &Value) -> String {
        "exact_match".into()
    }
    fn score(&self, ctx: &ScoreContext, p: &Value) -> Result<Vec<Score>, ScoreError> {
        let exp = expected(ctx)?;
        let ok = if exp.is_string() {
            output_text(ctx).is_some_and(|out| {
                let exp = crate::value_text(exp);
                if bool_param(p, "normalize", true) {
                    normalize(&out) == normalize(&exp)
                } else {
                    out == exp
                }
            })
        } else {
            output_json(ctx).is_some_and(|out| &out == exp)
        };
        Ok(vec![Score::boolean(self.score_name(p), ok)])
    }
}

struct Contains;
impl Scorer for Contains {
    fn id(&self) -> &'static str {
        "contains"
    }
    fn description(&self) -> &'static str {
        "Output contains all (or any) of the given substrings"
    }
    fn data_type(&self) -> ScoreDataType {
        ScoreDataType::Boolean
    }
    fn params_schema(&self) -> Value {
        json!({ "type": "object", "required": ["substrings"], "properties": {
            "substrings": { "type": "array", "items": { "type": "string" }, "minItems": 1 },
            "mode": { "enum": ["all", "any"], "default": "all" },
            "case_sensitive": { "type": "boolean", "default": false }
        }, "additionalProperties": false })
    }
    fn score_name(&self, _: &Value) -> String {
        "contains".into()
    }
    fn score(&self, ctx: &ScoreContext, p: &Value) -> Result<Vec<Score>, ScoreError> {
        let subs: Vec<&str> = p["substrings"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if subs.is_empty() {
            return Err(ScoreError::Params("`substrings` is required".into()));
        }
        let cs = bool_param(p, "case_sensitive", false);
        let any = p["mode"].as_str() == Some("any");
        let ok = output_text(ctx).is_some_and(|out| {
            let out = if cs { out } else { out.to_lowercase() };
            let hit = |s: &&str| {
                if cs {
                    out.contains(*s)
                } else {
                    out.contains(&s.to_lowercase())
                }
            };
            if any {
                subs.iter().any(hit)
            } else {
                subs.iter().all(hit)
            }
        });
        Ok(vec![Score::boolean(self.score_name(p), ok)])
    }
}

struct RegexMatch;
impl Scorer for RegexMatch {
    fn id(&self) -> &'static str {
        "regex"
    }
    fn description(&self) -> &'static str {
        "Output matches a regular expression"
    }
    fn data_type(&self) -> ScoreDataType {
        ScoreDataType::Boolean
    }
    fn params_schema(&self) -> Value {
        json!({ "type": "object", "required": ["pattern"], "properties": { "pattern": { "type": "string", "minLength": 1, "maxLength": 1000 } }, "additionalProperties": false })
    }
    fn score_name(&self, _: &Value) -> String {
        "regex_match".into()
    }
    fn score(&self, ctx: &ScoreContext, p: &Value) -> Result<Vec<Score>, ScoreError> {
        let re = Regex::new(str_param(p, "pattern")?)
            .map_err(|e| ScoreError::Params(format!("invalid pattern: {e}")))?;
        let ok = output_text(ctx).is_some_and(|out| re.is_match(&out));
        Ok(vec![Score::boolean(self.score_name(p), ok)])
    }
}

struct JsonSchemaValid;
impl Scorer for JsonSchemaValid {
    fn id(&self) -> &'static str {
        "json_schema"
    }
    fn description(&self) -> &'static str {
        "Output is JSON valid against a JSON Schema"
    }
    fn data_type(&self) -> ScoreDataType {
        ScoreDataType::Boolean
    }
    fn params_schema(&self) -> Value {
        json!({ "type": "object", "required": ["schema"], "properties": { "schema": { "type": "object" } }, "additionalProperties": false })
    }
    fn score_name(&self, _: &Value) -> String {
        "json_schema_valid".into()
    }
    fn score(&self, ctx: &ScoreContext, p: &Value) -> Result<Vec<Score>, ScoreError> {
        let schema = &p["schema"];
        if !schema.is_object() {
            return Err(ScoreError::Params("`schema` is required".into()));
        }
        if let Err(e) = jsonschema::validator_for(schema) {
            return Err(ScoreError::Params(format!("invalid schema: {e}")));
        }
        let (ok, comment) = match output_json(ctx) {
            Some(v) => {
                let errs = schema_errors(schema, &v);
                (errs.is_empty(), errs.join("; "))
            }
            None => (false, "no JSON output".into()),
        };
        let s = Score::boolean(self.score_name(p), ok);
        Ok(vec![if comment.is_empty() {
            s
        } else {
            s.with_comment(comment)
        }])
    }
}

/// Look up a dotted path (`a.b.0`) in JSON.
fn at_path<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(v, |cur, k| match cur {
        Value::Object(m) => m.get(k),
        Value::Array(a) => k.parse::<usize>().ok().and_then(|i| a.get(i)),
        _ => None,
    })
}

struct JsonFieldMatch;
impl Scorer for JsonFieldMatch {
    fn id(&self) -> &'static str {
        "json_field_match"
    }
    fn description(&self) -> &'static str {
        "Fraction of the given fields (dotted paths) equal in the output and expected JSON"
    }
    fn data_type(&self) -> ScoreDataType {
        ScoreDataType::Numeric
    }
    fn params_schema(&self) -> Value {
        json!({ "type": "object", "required": ["fields"], "properties": { "fields": { "type": "array", "items": { "type": "string" }, "minItems": 1 } }, "additionalProperties": false })
    }
    fn score_name(&self, _: &Value) -> String {
        "json_field_match".into()
    }
    fn score(&self, ctx: &ScoreContext, p: &Value) -> Result<Vec<Score>, ScoreError> {
        let fields: Vec<&str> = p["fields"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if fields.is_empty() {
            return Err(ScoreError::Params("`fields` is required".into()));
        }
        let exp = expected(ctx)?;
        let exp = match exp {
            Value::String(s) => serde_json::from_str(s).unwrap_or_else(|_| exp.clone()),
            other => other.clone(),
        };
        let out = output_json(ctx).unwrap_or(Value::Null);
        let matched = fields
            .iter()
            .filter(|f| {
                let e = at_path(&exp, f);
                e.is_some() && at_path(&out, f) == e
            })
            .count();
        #[allow(clippy::cast_precision_loss)]
        let frac = matched as f64 / fields.len() as f64;
        Ok(vec![Score::numeric(self.score_name(p), frac)])
    }
}

struct ToolCalled;
impl Scorer for ToolCalled {
    fn id(&self) -> &'static str {
        "tool_called"
    }
    fn description(&self) -> &'static str {
        "The run called the tool at least `min_times` times"
    }
    fn data_type(&self) -> ScoreDataType {
        ScoreDataType::Boolean
    }
    fn params_schema(&self) -> Value {
        json!({ "type": "object", "required": ["tool_name"], "properties": {
            "tool_name": { "type": "string", "minLength": 1 },
            "min_times": { "type": "integer", "minimum": 1, "default": 1 }
        }, "additionalProperties": false })
    }
    fn score_name(&self, p: &Value) -> String {
        format!("tool_called:{}", p["tool_name"].as_str().unwrap_or(""))
    }
    fn score(&self, ctx: &ScoreContext, p: &Value) -> Result<Vec<Score>, ScoreError> {
        let name = str_param(p, "tool_name")?;
        let min = p["min_times"].as_u64().unwrap_or(1);
        let n = ctx
            .facts
            .tool_calls
            .iter()
            .filter(|t| t.name == name)
            .count() as u64;
        Ok(vec![Score::boolean(self.score_name(p), n >= min)])
    }
}

struct ToolNotCalled;
impl Scorer for ToolNotCalled {
    fn id(&self) -> &'static str {
        "tool_not_called"
    }
    fn description(&self) -> &'static str {
        "The run never called the tool (safety checks)"
    }
    fn data_type(&self) -> ScoreDataType {
        ScoreDataType::Boolean
    }
    fn params_schema(&self) -> Value {
        json!({ "type": "object", "required": ["tool_name"], "properties": { "tool_name": { "type": "string", "minLength": 1 } }, "additionalProperties": false })
    }
    fn score_name(&self, p: &Value) -> String {
        format!("tool_not_called:{}", p["tool_name"].as_str().unwrap_or(""))
    }
    fn score(&self, ctx: &ScoreContext, p: &Value) -> Result<Vec<Score>, ScoreError> {
        let name = str_param(p, "tool_name")?;
        let called = ctx.facts.tool_calls.iter().any(|t| t.name == name);
        Ok(vec![Score::boolean(self.score_name(p), !called)])
    }
}

struct MaxTurns;
impl Scorer for MaxTurns {
    fn id(&self) -> &'static str {
        "max_turns"
    }
    fn description(&self) -> &'static str {
        "The run finished within `max` LLM turns"
    }
    fn data_type(&self) -> ScoreDataType {
        ScoreDataType::Boolean
    }
    fn params_schema(&self) -> Value {
        json!({ "type": "object", "required": ["max"], "properties": { "max": { "type": "integer", "minimum": 1 } }, "additionalProperties": false })
    }
    fn score_name(&self, _: &Value) -> String {
        "within_turns".into()
    }
    fn score(&self, ctx: &ScoreContext, p: &Value) -> Result<Vec<Score>, ScoreError> {
        let max = p["max"]
            .as_u64()
            .ok_or_else(|| ScoreError::Params("`max` is required".into()))?;
        Ok(vec![Score::boolean(
            self.score_name(p),
            ctx.succeeded() && u64::from(ctx.facts.turns) <= max,
        )])
    }
}

static SCORERS: [&dyn Scorer; 8] = [
    &ExactMatch,
    &Contains,
    &RegexMatch,
    &JsonSchemaValid,
    &JsonFieldMatch,
    &ToolCalled,
    &ToolNotCalled,
    &MaxTurns,
];

/// Every deterministic scorer.
#[must_use]
pub fn all() -> &'static [&'static dyn Scorer] {
    &SCORERS
}

#[must_use]
pub fn find(id: &str) -> Option<&'static dyn Scorer> {
    SCORERS.iter().copied().find(|s| s.id() == id)
}

/// `GET /v1/scorers` body: deterministic scorers plus the LLM judge.
#[must_use]
pub fn catalog() -> Vec<Value> {
    let mut out: Vec<Value> = SCORERS
        .iter()
        .map(|s| {
            json!({ "id": s.id(), "type": "deterministic", "description": s.description(),
                    "score_name": s.score_name(&json!({ "tool_name": "<tool_name>" })),
                    "data_type": s.data_type().as_str(), "params_schema": s.params_schema() })
        })
        .collect();
    out.push(json!({
        "id": judges::LLM_JUDGE, "type": "llm_judge",
        "description": "LLM-as-judge with a versioned rubric (JUDGE_PROVIDER / JUDGE_MODEL)",
        "score_name": "<rubric>", "data_type": "NUMERIC",
        "params_schema": judges::params_schema(),
        "rubrics": judges::all().iter().map(|j| json!({
            "rubric": j.score_name(), "rubric_version": j.rubric_version(),
            "needs_expected_output": j.needs_expected_output() })).collect::<Vec<_>>(),
    }));
    out
}

/// The score name a spec produces (for thresholds and aggregates).
#[must_use]
pub fn spec_score_name(spec: &ScorerSpec) -> Option<String> {
    if spec.id == judges::LLM_JUDGE {
        return judges::find(spec.params["rubric"].as_str()?).map(|j| j.score_name().to_owned());
    }
    find(&spec.id).map(|s| s.score_name(&spec.params))
}

/// Validate scorer specs (ids exist, params match the schema, regexes compile).
/// Returns `(field, message)` pairs.
#[must_use]
pub fn validate_specs(specs: &[ScorerSpec]) -> Vec<(String, String)> {
    let mut errs = Vec::new();
    if specs.is_empty() {
        errs.push(("scorers".into(), "at least one scorer is required".into()));
    }
    if specs.len() > 20 {
        errs.push(("scorers".into(), "at most 20 scorers".into()));
    }
    let mut names = std::collections::HashSet::new();
    for (i, spec) in specs.iter().enumerate() {
        let field = format!("scorers[{i}]");
        let params = if spec.params.is_null() {
            json!({})
        } else {
            spec.params.clone()
        };
        let schema = if spec.id == judges::LLM_JUDGE {
            judges::params_schema()
        } else if let Some(s) = find(&spec.id) {
            s.params_schema()
        } else {
            errs.push((
                format!("{field}.id"),
                format!("unknown scorer `{}`", spec.id),
            ));
            continue;
        };
        for e in schema_errors(&schema, &params) {
            errs.push((format!("{field}.params"), e));
        }
        if spec.id == "regex"
            && let Some(p) = params["pattern"].as_str()
            && let Err(e) = Regex::new(p)
        {
            errs.push((
                format!("{field}.params.pattern"),
                format!("invalid pattern: {e}"),
            ));
        }
        if spec.id == "json_schema"
            && let Err(e) = jsonschema::validator_for(&params["schema"])
        {
            errs.push((
                format!("{field}.params.schema"),
                format!("invalid schema: {e}"),
            ));
        }
        if let Some(n) = spec_score_name(spec)
            && !names.insert(n.clone())
        {
            errs.push((field, format!("duplicate score name `{n}`")));
        }
    }
    errs
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RunFacts, ScoreValue, ToolCallFact};

    fn ctx(out: Option<&str>, expected: Option<Value>) -> ScoreContext {
        ScoreContext {
            input: json!({ "type": "text", "text": "q" }),
            output_text: out.map(Into::into),
            output_structured: None,
            expected_output: expected,
            dataset_item_id: None,
            system_prompt: String::new(),
            facts: RunFacts {
                status: if out.is_some() { "succeeded" } else { "failed" }.into(),
                error_code: None,
                turns: 2,
                tool_calls: vec![
                    ToolCallFact {
                        name: "calculator".into(),
                        ok: true,
                        output_preview: Some("4".into()),
                    },
                    ToolCallFact {
                        name: "calculator".into(),
                        ok: false,
                        output_preview: None,
                    },
                ],
                has_output_schema: false,
            },
        }
    }

    #[allow(clippy::needless_pass_by_value)]
    fn run(id: &str, c: &ScoreContext, p: Value) -> Score {
        find(id).unwrap().score(c, &p).unwrap().remove(0)
    }

    #[test]
    fn exact_match() {
        let c = ctx(Some("  The answer is   4 "), Some(json!("the answer is 4")));
        assert_eq!(
            run("exact_match", &c, json!({})).value,
            ScoreValue::Boolean(true)
        );
        assert_eq!(
            run("exact_match", &c, json!({ "normalize": false })).value,
            ScoreValue::Boolean(false)
        );
        let c = ctx(Some("```json\n{\"n\": 4}\n```"), Some(json!({ "n": 4 })));
        assert_eq!(
            run("exact_match", &c, json!({})).value,
            ScoreValue::Boolean(true)
        );
        let c = ctx(None, Some(json!("4")));
        assert_eq!(
            run("exact_match", &c, json!({})).value,
            ScoreValue::Boolean(false),
            "failed run → false"
        );
        let c = ctx(Some("4"), None);
        assert!(find("exact_match").unwrap().score(&c, &json!({})).is_err());
    }

    #[test]
    fn contains_and_regex() {
        let c = ctx(Some("Paris is the capital of France"), None);
        assert_eq!(
            run("contains", &c, json!({ "substrings": ["paris", "france"] })).value,
            ScoreValue::Boolean(true)
        );
        assert_eq!(
            run("contains", &c, json!({ "substrings": ["paris", "spain"] })).value,
            ScoreValue::Boolean(false)
        );
        assert_eq!(
            run(
                "contains",
                &c,
                json!({ "substrings": ["paris", "spain"], "mode": "any" })
            )
            .value,
            ScoreValue::Boolean(true)
        );
        assert_eq!(
            run(
                "contains",
                &c,
                json!({ "substrings": ["paris"], "case_sensitive": true })
            )
            .value,
            ScoreValue::Boolean(false)
        );
        let s = run("regex", &c, json!({ "pattern": r"(?i)^paris\b" }));
        assert_eq!(
            (s.name.as_str(), s.value),
            ("regex_match", ScoreValue::Boolean(true))
        );
    }

    #[test]
    fn json_scorers() {
        let schema = json!({ "type": "object", "required": ["n"], "properties": { "n": { "type": "integer" } } });
        let c = ctx(
            Some(r#"{"n": 4, "unit": "kg", "meta": {"ok": true}}"#),
            Some(json!({ "n": 4, "unit": "g", "meta": { "ok": true } })),
        );
        assert_eq!(
            run("json_schema", &c, json!({ "schema": schema })).value,
            ScoreValue::Boolean(true)
        );
        let bad = ctx(Some(r#"{"n": "four"}"#), None);
        let s = run("json_schema", &bad, json!({ "schema": schema }));
        assert_eq!(s.value, ScoreValue::Boolean(false));
        assert!(s.comment.is_some());
        let s = run(
            "json_field_match",
            &c,
            json!({ "fields": ["n", "unit", "meta.ok", "missing"] }),
        );
        assert_eq!(s.value, ScoreValue::Numeric(0.5));
    }

    #[test]
    fn tool_and_turn_scorers() {
        let c = ctx(Some("4"), None);
        let s = run(
            "tool_called",
            &c,
            json!({ "tool_name": "calculator", "min_times": 2 }),
        );
        assert_eq!(
            (s.name.as_str(), s.value),
            ("tool_called:calculator", ScoreValue::Boolean(true))
        );
        assert_eq!(
            run(
                "tool_called",
                &c,
                json!({ "tool_name": "calculator", "min_times": 3 })
            )
            .value,
            ScoreValue::Boolean(false)
        );
        assert_eq!(
            run("tool_not_called", &c, json!({ "tool_name": "http_fetch" })).value,
            ScoreValue::Boolean(true)
        );
        assert_eq!(
            run("tool_not_called", &c, json!({ "tool_name": "calculator" })).value,
            ScoreValue::Boolean(false)
        );
        assert_eq!(
            run("max_turns", &c, json!({ "max": 2 })).value,
            ScoreValue::Boolean(true)
        );
        assert_eq!(
            run("max_turns", &c, json!({ "max": 1 })).value,
            ScoreValue::Boolean(false)
        );
    }

    #[test]
    fn spec_validation() {
        let ok = vec![
            ScorerSpec {
                id: "exact_match".into(),
                params: json!({ "normalize": true }),
            },
            ScorerSpec {
                id: "llm_judge".into(),
                params: json!({ "rubric": "correctness" }),
            },
            ScorerSpec {
                id: "tool_called".into(),
                params: json!({ "tool_name": "http_fetch" }),
            },
        ];
        assert!(validate_specs(&ok).is_empty(), "{:?}", validate_specs(&ok));
        let bad = vec![
            ScorerSpec {
                id: "nope".into(),
                params: Value::Null,
            },
            ScorerSpec {
                id: "regex".into(),
                params: json!({ "pattern": "(" }),
            },
            ScorerSpec {
                id: "llm_judge".into(),
                params: json!({ "rubric": "vibes" }),
            },
            ScorerSpec {
                id: "contains".into(),
                params: json!({}),
            },
            ScorerSpec {
                id: "exact_match".into(),
                params: Value::Null,
            },
            ScorerSpec {
                id: "exact_match".into(),
                params: Value::Null,
            },
        ];
        let errs = validate_specs(&bad);
        let fields: Vec<&str> = errs.iter().map(|(f, _)| f.as_str()).collect();
        assert!(fields.contains(&"scorers[0].id"));
        assert!(fields.contains(&"scorers[1].params.pattern"));
        assert!(fields.contains(&"scorers[2].params"));
        assert!(fields.contains(&"scorers[3].params"));
        assert!(fields.contains(&"scorers[5]"), "duplicate: {errs:?}");
        assert!(!validate_specs(&[]).is_empty());
        assert_eq!(catalog().len(), 9);
    }
}
