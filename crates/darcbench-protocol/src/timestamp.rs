//! UTC instants at the wire boundary.
//!
//! The signed representation uses exactly 0, 3, 6 or 9 fractional digits.
//! Trimming individual trailing zeroes changes historical signatures even
//! when the instant itself is unchanged. Keep this rule independent of the
//! date library's default printer.

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Timestamp(jiff::Timestamp);

impl Timestamp {
    pub fn now() -> Self {
        Self(jiff::Timestamp::now())
    }

    pub fn checked_sub(self, duration: Duration) -> Option<Self> {
        self.0.checked_sub(duration).ok().map(Self)
    }

    /// SQLite and the private history API have always used an explicit offset.
    pub fn to_rfc3339(self) -> String {
        format!("{}+00:00", self.to_string().trim_end_matches('Z'))
    }
}

impl FromStr for Timestamp {
    type Err = jiff::Error;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        input.parse().map(Self)
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let precision = match self.0.subsec_nanosecond() {
            0 => 0,
            n if n % 1_000_000 == 0 => 3,
            n if n % 1_000 == 0 => 6,
            _ => 9,
        };
        write!(f, "{:.precision$}", self.0)
    }
}

impl Serialize for Timestamp {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Timestamp {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn signed_utc_precision_and_the_index_encoding_are_stable() {
        for fraction in ["", ".120", ".123400", ".123456780"] {
            let prefix = format!("2026-08-14T02:03:04{fraction}");
            let json = format!("\"{prefix}Z\"");
            let time: Timestamp = serde_json::from_str(&json).unwrap();
            assert_eq!(serde_json::to_string(&time).unwrap(), json);
            assert_eq!(time.to_rfc3339(), format!("{prefix}+00:00"));
            assert_eq!(time.to_rfc3339().parse::<Timestamp>().unwrap(), time);
        }
        assert_eq!(
            "2026-08-14T00:03:04.1+02:00"
                .parse::<Timestamp>()
                .unwrap()
                .to_string(),
            "2026-08-13T22:03:04.100Z"
        );
        assert!("2026-08-14T00:03:04".parse::<Timestamp>().is_err());
        assert!("2026-02-29T00:03:04Z".parse::<Timestamp>().is_err());
    }

    #[test]
    fn impossible_retention_ages_are_refused_without_panicking() {
        assert!(Timestamp::now().checked_sub(Duration::MAX).is_none());
    }
}
