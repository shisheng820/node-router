use std::{cmp::Ordering, fmt};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PreId {
    Numeric(u64),
    AlphaNumeric(String),
}

impl Ord for PreId {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Numeric(a), Self::Numeric(b)) => a.cmp(b),
            (Self::Numeric(_), Self::AlphaNumeric(_)) => Ordering::Less,
            (Self::AlphaNumeric(_), Self::Numeric(_)) => Ordering::Greater,
            (Self::AlphaNumeric(a), Self::AlphaNumeric(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreId {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for PreId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Numeric(n) => write!(f, "{n}"),
            Self::AlphaNumeric(s) => f.write_str(s),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Vec<PreId>,
}

impl Version {
    pub const fn new(major: u64, minor: u64, patch: u64) -> Self {
        Self {
            major,
            minor,
            patch,
            pre: Vec::new(),
        }
    }

    /// Lowest possible prerelease for `(major, minor, patch)`, i.e. `M.m.p-0`.
    /// Used for npm-compatible exclusive upper bounds (`<M`, `<M.m`, `<=M`, `~`, `^`)
    /// so prereleases of the upper boundary version are excluded.
    fn prerelease_zero(major: u64, minor: u64, patch: u64) -> Self {
        Self {
            major,
            minor,
            patch,
            pre: vec![PreId::Numeric(0)],
        }
    }

    pub fn is_prerelease(&self) -> bool {
        !self.pre.is_empty()
    }

    pub fn parse(input: &str) -> Result<Self, String> {
        let s = input.trim();
        let s = s.strip_prefix(['v', 'V']).unwrap_or(s);
        let (main_and_pre, build) = match s.split_once('+') {
            Some((left, right)) => (left, Some(right)),
            None => (s, None),
        };
        if let Some(build) = build {
            validate_build(build)?;
        }
        let (core, pre_str) = match main_and_pre.split_once('-') {
            Some((left, right)) => (left, Some(right)),
            None => (main_and_pre, None),
        };
        let mut parts = core.split('.');
        let major = parse_numeric_id(
            parts
                .next()
                .ok_or_else(|| format!("invalid version {input:?}"))?,
            input,
        )?;
        let minor = parse_numeric_id(
            parts
                .next()
                .ok_or_else(|| format!("invalid version {input:?}"))?,
            input,
        )?;
        let patch = parse_numeric_id(
            parts
                .next()
                .ok_or_else(|| format!("invalid version {input:?}"))?,
            input,
        )?;
        if parts.next().is_some() {
            return Err(format!("invalid version {input:?}"));
        }
        let pre = match pre_str {
            Some(p) => parse_prerelease(p, input)?,
            None => Vec::new(),
        };
        Ok(Self {
            major,
            minor,
            patch,
            pre,
        })
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if !self.pre.is_empty() {
            f.write_str("-")?;
            for (i, id) in self.pre.iter().enumerate() {
                if i > 0 {
                    f.write_str(".")?;
                }
                write!(f, "{id}")?;
            }
        }
        Ok(())
    }
}

fn parse_numeric_id(part: &str, full: &str) -> Result<u64, String> {
    if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid version {full:?}"));
    }
    if part.len() > 1 && part.starts_with('0') {
        return Err(format!("leading zero not allowed in version {full:?}"));
    }
    part.parse::<u64>()
        .map_err(|_| format!("invalid version number in {full:?}"))
}

fn parse_prerelease(pre: &str, full: &str) -> Result<Vec<PreId>, String> {
    if pre.is_empty() {
        return Err(format!("empty prerelease in {full:?}"));
    }
    let mut ids = Vec::new();
    for part in pre.split('.') {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            return Err(format!("invalid prerelease identifier in {full:?}"));
        }
        if part.bytes().all(|b| b.is_ascii_digit()) {
            if part.len() > 1 && part.starts_with('0') {
                return Err(format!(
                    "leading zero in numeric prerelease identifier in {full:?}"
                ));
            }
            let num = part
                .parse::<u64>()
                .map_err(|_| format!("invalid prerelease number in {full:?}"))?;
            ids.push(PreId::Numeric(num));
        } else {
            ids.push(PreId::AlphaNumeric(part.to_owned()));
        }
    }
    Ok(ids)
}

