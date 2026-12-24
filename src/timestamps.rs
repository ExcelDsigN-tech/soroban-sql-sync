//! RFC 3339 timestamps in the one format the API and ingestion use.
//!
//! `time`'s own RFC 3339 output drops trailing zeros (`.5Z`). The API has always
//! written fractional seconds in groups of three digits (`.500Z`), so clients
//! see the same text whichever date-time crate is used here.

use serde::{de, Deserialize, Deserializer, Serializer};
use time::{format_description::well_known::Rfc3339, OffsetDateTime, UtcOffset};

/// Formats `at` in UTC with a `Z` suffix and 0, 3, 6 or 9 fractional digits,
/// the fewest that lose nothing.
pub fn to_rfc3339(at: OffsetDateTime) -> String {
    let at = at.to_offset(UtcOffset::UTC);
    let fraction = match at.nanosecond() {
        0 => String::new(),
        ns if ns % 1_000_000 == 0 => format!(".{:03}", ns / 1_000_000),
        ns if ns % 1_000 == 0 => format!(".{:06}", ns / 1_000),
        ns => format!(".{ns:09}"),
    };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{fraction}Z",
        at.year(),
        u8::from(at.month()),
        at.day(),
        at.hour(),
        at.minute(),
        at.second(),
    )
}

/// For `#[serde(with = "crate::timestamps")]`.
pub fn serialize<S: Serializer>(at: &OffsetDateTime, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&to_rfc3339(*at))
}

/// Accepts any RFC 3339 offset and returns the same instant in UTC.
pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<OffsetDateTime, D::Error> {
    let text = String::deserialize(deserializer)?;
    parse_rfc3339(&text).map_err(de::Error::custom)
}

fn parse_rfc3339(text: &str) -> Result<OffsetDateTime, time::error::Parse> {
    OffsetDateTime::parse(text, &Rfc3339).map(|at| at.to_offset(UtcOffset::UTC))
}

/// For `#[serde(with = "crate::timestamps::option")]`: null when absent, and
/// otherwise the same RFC 3339 format as a required timestamp.
pub mod option {
    use super::*;

    pub fn serialize<S: Serializer>(
        at: &Option<OffsetDateTime>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match at {
            Some(at) => super::serialize(at, serializer),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<OffsetDateTime>, D::Error> {
        Option::<String>::deserialize(deserializer)?
            .map(|text| super::parse_rfc3339(&text).map_err(de::Error::custom))
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    // The expected strings were captured from chrono 0.4.46, which wrote these
    // timestamps before, so they must not change.
    #[test]
    fn output_matches_what_the_api_returned_with_chrono() {
        let new_year = datetime!(2026-01-01 00:00 UTC).unix_timestamp();
        for (seconds, nanos, expected) in [
            (new_year, 0, "2026-01-01T00:00:00Z"),
            (new_year, 500_000_000, "2026-01-01T00:00:00.500Z"),
            (new_year, 120_000_000, "2026-01-01T00:00:00.120Z"),
            (new_year, 123_000_000, "2026-01-01T00:00:00.123Z"),
            (new_year, 123_400_000, "2026-01-01T00:00:00.123400Z"),
            (new_year, 123_456_000, "2026-01-01T00:00:00.123456Z"),
            (new_year, 1_000, "2026-01-01T00:00:00.000001Z"),
            (new_year, 10_000, "2026-01-01T00:00:00.000010Z"),
            (new_year, 999_999_000, "2026-01-01T00:00:00.999999Z"),
            (new_year, 123_456_789, "2026-01-01T00:00:00.123456789Z"),
            (0, 0, "1970-01-01T00:00:00Z"),
            (-1, 999_000_000, "1969-12-31T23:59:59.999Z"),
            (253_402_300_799, 0, "9999-12-31T23:59:59Z"),
        ] {
            let at = OffsetDateTime::from_unix_timestamp(seconds).unwrap()
                + time::Duration::nanoseconds(nanos);
            assert_eq!(to_rfc3339(at), expected);
        }
    }

    #[test]
    fn other_offsets_are_written_in_utc() {
        assert_eq!(
            to_rfc3339(datetime!(2026-01-01 05:30:00.5 +05:30)),
            "2026-01-01T00:00:00.500Z"
        );
    }

    #[test]
    fn parsing_accepts_any_offset_and_needs_a_full_timestamp() {
        let parse = |text: &str| deserialize(serde_json::json!(text));
        for (text, expected) in [
            ("2026-01-01T00:00:00Z", datetime!(2026-01-01 00:00 UTC)),
            (
                "2026-01-01T05:30:00.5+05:30",
                datetime!(2026-01-01 00:00:00.5 UTC),
            ),
        ] {
            let at = parse(text).unwrap();
            assert_eq!(at, expected);
            assert_eq!(at.offset(), UtcOffset::UTC);
        }
        for bad in ["2026-01-01", "2026-01-01T00:00:00", ""] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }
}
