//! Strict SemVer 2.0.0 parsing and comparison (handles optional leading `v`/`V` and `+build`).

use std::cmp::Ordering;
use std::fmt;

/// Parsed semantic version supporting `MAJOR.MINOR.PATCH[-PRERELEASE][+BUILD]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub prerelease: Vec<PreIdent>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreIdent {
    Numeric(u64),
    AlphaNum(String),
}

impl Version {
    /// Parse a version string such as `"0.3.0"`, `"v0.3.1"`, or `"1.2.3-rc.1+build.4"`.
    pub fn parse(input: &str) -> Option<Self> {
        let s = input.trim();
        let s = s.strip_prefix('v').or_else(|| s.strip_prefix('V')).unwrap_or(s);
        let (main_and_pre, _build) = match s.split_once('+') {
            Some((left, right)) => {
                if right.is_empty()
                    || !right
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
                {
                    return None;
                }
                (left, Some(right))
            }
            None => (s, None),
        };
        let (core, pre_opt) = match main_and_pre.split_once('-') {
            Some((left, right)) => (left, Some(right)),
            None => (main_and_pre, None),
        };

        let mut parts = core.split('.');
        let major = parse_num(parts.next()?)?;
        let minor = parse_num(parts.next()?)?;
        let patch = parse_num(parts.next()?)?;
        if parts.next().is_some() {
            return None;
        }

        let mut prerelease = Vec::new();
        if let Some(pre) = pre_opt {
            if pre.is_empty() {
                return None;
            }
            for seg in pre.split('.') {
                if seg.is_empty()
                    || !seg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                {
                    return None;
                }
                if seg.bytes().all(|b| b.is_ascii_digit()) {
                    prerelease.push(PreIdent::Numeric(parse_num(seg)?));
                } else {
                    prerelease.push(PreIdent::AlphaNum(seg.to_owned()));
                }
            }
        }

        Some(Self {
            major,
            minor,
            patch,
            prerelease,
        })
    }

    pub fn is_prerelease(&self) -> bool {
        !self.prerelease.is_empty()
    }
}

fn parse_num(seg: &str) -> Option<u64> {
    if seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if seg.len() > 1 && seg.starts_with('0') {
        return None;
    }
    seg.parse::<u64>().ok()
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        let core_cmp = (self.major, self.minor, self.patch).cmp(&(
            other.major,
            other.minor,
            other.patch,
        ));
        if core_cmp != Ordering::Equal {
            return core_cmp;
        }
        match (self.prerelease.is_empty(), other.prerelease.is_empty()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => {
                for (a, b) in self.prerelease.iter().zip(other.prerelease.iter()) {
                    let ord = match (a, b) {
                        (PreIdent::Numeric(x), PreIdent::Numeric(y)) => x.cmp(y),
                        (PreIdent::Numeric(_), PreIdent::AlphaNum(_)) => Ordering::Less,
                        (PreIdent::AlphaNum(_), PreIdent::Numeric(_)) => Ordering::Greater,
                        (PreIdent::AlphaNum(x), PreIdent::AlphaNum(y)) => x.cmp(y),
                    };
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
                self.prerelease.len().cmp(&other.prerelease.len())
            }
        }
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
        if !self.prerelease.is_empty() {
            f.write_str("-")?;
            for (i, ident) in self.prerelease.iter().enumerate() {
                if i > 0 {
                    f.write_str(".")?;
                }
                match ident {
                    PreIdent::Numeric(n) => write!(f, "{n}")?,
                    PreIdent::AlphaNum(s) => f.write_str(s)?,
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_orders_semver_correctly() {
        let v030 = Version::parse("0.3.0").unwrap();
        let v030_v = Version::parse("v0.3.0").unwrap();
        let v031 = Version::parse("v0.3.1").unwrap();
        let v040_alpha = Version::parse("0.4.0-alpha.1").unwrap();
        let v040_alpha2 = Version::parse("0.4.0-alpha.2").unwrap();
        let v040_alpha10 = Version::parse("0.4.0-alpha.10").unwrap();
        let v040 = Version::parse("0.4.0+build.99").unwrap();

        assert_eq!(v030, v030_v);
        assert!(v031 > v030);
        assert!(v040_alpha > v031);
        assert!(v040_alpha2 > v040_alpha);
        assert!(v040_alpha10 > v040_alpha2);
        assert!(v040 > v040_alpha10);
        assert!(!v040.is_prerelease());
        assert!(v040_alpha.is_prerelease());
        assert!(Version::parse("v01.2.3").is_none());
        assert!(Version::parse("1.2").is_none());
        assert!(Version::parse("1.2.3-").is_none());
    }
}
