//! tmp-configs — systemd-tmpfiles.d rule model and /tmp aging,
//! plus backend dispatch to systemd-tmpfiles/tmpfiles.
//!
//! Faithful to tmpfiles.d(5): each non-comment line is
//! `Type Path Mode User Group Age [Argument]`. Types cover directory
//! creation (d/D/e/v), cleanup (D/q/Q/x/r/R/z/Z/t/T), symlinks (L/L+),
//! device nodes (b/c/p), and attribute-only (h/H).
#![forbid(unsafe_code)]
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Command, ExitStatus};
use std::time::{Duration, SystemTime};

/// Locate a backend binary on PATH or in sbin dirs.
pub fn find_backend(name: &str) -> Option<String> {
    let mut cands = vec![name.to_string()];
    for d in [
        "/usr/sbin",
        "/sbin",
        "/usr/bin",
        "/usr/local/sbin",
        "/usr/local/bin",
    ] {
        cands.push(format!("{d}/{name}"));
    }
    cands.into_iter().find(|c| PathBuf::from(c).exists())
}

/// Run backend with args.
pub fn run_backend(name: &str, args: &[OsString]) -> std::io::Result<Option<ExitStatus>> {
    match find_backend(name) {
        Some(b) => Ok(Some(Command::new(b).args(args).status()?)),
        None => Ok(None),
    }
}

// ---------- rule model ----------

/// Valid tmpfiles.d type characters (tmpfiles.d(5)):
/// d D e v L c C x r R z Z t T h H b p g G a A q Q
const VALID_TYPES: &str = "dDevLcCxrRzZtThHbpGgqQaA";

/// Extra modifier chars allowed after the type (e.g. "L+", "h-").
const TYPE_MODIFIERS: &str = "+-";

/// Whether `tok` is a valid type token like `d`, `D`, `L+`, `h-`.
pub fn valid_type_token(tok: &str) -> bool {
    let mut chars = tok.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !VALID_TYPES.contains(first) {
        return false;
    }
    chars.all(|c| TYPE_MODIFIERS.contains(c))
}

/// A parsed tmpfiles.d line.
#[derive(Debug, Clone, PartialEq)]
pub struct TmpfilesRule {
    pub type_char: char,
    pub path: String,
    /// Octal mode string as written ("0755", "-", "u=rwX").
    pub mode: String,
    pub user: String,
    pub group: String,
    /// Age spec raw ("10d", "1w2d", "-").
    pub age: String,
    pub argument: Option<String>,
    pub line: usize,
}

/// Parse one tmpfiles.d line (already trimmed, non-comment).
pub fn parse_rule(line: &str, line_no: usize) -> Result<TmpfilesRule, ParseError> {
    let toks: Vec<&str> = line.split_whitespace().collect();
    if toks.len() < 4 {
        return Err(ParseError::TooFewFields { line: line_no });
    }
    let type_char = toks[0].chars().next().unwrap_or('?');
    if !valid_type_token(toks[0]) {
        return Err(ParseError::BadType {
            ty: toks[0].to_string(),
            line: line_no,
        });
    }
    Ok(TmpfilesRule {
        type_char,
        path: toks[1].to_string(),
        mode: toks[2].to_string(),
        user: toks[3].to_string(),
        group: toks.get(4).unwrap_or(&"-").to_string(),
        age: toks.get(5).unwrap_or(&"-").to_string(),
        argument: toks.get(6..).map(|s| s.join(" ")).filter(|s| !s.is_empty()),
        line: line_no,
    })
}

/// Parse a whole tmpfiles.d file (comments, blank lines skipped).
pub fn parse_file(text: &str) -> Result<Vec<TmpfilesRule>, ParseError> {
    let mut rules = Vec::new();
    for (i, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        rules.push(parse_rule(line, i + 1)?);
    }
    Ok(rules)
}

#[derive(Debug, Clone, PartialEq)]
pub enum ParseError {
    TooFewFields { line: usize },
    BadType { ty: String, line: usize },
}

// ---------- age parsing ----------

/// Parse an age spec like `10d`, `1w2d`, `2h`, `30min`, `1.5s`.
/// Returns total seconds (f64 for fractions).
pub fn parse_age(spec: &str) -> Option<f64> {
    if spec == "-" || spec.is_empty() {
        return None;
    }
    let mut total = 0.0f64;
    let mut num = String::new();
    for c in spec.chars() {
        if c.is_ascii_digit() || c == '.' {
            num.push(c);
        } else {
            let v: f64 = num.parse().ok()?;
            num.clear();
            total += match c {
                's' => v,
                'm' => v * 60.0,
                'h' => v * 3600.0,
                'd' => v * 86400.0,
                'w' => v * 604800.0,
                'M' => v * 2_629_746.0, // ~30.44 days
                'y' => v * 31_557_600.0,
                _ => return None,
            };
        }
    }
    if !num.is_empty() {
        return None; // trailing number without unit
    }
    Some(total)
}

