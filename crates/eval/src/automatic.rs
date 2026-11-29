//! Automatic scores attached to every terminal run (doc 06 §4.1).

use platform_core::scores::Score;

use crate::RunFacts;

/// Score names produced here (registered as score configs at bootstrap).
pub const NAMES: [&str; 7] = [
    "run_success",
    "terminal_status",
    "error_code",
    "tool_error_rate",
    "turns",
    "limit_hit",
    "output_schema_valid",
];

/// Which limit (if any) ended the run.
#[must_use]
pub fn limit_hit(f: &RunFacts) -> &'static str {
    if f.status == "timed_out" {
        return "timeout";
    }
    match f.error_code.as_deref() {
        Some("limit_turns") => "turns",
        Some("limit_tokens") => "tokens",
        Some("limit_tool_calls") => "tool_calls",
        Some("limit_cost") => "cost",
        Some("timeout") => "timeout",
        _ => "none",
    }
}

/// The automatic scores for a terminal run.
#[must_use]
pub fn scores(f: &RunFacts) -> Vec<Score> {
    let mut out = vec![
        Score::boolean("run_success", f.status == "succeeded"),
        Score::categorical("terminal_status", f.status.clone()),
        Score::categorical(
            "error_code",
            f.error_code.clone().unwrap_or_else(|| "none".into()),
        ),
    ];
    if !f.tool_calls.is_empty() {
        let failed = f.tool_calls.iter().filter(|t| !t.ok).count();
        #[allow(clippy::cast_precision_loss)]
        out.push(Score::numeric(
            "tool_error_rate",
            failed as f64 / f.tool_calls.len() as f64,
        ));
    }
    out.push(Score::numeric("turns", f64::from(f.turns)));
    out.push(Score::categorical("limit_hit", limit_hit(f)));
    if f.has_output_schema {
        // Valid when the run produced a schema-conforming answer; invalid when it failed
        // on the schema; unknown (omitted) when it failed for another reason.
        if f.status == "succeeded" {
            out.push(Score::boolean("output_schema_valid", true));
        } else if f.error_code.as_deref() == Some("output_invalid") {
            out.push(Score::boolean("output_schema_valid", false));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ScoreValue, ToolCallFact};

    fn facts(status: &str, code: Option<&str>) -> RunFacts {
        RunFacts {
            status: status.into(),
            error_code: code.map(Into::into),
            turns: 3,
            tool_calls: vec![],
            has_output_schema: false,
        }
    }

    fn get<'a>(s: &'a [Score], n: &str) -> Option<&'a ScoreValue> {
        s.iter().find(|x| x.name == n).map(|x| &x.value)
    }

    #[test]
    fn succeeded_run() {
        let mut f = facts("succeeded", None);
        f.tool_calls = vec![
            ToolCallFact {
                name: "a".into(),
                ok: true,
                output_preview: None,
            },
            ToolCallFact {
                name: "a".into(),
                ok: false,
                output_preview: None,
            },
        ];
        f.has_output_schema = true;
        let s = scores(&f);
        assert_eq!(get(&s, "run_success"), Some(&ScoreValue::Boolean(true)));
        assert_eq!(
            get(&s, "error_code"),
            Some(&ScoreValue::Categorical("none".into()))
        );
        assert_eq!(get(&s, "tool_error_rate"), Some(&ScoreValue::Numeric(0.5)));
        assert_eq!(get(&s, "turns"), Some(&ScoreValue::Numeric(3.0)));
        assert_eq!(
            get(&s, "limit_hit"),
            Some(&ScoreValue::Categorical("none".into()))
        );
        assert_eq!(
            get(&s, "output_schema_valid"),
            Some(&ScoreValue::Boolean(true))
        );
    }

    #[test]
    fn failures_and_limits() {
        let s = scores(&facts("failed", Some("limit_tool_calls")));
        assert_eq!(get(&s, "run_success"), Some(&ScoreValue::Boolean(false)));
        assert_eq!(
            get(&s, "terminal_status"),
            Some(&ScoreValue::Categorical("failed".into()))
        );
        assert_eq!(
            get(&s, "limit_hit"),
            Some(&ScoreValue::Categorical("tool_calls".into()))
        );
        assert!(
            get(&s, "tool_error_rate").is_none(),
            "omitted without tool calls"
        );
        assert!(get(&s, "output_schema_valid").is_none());
        assert_eq!(limit_hit(&facts("timed_out", Some("timeout"))), "timeout");
        assert_eq!(limit_hit(&facts("failed", Some("limit_cost"))), "cost");

        let mut f = facts("failed", Some("output_invalid"));
        f.has_output_schema = true;
        assert_eq!(
            get(&scores(&f), "output_schema_valid"),
            Some(&ScoreValue::Boolean(false))
        );
        let mut f = facts("failed", Some("llm_unavailable"));
        f.has_output_schema = true;
        assert!(get(&scores(&f), "output_schema_valid").is_none());
    }
}
