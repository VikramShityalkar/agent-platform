//! Score values shared by the worker (automatic scores, scorers, judges), the API
//! (feedback) and the Langfuse client (doc 06 §4).

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Langfuse score data types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ScoreDataType {
    Numeric,
    Categorical,
    Boolean,
}

impl ScoreDataType {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Numeric => "NUMERIC",
            Self::Categorical => "CATEGORICAL",
            Self::Boolean => "BOOLEAN",
        }
    }
}

/// One score value.
#[derive(Debug, Clone, PartialEq)]
pub enum ScoreValue {
    Numeric(f64),
    Categorical(String),
    Boolean(bool),
}

impl ScoreValue {
    #[must_use]
    pub fn data_type(&self) -> ScoreDataType {
        match self {
            Self::Numeric(_) => ScoreDataType::Numeric,
            Self::Categorical(_) => ScoreDataType::Categorical,
            Self::Boolean(_) => ScoreDataType::Boolean,
        }
    }

    /// Numeric view used for aggregates (booleans → 0/1; categories → none).
    #[must_use]
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Numeric(n) => Some(*n),
            Self::Boolean(b) => Some(if *b { 1.0 } else { 0.0 }),
            Self::Categorical(_) => None,
        }
    }

    /// Local JSON form (`evaluation_items.scores`, `feedback.value`).
    #[must_use]
    pub fn to_json(&self) -> Value {
        match self {
            Self::Numeric(n) => json!(n),
            Self::Categorical(s) => json!(s),
            Self::Boolean(b) => json!(b),
        }
    }

    /// Langfuse `value` field: booleans are sent as 1/0 (verified, M6 spike #12).
    #[must_use]
    pub fn to_langfuse(&self) -> Value {
        match self {
            Self::Boolean(b) => json!(if *b { 1 } else { 0 }),
            other => other.to_json(),
        }
    }
}

/// A named score with an optional comment and metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct Score {
    pub name: String,
    pub value: ScoreValue,
    pub comment: Option<String>,
    pub metadata: Value,
}

impl Score {
    #[must_use]
    pub fn new(name: impl Into<String>, value: ScoreValue) -> Self {
        Self {
            name: name.into(),
            value,
            comment: None,
            metadata: Value::Null,
        }
    }

    #[must_use]
    pub fn boolean(name: impl Into<String>, v: bool) -> Self {
        Self::new(name, ScoreValue::Boolean(v))
    }

    #[must_use]
    pub fn numeric(name: impl Into<String>, v: f64) -> Self {
        Self::new(name, ScoreValue::Numeric(v))
    }

    #[must_use]
    pub fn categorical(name: impl Into<String>, v: impl Into<String>) -> Self {
        Self::new(name, ScoreValue::Categorical(v.into()))
    }

    #[must_use]
    pub fn with_comment(mut self, c: impl Into<String>) -> Self {
        self.comment = Some(c.into());
        self
    }

    #[must_use]
    pub fn with_metadata(mut self, m: Value) -> Self {
        self.metadata = m;
        self
    }
}

/// Human feedback score names and their accepted values (doc 06 §4.2).
///
/// # Errors
/// A message describing why `name`/`value` is not acceptable.
pub fn feedback_value(name: &str, value: &Value) -> Result<ScoreValue, String> {
    match name {
        "user_feedback" => match value.as_i64() {
            Some(v @ (1 | -1)) => Ok(ScoreValue::Numeric(v as f64)),
            _ => Err("user_feedback must be 1 or -1".into()),
        },
        "user_rating" => match value.as_f64() {
            Some(v) if (1.0..=5.0).contains(&v) => Ok(ScoreValue::Numeric(v)),
            _ => Err("user_rating must be a number from 1 to 5".into()),
        },
        "user_correction" => match value.as_str() {
            Some(v @ ("correct" | "partially_correct" | "incorrect")) => {
                Ok(ScoreValue::Categorical(v.into()))
            }
            _ => Err("user_correction must be correct, partially_correct or incorrect".into()),
        },
        _ => Err("name must be user_feedback, user_rating or user_correction".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feedback_values() {
        assert_eq!(
            feedback_value("user_feedback", &json!(-1)),
            Ok(ScoreValue::Numeric(-1.0))
        );
        assert!(feedback_value("user_feedback", &json!(0)).is_err());
        assert!(feedback_value("user_rating", &json!(6)).is_err());
        assert_eq!(
            feedback_value("user_correction", &json!("incorrect")),
            Ok(ScoreValue::Categorical("incorrect".into()))
        );
        assert!(feedback_value("other", &json!(1)).is_err());
    }

    #[test]
    fn value_forms() {
        assert_eq!(ScoreValue::Boolean(true).to_langfuse(), json!(1));
        assert_eq!(ScoreValue::Boolean(false).as_f64(), Some(0.0));
        assert_eq!(ScoreValue::Categorical("x".into()).as_f64(), None);
        assert_eq!(ScoreDataType::Categorical.as_str(), "CATEGORICAL");
    }
}
