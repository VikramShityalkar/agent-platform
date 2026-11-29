//! Evaluation aggregates, thresholds and comparisons (doc 06 §5.2, doc 04 §8).
//!
//! Item scores are stored as `{name: value | null}` (`null` = missing, e.g. a judge
//! that never produced a valid verdict). Missing values are counted, never averaged.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

fn numeric(v: &Value) -> Option<f64> {
    match v {
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::Number(n) => n.as_f64(),
        _ => None,
    }
}

fn round(x: f64) -> f64 {
    (x * 1e6).round() / 1e6
}

/// Per score name: `{mean, p50, stddev, count, missing}` for numeric/boolean scores,
/// `{mean: null, count, missing, distribution}` for categorical ones.
#[must_use]
pub fn aggregate<'a>(items: impl IntoIterator<Item = &'a Value>) -> Value {
    let mut nums: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    let mut cats: BTreeMap<String, BTreeMap<String, u64>> = BTreeMap::new();
    let mut missing: BTreeMap<String, u64> = BTreeMap::new();
    for scores in items {
        let Some(m) = scores.as_object() else {
            continue;
        };
        for (name, v) in m {
            if v.is_null() {
                *missing.entry(name.clone()).or_default() += 1;
            } else if let Some(x) = numeric(v) {
                nums.entry(name.clone()).or_default().push(x);
            } else if let Some(s) = v.as_str() {
                *cats
                    .entry(name.clone())
                    .or_default()
                    .entry(s.to_owned())
                    .or_default() += 1;
            }
        }
    }
    let mut out = Map::new();
    let names: std::collections::BTreeSet<&String> = nums
        .keys()
        .chain(cats.keys())
        .chain(missing.keys())
        .collect();
    for name in names {
        let miss = missing.get(name).copied().unwrap_or(0);
        if let Some(d) = cats.get(name) {
            out.insert(
                name.clone(),
                json!({ "mean": null, "count": d.values().sum::<u64>(), "missing": miss, "distribution": d }),
            );
            continue;
        }
        let mut xs = nums.get(name).cloned().unwrap_or_default();
        if xs.is_empty() {
            out.insert(
                name.clone(),
                json!({ "mean": null, "count": 0, "missing": miss }),
            );
            continue;
        }
        xs.sort_by(f64::total_cmp);
        #[allow(clippy::cast_precision_loss)]
        let n = xs.len() as f64;
        let mean = xs.iter().sum::<f64>() / n;
        let p50 = if xs.len() % 2 == 1 {
            xs[xs.len() / 2]
        } else {
            f64::midpoint(xs[xs.len() / 2 - 1], xs[xs.len() / 2])
        };
        let stddev = (xs.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / n).sqrt();
        out.insert(
            name.clone(),
            json!({ "mean": round(mean), "p50": round(p50), "stddev": round(stddev), "count": xs.len(), "missing": miss }),
        );
    }
    Value::Object(out)
}

/// Evaluate thresholds (`{name: {min_mean?, max_mean?}}`) against aggregates.
/// Returns `(threshold results, passed)`; a threshold on a score with no mean fails.
/// No thresholds → `passed = true`.
#[must_use]
pub fn thresholds(aggregates: &Value, thresholds: &Value) -> (Value, bool) {
    let mut out = Map::new();
    let mut all = true;
    if let Some(t) = thresholds.as_object() {
        for (name, rule) in t {
            let mean = aggregates[name]["mean"].as_f64();
            let min = rule["min_mean"].as_f64();
            let max = rule["max_mean"].as_f64();
            let passed =
                mean.is_some_and(|m| min.is_none_or(|lo| m >= lo) && max.is_none_or(|hi| m <= hi));
            all &= passed;
            let mut r = json!({ "mean": mean, "passed": passed });
            if let Some(lo) = min {
                r["min_mean"] = json!(lo);
            }
            if let Some(hi) = max {
                r["max_mean"] = json!(hi);
            }
            out.insert(name.clone(), r);
        }
    }
    (Value::Object(out), all)
}

/// Validate a thresholds object: `{name: {min_mean?: number, max_mean?: number}}`.
#[must_use]
pub fn validate_thresholds(t: &Value) -> Vec<(String, String)> {
    let mut errs = Vec::new();
    let Some(m) = t.as_object() else {
        if !t.is_null() {
            errs.push(("thresholds".into(), "must be an object".into()));
        }
        return errs;
    };
    for (name, rule) in m {
        let field = format!("thresholds.{name}");
        let Some(r) = rule.as_object() else {
            errs.push((field, "must be an object".into()));
            continue;
        };
        if r.is_empty() {
            errs.push((field.clone(), "needs min_mean or max_mean".into()));
        }
        for (k, v) in r {
            if !matches!(k.as_str(), "min_mean" | "max_mean") {
                errs.push((format!("{field}.{k}"), "unknown key".into()));
            } else if !v.is_number() {
                errs.push((format!("{field}.{k}"), "must be a number".into()));
            }
        }
    }
    errs
}

