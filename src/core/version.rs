use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version(pub [u32; 4]);

impl Version {
    pub const ZERO: Self = Self([0, 0, 0, 0]);

    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        let without_v = trimmed
            .strip_prefix('v')
            .or_else(|| trimmed.strip_prefix('V'))
            .unwrap_or(trimmed);

        let numeric_prefix = without_v.split(['-', '+']).next().unwrap_or("");
        if numeric_prefix.is_empty() {
            return None;
        }

        let parts: Vec<&str> = numeric_prefix.split('.').collect();
        if parts.is_empty() || parts.len() > 4 {
            return None;
        }

        let mut segments = [0u32; 4];
        for (idx, part) in parts.iter().enumerate() {
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            segments[idx] = part.parse::<u32>().ok()?;
        }

        Some(Self(segments))
    }

    pub fn parse_or_zero(raw: &str) -> Self {
        Self::parse(raw).unwrap_or(Self::ZERO)
    }

    pub fn is_zero(&self) -> bool {
        *self == Self::ZERO
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0[3] == 0 {
            write!(f, "{}.{}.{}", self.0[0], self.0[1], self.0[2])
        } else {
            write!(
                f,
                "{}.{}.{}.{}",
                self.0[0], self.0[1], self.0[2], self.0[3]
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Version;

    #[test]
    fn parses_standard_and_prefixed_versions() {
        assert_eq!(Version::parse("v1.4.2"), Some(Version([1, 4, 2, 0])));
        assert_eq!(Version::parse("V1.4.2.0"), Some(Version([1, 4, 2, 0])));
        assert_eq!(Version::parse("v1.5.0-beta.1"), Some(Version([1, 5, 0, 0])));
        assert_eq!(Version::parse("2.0"), Some(Version([2, 0, 0, 0])));
        assert_eq!(Version::parse("3"), Some(Version([3, 0, 0, 0])));
        assert_eq!(Version::parse("1.2.3.4"), Some(Version([1, 2, 3, 4])));
    }

    #[test]
    fn rejects_invalid_versions_and_defaults_to_zero() {
        for raw in ["", "   ", "abc", "v", "1..2", ".1.2", "1.2.3.4.5", "-1.0.0"] {
            assert_eq!(Version::parse(raw), None, "expected None for {raw:?}");
            assert_eq!(Version::parse_or_zero(raw), Version::ZERO);
        }
    }

    #[test]
    fn compares_numerically_and_formats_display() {
        let v_1_10 = Version::parse("1.10.0").unwrap();
        let v_1_9 = Version::parse("1.9.9").unwrap();
        assert!(v_1_10 > v_1_9);
        assert_eq!(v_1_10.to_string(), "1.10.0");
        assert_eq!(Version([1, 4, 2, 5]).to_string(), "1.4.2.5");
        assert_eq!(Version::ZERO.to_string(), "0.0.0");
    }
}
