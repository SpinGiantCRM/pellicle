//! Strict `major.minor.patch` versions, as compositors report them.

/// A release version. Parsing accepts a leading `v`, surrounding spaces and a
/// `-`/`+` suffix (`6.7.5-3.1`, `v0.57.2`), and rejects anything else
/// (`6.8`, `6.8.90.1`, `0.57.x`), so an odd version string never matches a
/// verified range by accident.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(pub u32, pub u32, pub u32);

impl Version {
    pub fn parse(text: &str) -> Option<Self> {
        let core = text.trim().trim_start_matches('v');
        let core = core.split(['-', '+']).next()?;
        let mut parts = core.split('.');
        let mut next = || -> Option<u32> {
            let p = parts.next()?;
            (!p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
                .then(|| p.parse().ok())
                .flatten()
        };
        let v = Self(next()?, next()?, next()?);
        parts.next().is_none().then_some(v)
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// Whether `v` falls in any `[first, end)` range.
pub fn in_ranges(v: Version, ranges: &[(Version, Version)]) -> bool {
    ranges.iter().any(|(first, end)| v >= *first && v < *end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_release_forms() {
        for (text, v) in [
            ("6.7.5", Version(6, 7, 5)),
            ("6.7.5-3.1", Version(6, 7, 5)),
            (" 6.8.0 ", Version(6, 8, 0)),
            ("v0.57.2", Version(0, 57, 2)),
            ("0.57.2-1", Version(0, 57, 2)),
            ("0.57.2+git", Version(0, 57, 2)),
        ] {
            assert_eq!(Version::parse(text), Some(v), "{text}");
        }
    }

    #[test]
    fn rejects_odd_forms() {
        for text in [
            "",
            "6.8",
            "6.8.",
            "6.8.90.1",
            "6.8.not-a-release",
            "0.57.x",
            "57",
            "a.b.c",
        ] {
            assert_eq!(Version::parse(text), None, "{text}");
        }
    }

    #[test]
    fn ranges_are_half_open() {
        let r = [(Version(6, 8, 0), Version(6, 8, 50))];
        assert!(in_ranges(Version(6, 8, 0), &r));
        assert!(in_ranges(Version(6, 8, 49), &r));
        assert!(!in_ranges(Version(6, 8, 50), &r));
        assert!(!in_ranges(Version(6, 80, 0), &r));
    }
}
