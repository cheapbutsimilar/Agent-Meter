//! A small `--flag` / `--key value` / `--key=value` reader (no dependency needed for this).

use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Default)]
pub struct Args {
    values: BTreeMap<String, String>,
    switches: BTreeSet<String>,
    /// Words that are not options, in order.
    pub rest: Vec<String>,
    /// Options this command doesn't know (reported, never fatal: a status line or a hook
    /// must not fail over a typo).
    pub unknown: Vec<String>,
}

impl Args {
    pub fn parse(args: &[String], takes_value: &[&str], switches: &[&str]) -> Self {
        let mut out = Args::default();
        let mut it = args.iter();
        while let Some(a) = it.next() {
            let Some(body) = a.strip_prefix("--") else {
                out.rest.push(a.clone());
                continue;
            };
            let (key, inline) = match body.split_once('=') {
                Some((k, v)) => (k, Some(v.to_string())),
                None => (body, None),
            };
            if takes_value.contains(&key) {
                if let Some(v) = inline.or_else(|| it.next().cloned()) {
                    out.values.insert(key.to_string(), v);
                }
            } else if switches.contains(&key) {
                out.switches.insert(key.to_string());
            } else {
                out.unknown.push(a.clone());
            }
        }
        out
    }

    pub fn has(&self, key: &str) -> bool {
        self.switches.contains(key)
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.values.get(key).map(|s| s.as_str())
    }

    pub fn num(&self, key: &str) -> Option<f64> {
        self.get(key)?
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|x| x.is_finite())
    }

    /// A comma-separated list, lower-cased ("5h,7d").
    pub fn list(&self, key: &str) -> Vec<String> {
        self.get(key).map(split_list).unwrap_or_default()
    }
}

pub fn split_list(s: &str) -> Vec<String> {
    s.split(',')
        .map(|p| p.trim().to_ascii_lowercase())
        .filter(|p| !p.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_flags_values_and_the_rest() {
        let raw: Vec<String> = "pre-tool --strict --max-percent 90 --provider=Claude,codex --wat x"
            .split(' ')
            .map(String::from)
            .collect();
        let a = Args::parse(&raw, &["max-percent", "provider"], &["strict"]);
        assert!(a.has("strict") && !a.has("json"));
        assert_eq!(a.num("max-percent"), Some(90.0));
        assert_eq!(a.list("provider"), vec!["claude", "codex"]);
        assert_eq!(a.rest, vec!["pre-tool", "x"]);
        assert_eq!(a.unknown, vec!["--wat"]);
        // a value option at the very end, without its value, is simply not set
        let a = Args::parse(&["--provider".to_string()], &["provider"], &[]);
        assert_eq!(a.get("provider"), None);
        assert_eq!(
            Args::parse(&["--n=x".to_string()], &["n"], &[]).num("n"),
            None
        );
    }
}