/// One evaluation item for comparisons: `(dataset item id, scores)`.
pub type ItemScores<'a> = (&'a str, &'a Value);

fn per_item_means<'a>(items: &[ItemScores<'a>]) -> BTreeMap<&'a str, BTreeMap<String, f64>> {
    let mut sums: BTreeMap<&str, BTreeMap<String, (f64, u32)>> = BTreeMap::new();
    for (item, scores) in items {
        let Some(m) = scores.as_object() else {
            continue;
        };
        for (name, v) in m {
            if let Some(x) = numeric(v) {
                let e = sums
                    .entry(item)
                    .or_default()
                    .entry(name.clone())
                    .or_default();
                e.0 += x;
                e.1 += 1;
            }
        }
    }
    sums.into_iter()
        .map(|(k, m)| {
            (
                k,
                m.into_iter()
                    .map(|(n, (s, c))| (n, s / f64::from(c)))
                    .collect(),
            )
        })
        .collect()
}

/// Per-item deltas between two evaluations of the same dataset (`b - a`, numeric scores,
/// repetitions averaged).
#[must_use]
pub fn compare_items(a: &[ItemScores<'_>], b: &[ItemScores<'_>]) -> Vec<Value> {
    let (ma, mb) = (per_item_means(a), per_item_means(b));
    let ids: std::collections::BTreeSet<&&str> = ma.keys().chain(mb.keys()).collect();
    ids.into_iter()
        .map(|id| {
            let empty = BTreeMap::new();
            let (sa, sb) = (ma.get(*id).unwrap_or(&empty), mb.get(*id).unwrap_or(&empty));
            let names: std::collections::BTreeSet<&String> = sa.keys().chain(sb.keys()).collect();
            let scores: Map<String, Value> = names
                .into_iter()
                .map(|n| {
                    let (x, y) = (sa.get(n).copied(), sb.get(n).copied());
                    let delta = x.zip(y).map(|(x, y)| round(y - x));
                    (
                        n.clone(),
                        json!({ "a": x.map(round), "b": y.map(round), "delta": delta }),
                    )
                })
                .collect();
            json!({ "dataset_item_id": id, "scores": scores })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregates_numeric_bool_categorical_and_missing() {
        let items = [
            json!({ "run_success": true, "correctness": 1.0, "terminal_status": "succeeded" }),
            json!({ "run_success": false, "correctness": 0.0, "terminal_status": "failed" }),
            json!({ "run_success": true, "correctness": null, "terminal_status": "succeeded" }),
        ];
        let a = aggregate(items.iter());
        assert_eq!(a["run_success"]["mean"], json!(0.666667));
        assert_eq!(a["run_success"]["p50"], json!(1.0));
        assert_eq!(a["correctness"]["mean"], json!(0.5));
        assert_eq!(a["correctness"]["count"], 2);
        assert_eq!(a["correctness"]["missing"], 1);
        assert_eq!(a["correctness"]["stddev"], json!(0.5));
        assert!(a["terminal_status"]["mean"].is_null());
        assert_eq!(a["terminal_status"]["distribution"]["succeeded"], 2);
    }

    #[test]
    fn threshold_evaluation() {
        let a = json!({ "correctness": { "mean": 0.9 }, "turns": { "mean": 3.0 }, "judge": { "mean": null } });
        let (r, ok) = thresholds(
            &a,
            &json!({ "correctness": { "min_mean": 0.8 }, "turns": { "max_mean": 4 } }),
        );
        assert!(ok);
        assert_eq!(r["correctness"]["passed"], true);
        let (r, ok) = thresholds(
            &a,
            &json!({ "correctness": { "min_mean": 0.95 }, "judge": { "min_mean": 0.1 } }),
        );
        assert!(!ok);
        assert_eq!(r["judge"]["passed"], false, "missing mean fails");
        assert!(thresholds(&a, &json!({})).1);
        assert!(validate_thresholds(&json!({ "x": { "min_mean": 0.5 } })).is_empty());
        assert_eq!(
            validate_thresholds(&json!({ "x": { "avg": 1 }, "y": {} })).len(),
            2
        );
    }

    #[test]
    fn item_deltas() {
        let (s1, s2, s3) = (
            json!({ "c": 0.0, "ok": true }),
            json!({ "c": 1.0 }),
            json!({ "c": 1.0, "ok": false }),
        );
        let a = [("i1", &s1), ("i1", &s2)];
        let b = [("i1", &s3)];
        let d = compare_items(&a, &b);
        assert_eq!(d[0]["dataset_item_id"], "i1");
        assert_eq!(
            d[0]["scores"]["c"],
            json!({ "a": 0.5, "b": 1.0, "delta": 0.5 })
        );
        assert_eq!(d[0]["scores"]["ok"]["delta"], json!(-1.0));
    }
}
