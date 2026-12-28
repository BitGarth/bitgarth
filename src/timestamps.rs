use jiff::Timestamp;
#[cfg(any(feature = "server", test))]
use jiff::{civil::Date, tz::Offset};

#[cfg(any(feature = "server", test))]
pub(crate) fn utc_date(value: Timestamp) -> Date {
    Offset::UTC.to_datetime(value).date()
}

/// Preserve the UTC offset and fractional precision of existing database keys
/// and API responses. SQLite compares several of these timestamps as text.
pub(crate) fn rfc3339(value: Timestamp) -> String {
    format!("{}+00:00", value.strftime(utc_pattern(value)))
}

fn utc_pattern(value: Timestamp) -> &'static str {
    match value.subsec_nanosecond() {
        0 => "%FT%T",
        n if n % 1_000_000 == 0 => "%FT%T%.3f",
        n if n % 1_000 == 0 => "%FT%T%.6f",
        _ => "%FT%T%.9f",
    }
}

#[cfg(feature = "server")]
pub(crate) fn cache_time_text(value: Timestamp) -> String {
    format!("{}Z", value.strftime(utc_pattern(value)))
}

#[cfg(all(test, not(bitgarth_db_unit_only)))]
mod tests {
    use super::*;

    #[test]
    fn keeps_database_precision_and_normalizes_offsets() {
        for fraction in ["", ".100", ".123400", ".123456700"] {
            let time = format!("2026-03-29T03:30:00{fraction}+02:00")
                .parse()
                .unwrap();
            assert_eq!(
                rfc3339(time),
                format!("2026-03-29T01:30:00{fraction}+00:00")
            );
            #[cfg(feature = "server")]
            assert_eq!(
                cache_time_text(time),
                format!("2026-03-29T01:30:00{fraction}Z")
            );
        }
    }
}