fn validate_build(build: &str) -> Result<(), String> {
    if build.is_empty() {
        return Err("empty build metadata".into());
    }
    for part in build.split('.') {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            return Err(format!("invalid build metadata {build:?}"));
        }
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum CompOp {
    Exact,
    Gt,
    Gte,
    Lt,
    Lte,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Comparator {
    op: CompOp,
    version: Version,
}

impl Comparator {
    fn new(op: CompOp, version: Version) -> Self {
        Self { op, version }
    }

    fn matches(&self, v: &Version) -> bool {
        match self.op {
            CompOp::Exact => v == &self.version,
            CompOp::Gt => v > &self.version,
            CompOp::Gte => v >= &self.version,
            CompOp::Lt => v < &self.version,
            CompOp::Lte => v <= &self.version,
        }
    }
}

#[derive(Clone, Debug)]
struct Partial {
    major: Option<u64>,
    minor: Option<u64>,
    patch: Option<u64>,
    pre: Vec<PreId>,
}

fn is_wildcard(s: &str) -> bool {
    matches!(s, "*" | "x" | "X")
}

fn parse_partial(raw: &str, full: &str) -> Result<Partial, String> {
    let s = raw.strip_prefix(['v', 'V']).unwrap_or(raw);
    if s.is_empty() {
        return Err(format!("invalid version range {full:?}"));
    }
    let (main_and_pre, build) = match s.split_once('+') {
        Some((left, right)) => (left, Some(right)),
        None => (s, None),
    };
    if let Some(build) = build {
        validate_build(build)?;
    }
    let (core, pre_str) = match main_and_pre.split_once('-') {
        Some((left, right)) => (left, Some(right)),
        None => (main_and_pre, None),
    };
    let segments: Vec<&str> = core.split('.').collect();
    if segments.is_empty() || segments.len() > 3 {
        return Err(format!("invalid version range {full:?}"));
    }
    let major = if is_wildcard(segments[0]) {
        None
    } else {
        Some(parse_numeric_id(segments[0], full)?)
    };
    let minor = if segments.len() >= 2 {
        if is_wildcard(segments[1]) {
            None
        } else {
            if major.is_none() {
                return Err(format!("invalid wildcard range {full:?}"));
            }
            Some(parse_numeric_id(segments[1], full)?)
        }
    } else {
        None
    };
    let patch = if segments.len() == 3 {
        if is_wildcard(segments[2]) {
            None
        } else {
            if major.is_none() || minor.is_none() {
                return Err(format!("invalid wildcard range {full:?}"));
            }
            Some(parse_numeric_id(segments[2], full)?)
        }
    } else {
        None
    };
    let pre = match pre_str {
        Some(p) => {
            if major.is_none() || minor.is_none() || patch.is_none() {
                return Err(format!("prerelease requires major.minor.patch in {full:?}"));
            }
            parse_prerelease(p, full)?
        }
        None => Vec::new(),
    };
    Ok(Partial {
        major,
        minor,
        patch,
        pre,
    })
}

fn inc(n: u64, full: &str) -> Result<u64, String> {
    n.checked_add(1)
        .ok_or_else(|| format!("version overflow in {full:?}"))
}

fn expand_tilde(p: Partial, full: &str) -> Result<Vec<Comparator>, String> {
    match (p.major, p.minor, p.patch) {
        (None, _, _) => Ok(vec![Comparator::new(CompOp::Gte, Version::new(0, 0, 0))]),
        (Some(maj), None, _) => Ok(vec![
            Comparator::new(CompOp::Gte, Version::new(maj, 0, 0)),
            Comparator::new(CompOp::Lt, Version::prerelease_zero(inc(maj, full)?, 0, 0)),
        ]),
        (Some(maj), Some(min), None) => Ok(vec![
            Comparator::new(CompOp::Gte, Version::new(maj, min, 0)),
            Comparator::new(
                CompOp::Lt,
                Version::prerelease_zero(maj, inc(min, full)?, 0),
            ),
        ]),
        (Some(maj), Some(min), Some(pat)) => Ok(vec![
            Comparator::new(
                CompOp::Gte,
                Version {
                    major: maj,
                    minor: min,
                    patch: pat,
                    pre: p.pre,
                },
            ),
            Comparator::new(
                CompOp::Lt,
                Version::prerelease_zero(maj, inc(min, full)?, 0),
            ),
        ]),
    }
}

fn expand_caret(p: Partial, full: &str) -> Result<Vec<Comparator>, String> {
    match (p.major, p.minor, p.patch) {
        (None, _, _) => Ok(vec![Comparator::new(CompOp::Gte, Version::new(0, 0, 0))]),
        (Some(maj), None, _) => Ok(vec![
            Comparator::new(CompOp::Gte, Version::new(maj, 0, 0)),
            Comparator::new(CompOp::Lt, Version::prerelease_zero(inc(maj, full)?, 0, 0)),
        ]),
        (Some(0), Some(min), None) => Ok(vec![
            Comparator::new(CompOp::Gte, Version::new(0, min, 0)),
            Comparator::new(CompOp::Lt, Version::prerelease_zero(0, inc(min, full)?, 0)),
        ]),
        (Some(maj), Some(min), None) => Ok(vec![
            Comparator::new(CompOp::Gte, Version::new(maj, min, 0)),
            Comparator::new(CompOp::Lt, Version::prerelease_zero(inc(maj, full)?, 0, 0)),
        ]),
        (Some(0), Some(0), Some(pat)) => Ok(vec![
            Comparator::new(
                CompOp::Gte,
                Version {
                    major: 0,
                    minor: 0,
                    patch: pat,
                    pre: p.pre,
                },
            ),
            Comparator::new(CompOp::Lt, Version::prerelease_zero(0, 0, inc(pat, full)?)),
        ]),
        (Some(0), Some(min), Some(pat)) => Ok(vec![
            Comparator::new(
                CompOp::Gte,
                Version {
                    major: 0,
                    minor: min,
                    patch: pat,
                    pre: p.pre,
                },
            ),
            Comparator::new(CompOp::Lt, Version::prerelease_zero(0, inc(min, full)?, 0)),
        ]),
        (Some(maj), Some(min), Some(pat)) => Ok(vec![
            Comparator::new(
                CompOp::Gte,
                Version {
                    major: maj,
                    minor: min,
                    patch: pat,
                    pre: p.pre,
                },
            ),
            Comparator::new(CompOp::Lt, Version::prerelease_zero(inc(maj, full)?, 0, 0)),
        ]),
    }
}

fn expand_op(op: &str, p: Partial, full: &str) -> Result<Vec<Comparator>, String> {
    match op {
        "" | "=" => match (p.major, p.minor, p.patch) {
            (None, _, _) => Ok(vec![Comparator::new(CompOp::Gte, Version::new(0, 0, 0))]),
            (Some(maj), None, _) => Ok(vec![
                Comparator::new(CompOp::Gte, Version::new(maj, 0, 0)),
                Comparator::new(CompOp::Lt, Version::prerelease_zero(inc(maj, full)?, 0, 0)),
            ]),
            (Some(maj), Some(min), None) => Ok(vec![
                Comparator::new(CompOp::Gte, Version::new(maj, min, 0)),
                Comparator::new(
                    CompOp::Lt,
                    Version::prerelease_zero(maj, inc(min, full)?, 0),
                ),
            ]),
            (Some(maj), Some(min), Some(pat)) => Ok(vec![Comparator::new(
                CompOp::Exact,
                Version {
                    major: maj,
                    minor: min,
                    patch: pat,
                    pre: p.pre,
                },
            )]),
        },
        ">=" => Ok(vec![Comparator::new(
            CompOp::Gte,
            Version {
                major: p.major.unwrap_or(0),
                minor: p.minor.unwrap_or(0),
                patch: p.patch.unwrap_or(0),
                pre: p.pre,
            },
        )]),
        ">" => match (p.major, p.minor, p.patch) {
            (None, _, _) => Ok(vec![Comparator::new(
                CompOp::Lt,
                Version::prerelease_zero(0, 0, 0),
            )]),
            (Some(maj), None, _) => Ok(vec![Comparator::new(
                CompOp::Gte,
                Version::new(inc(maj, full)?, 0, 0),
            )]),
            (Some(maj), Some(min), None) => Ok(vec![Comparator::new(
                CompOp::Gte,
                Version::new(maj, inc(min, full)?, 0),
            )]),
            (Some(maj), Some(min), Some(pat)) => Ok(vec![Comparator::new(
                CompOp::Gt,
                Version {
                    major: maj,
                    minor: min,
                    patch: pat,
                    pre: p.pre,
                },
            )]),
        },
        "<" => match (p.major, p.minor, p.patch) {
            (None, _, _) => Ok(vec![Comparator::new(
                CompOp::Lt,
                Version::prerelease_zero(0, 0, 0),
            )]),
            (Some(maj), None, _) => Ok(vec![Comparator::new(
                CompOp::Lt,
                Version::prerelease_zero(maj, 0, 0),
            )]),
            (Some(maj), Some(min), None) => Ok(vec![Comparator::new(
                CompOp::Lt,
                Version::prerelease_zero(maj, min, 0),
            )]),
            (Some(maj), Some(min), Some(pat)) => Ok(vec![Comparator::new(
                CompOp::Lt,
                Version {
                    major: maj,
                    minor: min,
                    patch: pat,
                    pre: p.pre,
                },
            )]),
        },
        "<=" => match (p.major, p.minor, p.patch) {
            (None, _, _) => Ok(vec![Comparator::new(CompOp::Gte, Version::new(0, 0, 0))]),
            (Some(maj), None, _) => Ok(vec![Comparator::new(
                CompOp::Lt,
                Version::prerelease_zero(inc(maj, full)?, 0, 0),
            )]),
            (Some(maj), Some(min), None) => Ok(vec![Comparator::new(
                CompOp::Lt,
                Version::prerelease_zero(maj, inc(min, full)?, 0),
            )]),
            (Some(maj), Some(min), Some(pat)) => Ok(vec![Comparator::new(
                CompOp::Lte,
                Version {
                    major: maj,
                    minor: min,
                    patch: pat,
                    pre: p.pre,
                },
            )]),
        },
        "~" => expand_tilde(p, full),
        "^" => expand_caret(p, full),
        _ => Err(format!("invalid comparator operator in {full:?}")),
    }
}

fn expand_hyphen(left: Partial, right: Partial, full: &str) -> Result<Vec<Comparator>, String> {
    let mut out = expand_op(">=", left, full)?;
    out.extend(expand_op("<=", right, full)?);
    Ok(out)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ComparatorSet(Vec<Comparator>);

impl ComparatorSet {
    fn satisfies(&self, version: &Version) -> bool {
        if !self.0.iter().all(|c| c.matches(version)) {
            return false;
        }
        if !version.is_prerelease() {
            return true;
        }
        // SemVer/npm rule: prerelease matches only if a comparator in this set
        // specifies a prerelease on the exact same [major, minor, patch].
        self.0.iter().any(|c| {
            c.version.is_prerelease()
                && c.version.major == version.major
                && c.version.minor == version.minor
                && c.version.patch == version.patch
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Range {
    sets: Vec<ComparatorSet>,
}

impl Range {
    pub fn parse(input: &str) -> Result<Self, String> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err("empty Node version range".into());
        }
        if trimmed.bytes().any(|b| b.is_ascii_control() && b != b'\t') {
            return Err(format!("invalid version range {input:?}"));
        }
        let mut sets = Vec::new();
        for branch in trimmed.split("||") {
            let branch = branch.trim();
            if branch.is_empty() {
                return Err(format!("invalid version range {input:?}"));
            }
            sets.push(parse_comparator_set(branch, input)?);
        }
        Ok(Self { sets })
    }

    /// Only a parsed single equality has one unambiguous on-disk target.
    pub fn exact_version(&self) -> Option<&Version> {
        if let [set] = self.sets.as_slice()
            && let [
                Comparator {
                    op: CompOp::Exact,
                    version,
                },
            ] = set.0.as_slice()
        {
            Some(version)
        } else {
            None
        }
    }

    pub fn satisfies(&self, version: &Version) -> bool {
        self.sets.iter().any(|set| set.satisfies(version))
    }
}

fn parse_comparator_set(branch: &str, full: &str) -> Result<ComparatorSet, String> {
    let tokens: Vec<&str> = branch.split_whitespace().collect();
    if tokens.is_empty() {
        return Err(format!("invalid version range {full:?}"));
    }

    let mut comparators = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i];
        if tok == "-" {
            return Err(format!("invalid hyphen range {full:?}"));
        }
        // Hyphen range inside a comparator set: `<partial> - <partial>`
        if i + 2 < tokens.len() && tokens[i + 1] == "-" {
            if !split_op(tok).0.is_empty() || !split_op(tokens[i + 2]).0.is_empty() {
                return Err(format!("invalid hyphen range {full:?}"));
            }
            if i + 3 < tokens.len() && tokens[i + 3] == "-" {
                return Err(format!("invalid hyphen range {full:?}"));
            }
            let left = parse_partial(tok, full)?;
            let right = parse_partial(tokens[i + 2], full)?;
            comparators.extend(expand_hyphen(left, right, full)?);
            i += 3;
            continue;
        }
        let (op, rest) = split_op(tok);
        let ver_token = if rest.is_empty() {
            // Operator separated by whitespace from version, e.g. `>= 22`
            if op.is_empty() || i + 1 >= tokens.len() {
                return Err(format!("invalid version range {full:?}"));
            }
            i += 1;
            tokens[i]
        } else {
            rest
        };
        let partial = parse_partial(ver_token, full)?;
        comparators.extend(expand_op(op, partial, full)?);
        i += 1;
    }
    Ok(ComparatorSet(comparators))
}

fn split_op(token: &str) -> (&str, &str) {
    // npm spells tilde both `~` and `~>`; consume the longer prefix first.
    if let Some(rest) = token.strip_prefix("~>") {
        return ("~", rest);
    }
    for op in [">=", "<=", ">", "<", "=", "~", "^"] {
        if let Some(rest) = token.strip_prefix(op) {
            return (op, rest);
        }
    }
    ("", token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_orders_versions() {
        let v1 = Version::parse("22.22.1").unwrap();
        let v2 = Version::parse("v22.22.2").unwrap();
        let v_pre = Version::parse("22.22.2-rc.1").unwrap();
        let v_pre2 = Version::parse("22.22.2-rc.2").unwrap();
        let v_build = Version::parse("22.22.2+build.1").unwrap();
        assert!(v1 < v_pre);
        assert!(v_pre < v_pre2);
        assert!(v_pre2 < v2);
        assert_eq!(v2, v_build);
        assert_eq!(v2.to_string(), "22.22.2");
        assert!(Version::parse("01.2.3").is_err());
        assert!(Version::parse("22.22").is_err());
        assert!(Version::parse("22.22.2.0").is_err());
        assert!(Version::parse("22.22.2 garbage").is_err());
    }

    #[test]
    fn npm_ranges_match_correctly() {
        let v22 = Version::parse("22.22.2").unwrap();
        let v24 = Version::parse("24.1.0").unwrap();
        let v20 = Version::parse("20.19.0").unwrap();

        for spec in [
            "22",
            "v22",
            "22.x",
            "22.*",
            "22.22",
            "22.22.x",
            "22.22.2",
            "=22.22.2",
            "^22.0.0",
            "^22",
            "~22.22.0",
            "~22.22",
            ">=22 <23",
            ">= 22 < 23",
            "20.x || 22.x",
            "22.20.0 - 22.23.0",
            "20 - 22",
            "*",
        ] {
            let r = Range::parse(spec).unwrap_or_else(|e| panic!("{spec}: {e}"));
            assert!(r.satisfies(&v22), "expected {spec} to match {v22}");
        }

        assert!(!Range::parse("22.22.1").unwrap().satisfies(&v22));
        assert!(!Range::parse("^22.23.0").unwrap().satisfies(&v22));
        assert!(!Range::parse("~22.21.0").unwrap().satisfies(&v22));
        assert!(!Range::parse(">22").unwrap().satisfies(&v22));
        assert!(Range::parse(">22").unwrap().satisfies(&v24));
        assert!(Range::parse("<=22").unwrap().satisfies(&v22));
        assert!(!Range::parse("<=22").unwrap().satisfies(&v24));
        assert!(Range::parse("20.x || 22.x").unwrap().satisfies(&v20));
        assert!(!Range::parse("20.x || 22.x").unwrap().satisfies(&v24));
    }

    #[test]
    fn impossible_and_ranges_match_nothing() {
        // Regression tests for node-semver 2.2.0 bug where empty intersection became OR
        let v22 = Version::parse("22.22.2").unwrap();
        let v23 = Version::parse("23.0.0").unwrap();
        let v24 = Version::parse("24.23.0").unwrap();

        for spec in [">=24 <23", ">=22 <22", ">22 <22", "=22.22.2 =24.0.0"] {
            let r = Range::parse(spec).unwrap();
            assert!(!r.satisfies(&v22), "{spec} must not match {v22}");
            assert!(!r.satisfies(&v23), "{spec} must not match {v23}");
            assert!(!r.satisfies(&v24), "{spec} must not match {v24}");
        }
    }

    #[test]
    fn rejects_invalid_and_garbage_ranges() {
        for bad in [
            "",
            "   ",
            "22 garbage",
            "22.22.2 foo",
            "../bad",
            "22 ||",
            "|| 22",
            ">=",
            "20 - 22 - 24",
            "x.1.0",
            "22.x.1",
            "01.2.3",
            "22.22.2.2",
            ">=22\n<23",
            "22\r\n24",
            "22\0",
        ] {
            assert!(Range::parse(bad).is_err(), "expected error for {bad:?}");
        }
    }

    #[test]
    fn prerelease_matching_follows_semver() {
        let v_pre = Version::parse("22.0.0-alpha.1").unwrap();
        assert!(!Range::parse(">=21.0.0").unwrap().satisfies(&v_pre));
        assert!(!Range::parse("*").unwrap().satisfies(&v_pre));
        assert!(Range::parse(">=22.0.0-alpha.0").unwrap().satisfies(&v_pre));
        assert!(!Range::parse(">=22.0.0-alpha.2").unwrap().satisfies(&v_pre));

        // Regression tests matching official npm node-semver upper-bound (-0) semantics
        let cases = [
            ("22.0.0-rc.1", ">=22.0.0-rc.1 <22", false),
            ("22.0.0-rc.1", ">=22.0.0-rc.1 <22.0.0", true),
            ("22.0.0-rc.1", ">=22.0.0-rc.1 <=22", true),
            ("22.0.0-rc.1", ">=22.0.0-rc.1 <23", true),
            ("22.0.0-rc.1", "^22.0.0-rc.1", true),
            ("23.0.0-alpha.1", ">=23.0.0-alpha.1 ^22.0.0-rc.1", false),
            ("22.1.0-alpha.1", ">=22.1.0-alpha.1 <22.1", false),
            ("22.1.0-alpha.1", ">=22.1.0-alpha.1 <22.1.0", true),
            ("22.1.0-alpha.1", ">=22.1.0-alpha.1 ~22.0.0", false),
            ("22.1.0-alpha.1", "~22.1.0-alpha.1", true),
            ("22.2.0-alpha.1", ">=22.2.0-alpha.1 ~22.1.0-alpha.1", false),
            ("23.0.0-alpha.1", ">=23.0.0-alpha.1 <=22", false),
            ("23.0.0-alpha.1", ">=23.0.0-alpha.1 22", false),
            ("23.0.0-alpha.1", ">=23.0.0-alpha.1 20 - 22", false),
        ];
        for (ver, range_str, expected) in cases {
            let v = Version::parse(ver).unwrap();
            let r = Range::parse(range_str).unwrap();
            assert_eq!(
                r.satisfies(&v),
                expected,
                "semver mismatch for {ver} against {range_str:?}"
            );
        }
    }

    #[test]
    fn npm_tilde_arrow_alias_normalizes_without_relaxing_the_grammar() {
        for tail in ["22.20.0", "22.20", "22", "22.20.x", "v22.20.0-rc.1", "*"] {
            let tilde = Range::parse(&format!("~{tail}")).unwrap();
            for gap in ["", " ", "\t"] {
                assert_eq!(Range::parse(&format!("~>{gap}{tail}")).unwrap(), tilde);
            }
        }
        let range = Range::parse("~>22.20.0").unwrap();
        let versions = ["22.20.0", "22.20.1", "22.21.0-rc.1", "22.21.0"];
        assert_eq!(
            versions
                .into_iter()
                .filter_map(|v| Version::parse(v).ok())
                .filter(|v| range.satisfies(v))
                .max(),
            Some(Version::new(22, 20, 1))
        );
        let upper = Version::parse("22.21.0-rc.1").unwrap();
        assert!(
            !Range::parse(">=22.21.0-rc.0 ~>22.20.0")
                .unwrap()
                .satisfies(&upper)
        );
        for bad in [
            "~>", "~> >", "~ >22", "~>>22", "~>=22", "~>22.x.1", "22 ||", "|| 22", "22.x.1",
            "x.1.0",
        ] {
            assert!(Range::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn caret_zero_major_semantics() {
        assert!(
            Range::parse("^0.2.3")
                .unwrap()
                .satisfies(&Version::parse("0.2.9").unwrap())
        );
        assert!(
            !Range::parse("^0.2.3")
                .unwrap()
                .satisfies(&Version::parse("0.3.0").unwrap())
        );
        assert!(
            Range::parse("^0.0.3")
                .unwrap()
                .satisfies(&Version::parse("0.0.3").unwrap())
        );
        assert!(
            !Range::parse("^0.0.3")
                .unwrap()
                .satisfies(&Version::parse("0.0.4").unwrap())
        );
    }
}
