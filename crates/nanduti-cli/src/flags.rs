//! Go `flag` parsing as agent-manager uses it: flags anywhere among the
//! operands, `--name=value` or `--name value`, and `--` ending flags. Only a
//! defined flag is a flag; any other token is an operand.

use std::collections::BTreeMap;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    Bool,
    Value,
    /// Repeatable and comma-split.
    List,
    /// Repeatable; each value kept whole.
    Repeat,
}

#[derive(Debug, PartialEq)]
pub enum Error {
    /// `-h` asked for usage; already printed.
    Help,
    Usage(String),
}

#[derive(Debug, Default)]
pub struct Parsed {
    pub operands: Vec<String>,
    values: BTreeMap<String, Vec<String>>,
}

impl Parsed {
    pub fn given(&self, name: &str) -> bool {
        self.values.contains_key(name)
    }

    pub fn bool(&self, name: &str) -> bool {
        self.values
            .get(name)
            .and_then(|v| v.last())
            .is_some_and(|v| v == "true")
    }

    pub fn opt_bool(&self, name: &str) -> Option<bool> {
        self.given(name).then(|| self.bool(name))
    }

    pub fn str(&self, name: &str) -> String {
        self.values
            .get(name)
            .and_then(|v| v.last())
            .cloned()
            .unwrap_or_default()
    }

    pub fn opt_str(&self, name: &str) -> Option<String> {
        self.given(name).then(|| self.str(name))
    }

    pub fn list(&self, name: &str) -> Vec<String> {
        self.values.get(name).cloned().unwrap_or_default()
    }
}

fn parse_bool(v: &str) -> Option<bool> {
    match v {
        "1" | "t" | "T" | "true" | "TRUE" | "True" => Some(true),
        "0" | "f" | "F" | "false" | "FALSE" | "False" => Some(false),
        _ => None,
    }
}

/// Parse `args` against `flags`; `usage` is the line printed on errors.
pub fn parse(usage: &str, args: &[String], flags: &[(&str, Kind)], min: usize, max: usize) -> Result<Parsed, Error> {
    let mut p = Parsed::default();
    let mut i = 0;
    let fail = |msg: String| Error::Usage(format!("{msg}; usage: agent-manager {usage}"));
    while i < args.len() {
        let tok = &args[i];
        i += 1;
        if tok == "--" {
            p.operands.extend(args[i..].iter().cloned());
            break;
        }
        let Some(body) = tok.strip_prefix("--").or_else(|| tok.strip_prefix('-')) else {
            p.operands.push(tok.clone());
            continue;
        };
        if body.is_empty() || body.starts_with('-') || body.starts_with('=') {
            p.operands.push(tok.clone());
            continue;
        }
        let (name, inline) = match body.split_once('=') {
            Some((n, v)) => (n, Some(v.to_string())),
            None => (body, None),
        };
        if name == "h" || name == "help" {
            println!("usage: agent-manager {usage}");
            return Err(Error::Help);
        }
        let Some((_, kind)) = flags.iter().find(|(n, _)| *n == name) else {
            p.operands.push(tok.clone());
            continue;
        };
        let value = match (kind, inline) {
            (Kind::Bool, None) => "true".to_string(),
            (Kind::Bool, Some(v)) => match parse_bool(&v) {
                Some(b) => b.to_string(),
                None => {
                    return Err(fail(format!(
                        "invalid boolean value {} for -{name}: parse error",
                        quote(&v)
                    )));
                }
            },
            (_, Some(v)) => v,
            (_, None) => {
                let Some(v) = args.get(i) else {
                    return Err(fail(format!("flag needs an argument: -{name}")));
                };
                i += 1;
                v.clone()
            }
        };
        let slot = p.values.entry(name.to_string()).or_default();
        match kind {
            Kind::List => slot.extend(value.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty())),
            Kind::Repeat => slot.push(value),
            _ => *slot = vec![value],
        }
    }
    if p.operands.len() < min || p.operands.len() > max {
        return Err(Error::Usage(format!("usage: agent-manager {usage}")));
    }
    Ok(p)
}

/// Go's %q for flag values.
pub fn quote(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    const F: &[(&str, Kind)] = &[("json", Kind::Bool), ("timeout", Kind::Value), ("until", Kind::List)];

    #[test]
    fn interspersed_flags_and_operands() {
        let p = parse(
            "wait",
            &args(&["abc", "--json", "--until", "idle,dead", "--until=working"]),
            F,
            1,
            1,
        )
        .unwrap();
        assert_eq!(p.operands, vec!["abc"]);
        assert!(p.bool("json"));
        assert_eq!(p.list("until"), vec!["idle", "dead", "working"]);
    }

    #[test]
    fn unknown_flags_are_operands_and_dashdash_ends_flags() {
        let p = parse("x", &args(&["--foo", "--", "--json"]), F, 0, 9).unwrap();
        assert_eq!(p.operands, vec!["--foo", "--json"]);
        assert!(!p.given("json"));
    }

    #[test]
    fn bool_false_and_errors() {
        let p = parse("x", &args(&["--json=false"]), F, 0, 0).unwrap();
        assert_eq!(p.opt_bool("json"), Some(false));
        assert_eq!(
            parse("x", &args(&["--json", "false"]), F, 0, 0).unwrap_err(),
            Error::Usage("usage: agent-manager x".into())
        );
        assert_eq!(
            parse("x", &args(&["--timeout"]), F, 0, 0).unwrap_err(),
            Error::Usage("flag needs an argument: -timeout; usage: agent-manager x".into())
        );
    }
}
