//! `platformctl dev-secrets`: render `.env.example` into `.env` with random secrets.

use std::{collections::HashMap, fs, path::Path};

use anyhow::{Context, bail};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use rand::RngCore;

pub fn run(template: &Path, out: &Path, force: bool) -> anyhow::Result<()> {
    if out.exists() && !force {
        bail!(
            "{} already exists; pass --force to overwrite (existing Docker volumes keep the old passwords)",
            out.display()
        );
    }
    let text =
        fs::read_to_string(template).with_context(|| format!("reading {}", template.display()))?;
    let rendered = render(&text, &mut rand::rng());
    fs::write(out, rendered).with_context(|| format!("writing {}", out.display()))?;
    println!("wrote {} with fresh secrets", out.display());
    Ok(())
}

fn random_bytes(rng: &mut impl RngCore, n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    rng.fill_bytes(&mut buf);
    buf
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Replace placeholders, then expand `${VAR}` references to earlier keys.
pub fn render(template: &str, rng: &mut impl RngCore) -> String {
    let mut values: HashMap<String, String> = HashMap::new();
    let mut out = String::with_capacity(template.len());
    for line in template.lines() {
        let trimmed = line.trim_start();
        let Some((key, raw)) = trimmed
            .split_once('=')
            .filter(|_| !trimmed.starts_with('#'))
        else {
            out.push_str(line);
            out.push('\n');
            continue;
        };
        let value = match raw {
            "__GENERATE__" => URL_SAFE_NO_PAD.encode(random_bytes(rng, 24)),
            "__GENERATE_KEK__" => STANDARD.encode(random_bytes(rng, 32)),
            "__GENERATE_HEX32__" => hex(&random_bytes(rng, 32)),
            "__GENERATE_LF_PK__" => format!("pk-lf-{}", hex(&random_bytes(rng, 16))),
            "__GENERATE_LF_SK__" => format!("sk-lf-{}", hex(&random_bytes(rng, 16))),
            other => expand(other, &values),
        };
        values.insert(key.trim().to_owned(), value.clone());
        out.push_str(key);
        out.push('=');
        out.push_str(&value);
        out.push('\n');
    }
    out
}

fn expand(raw: &str, values: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        match after.find('}') {
            Some(end) => {
                let name = &after[..end];
                match values.get(name) {
                    Some(v) => out.push_str(v),
                    None => {
                        out.push_str("${");
                        out.push_str(name);
                        out.push('}');
                    }
                }
                rest = &after[end + 1..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{SeedableRng, rngs::StdRng};

    fn parse(s: &str) -> HashMap<String, String> {
        s.lines()
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect()
    }

    #[test]
    fn generates_each_placeholder_kind() {
        let tpl = "# comment = keep\nA=__GENERATE__\nK=__GENERATE_KEK__\nH=__GENERATE_HEX32__\nP=__GENERATE_LF_PK__\nS=__GENERATE_LF_SK__\nPLAIN=value\nEMPTY=\n";
        let out = render(tpl, &mut StdRng::seed_from_u64(1));
        assert!(out.starts_with("# comment = keep\n"));
        let v = parse(&out);
        assert_eq!(v["A"].len(), 32);
        assert_eq!(STANDARD.decode(&v["K"]).unwrap().len(), 32);
        assert_eq!(v["H"].len(), 64);
        assert!(v["P"].starts_with("pk-lf-"));
        assert!(v["S"].starts_with("sk-lf-"));
        assert_eq!(v["PLAIN"], "value");
        assert_eq!(v["EMPTY"], "");
        assert!(!out.contains("__GENERATE"));
    }

    #[test]
    fn values_differ_between_keys() {
        let out = render(
            "A=__GENERATE__\nB=__GENERATE__\n",
            &mut StdRng::seed_from_u64(2),
        );
        let v = parse(&out);
        assert_ne!(v["A"], v["B"]);
    }

    #[test]
    fn expands_references_to_earlier_keys() {
        let out = render(
            "PW=__GENERATE__\nURL=postgres://app:${PW}@localhost/db\nKEEP=${UNKNOWN}\n",
            &mut StdRng::seed_from_u64(3),
        );
        let v = parse(&out);
        assert_eq!(v["URL"], format!("postgres://app:{}@localhost/db", v["PW"]));
        assert_eq!(v["KEEP"], "${UNKNOWN}");
    }

    #[test]
    fn real_template_renders_without_placeholders() {
        let tpl = include_str!("../../../.env.example");
        let out = render(tpl, &mut StdRng::seed_from_u64(4));
        assert!(
            out.lines()
                .filter(|l| !l.starts_with('#'))
                .all(|l| !l.contains("__GENERATE"))
        );
        let v = parse(&out);
        assert!(!v["DATABASE_URL"].contains("${"));
        let cfg = platform_core::config::Config::from_lookup(&|k| v.get(k).cloned());
        assert!(cfg.is_ok(), "{:?}", cfg.err());
    }
}