/// Is `mtime` older than `age_secs` relative to `now`?
pub fn is_expired(mtime: SystemTime, age_secs: f64, now: SystemTime) -> bool {
    let age = now.duration_since(mtime).unwrap_or(Duration::ZERO);
    age.as_secs_f64() > age_secs
}

/// Decide whether a path should be removed by an r/R/x-type rule.
/// `is_dir`, `is_empty`, `age_secs`, `mtime` supplied by caller.
pub fn should_remove(
    rule: &TmpfilesRule,
    is_dir: bool,
    is_empty: bool,
    mtime: Option<SystemTime>,
    now: SystemTime,
) -> bool {
    match rule.type_char {
        'x' => is_dir && is_empty, // remove only empty dirs (age ignored)
        'r' => true,               // recursive, unconditional
        'R' => {
            // age-limited recursive: remove entries older than age
            match (parse_age(&rule.age), mtime) {
                (Some(secs), Some(mt)) => is_expired(mt, secs, now),
                (None, _) => true, // no age → same as r? R requires age per spec; treat as r
                _ => false,
            }
        }
        _ => false,
    }
}

/// Mode string normalization: "-" = don't touch; octal "0755" ok;
/// "u=rwX,g=rX,o=" style also valid in tmpfiles.d.
pub fn mode_is_valid(mode: &str) -> bool {
    if mode == "-" || mode.is_empty() {
        return true;
    }
    if mode.chars().all(|c| ('0'..='7').contains(&c)) && mode.len() <= 4 {
        return true;
    }
    // chmod-style u=/g=/o= clauses
    mode.split(',').all(|clause| {
        let mut it = clause.trim().splitn(2, '=');
        let who = it.next().unwrap_or("");
        let perms = it.next().unwrap_or("");
        !who.is_empty()
            && who.chars().all(|c| "ugoa".contains(c))
            && perms.chars().all(|c| "rwxXst,+-=".contains(c))
    })
}

/// User/group "-" means unchanged/root default.
pub fn owner_is_default(rule: &TmpfilesRule) -> bool {
    rule.user == "-" && rule.group == "-"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_rules() {
        let rules = parse_file(
            "# tmpfiles\n\
             d /tmp 1777 root root 10d\n\
             D /var/tmp 1777 root root 30d\n\
             q /var/lib/foo 0755 root root 1w\n\
             L /etc/mtab /proc/mounts - - -\n\
             h /etc/ssl/certs - - - - CapBnd=+CAP_DAC_OVERRIDE\n",
        )
        .unwrap();
        assert_eq!(rules.len(), 5);
        assert_eq!(rules[0].type_char, 'd');
        assert_eq!(rules[0].path, "/tmp");
        assert_eq!(rules[0].mode, "1777");
        assert_eq!(rules[0].age, "10d");
        assert_eq!(
            rules[4].argument.as_deref(),
            Some("CapBnd=+CAP_DAC_OVERRIDE")
        );
    }

    #[test]
    fn rejects_bad_lines() {
        assert!(parse_rule("d /tmp", 1).is_err());
        assert!(parse_rule("? /tmp 0755 root root", 1).is_err());
        assert!(parse_rule("", 1).is_err());
    }

    #[test]
    fn age_parsing() {
        assert_eq!(parse_age("10d"), Some(864000.0));
        assert_eq!(parse_age("1w"), Some(604800.0));
        assert_eq!(parse_age("2h30m"), Some(9000.0));
        assert_eq!(parse_age("-"), None);
        assert_eq!(parse_age("10x"), None);
        assert_eq!(parse_age("1.5h"), Some(5400.0));
    }

    #[test]
    fn removal_decisions() {
        let r = parse_rule("x /tmp/empty 0755 root root 1d", 1).unwrap();
        assert!(should_remove(&r, true, true, None, SystemTime::now()));
        assert!(!should_remove(&r, true, false, None, SystemTime::now()));
        let rr = parse_rule("r /tmp/junk - - - -", 1).unwrap();
        assert!(should_remove(&rr, false, false, None, SystemTime::now()));
    }

    #[test]
    fn mode_validation() {
        assert!(mode_is_valid("0755"));
        assert!(mode_is_valid("1777"));
        assert!(mode_is_valid("-"));
        assert!(mode_is_valid("u=rwX,g=rX,o="));
        assert!(!mode_is_valid("999"));
        assert!(!mode_is_valid("abc"));
    }
}
