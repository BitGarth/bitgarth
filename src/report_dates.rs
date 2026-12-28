use crate::models::UserTimezone;
use jiff::{Timestamp, civil::Date};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DateBoundaryKind {
    StartOfDay,
    EndOfDay,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LocalReportDateRange {
    from: Date,
    to: Date,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocalReportDateRangeError {
    InvertedRange,
}

impl LocalReportDateRange {
    pub(crate) fn new(from: Date, to: Date) -> Result<Self, LocalReportDateRangeError> {
        if from > to {
            return Err(LocalReportDateRangeError::InvertedRange);
        }
        Ok(Self { from, to })
    }

    pub(crate) fn from(self) -> Date {
        self.from
    }

    pub(crate) fn to(self) -> Date {
        self.to
    }

    /// `Some(year)` when the range spans exactly Jan 1 – Dec 31 of one calendar year.
    pub(crate) fn full_calendar_year(self) -> Option<i16> {
        let year = self.from.year();
        let starts_on_jan_first = self.from.month() == 1 && self.from.day() == 1;
        let ends_on_dec_last = self.to == Date::new(year, 12, 31).ok()?;
        if starts_on_jan_first && ends_on_dec_last {
            Some(year)
        } else {
            None
        }
    }
}

/// Full calendar-year range (Jan 1 – Dec 31) for `year`.
pub(crate) fn calendar_year_range(year: i16) -> Option<LocalReportDateRange> {
    LocalReportDateRange::new(Date::new(year, 1, 1).ok()?, Date::new(year, 12, 31).ok()?).ok()
}

/// The year the dial should display for `range`, or `None` for a custom span.
///
/// A range that exactly matches `current_year_preset` (which may be year-to-date)
/// shows that preset's year; any full calendar year shows its own year.
pub(crate) fn displayed_calendar_year(
    range: LocalReportDateRange,
    current_year_preset: Option<LocalReportDateRange>,
) -> Option<i16> {
    if let Some(year) = range.full_calendar_year() {
        return Some(year);
    }
    current_year_preset
        .filter(|preset| *preset == range)
        .map(|preset| preset.from().year())
}

/// The range to apply when stepping the dial to `target_year`.
///
/// Stepping onto the current year reuses `current_year_preset` (so a year-to-date
/// span is preserved); any other year uses the full calendar year.
pub(crate) fn dial_year_range(
    target_year: i16,
    current_year: i16,
    current_year_preset: Option<LocalReportDateRange>,
) -> Option<LocalReportDateRange> {
    if target_year == current_year {
        current_year_preset
    } else {
        calendar_year_range(target_year)
    }
}

impl std::fmt::Display for LocalReportDateRangeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvertedRange => write!(f, "Start date must be on or before end date"),
        }
    }
}

pub(crate) fn local_report_date_to_utc_boundary(
    date: Date,
    timezone: UserTimezone,
    kind: DateBoundaryKind,
) -> Timestamp {
    let zone = timezone.zone();
    let boundary = |day: Date| {
        let midnight = day.at(0, 0, 0, 0);
        // Prefer the first occurrence of midnight, or the first valid minute
        // after a gap. Keep the UTC fallback for dates skipped entirely.
        for minute in 0..=180 {
            let candidate = midnight + jiff::SignedDuration::from_mins(minute);
            let local = zone.to_ambiguous_timestamp(candidate);
            if !matches!(local.offset(), jiff::tz::AmbiguousOffset::Gap { .. }) {
                return local.earlier().unwrap_or(Timestamp::MAX);
            }
        }
        jiff::tz::Offset::UTC
            .to_timestamp(midnight)
            .unwrap_or(Timestamp::MAX)
    };
    match kind {
        DateBoundaryKind::StartOfDay => boundary(date),
        DateBoundaryKind::EndOfDay => date
            .tomorrow()
            .map(|next| boundary(next) - jiff::SignedDuration::from_secs(1))
            .unwrap_or(Timestamp::MAX),
    }
}

#[cfg(all(test, not(bitgarth_db_unit_only)))]
mod tests {
    use super::*;

    fn date(year: i16, month: i8, day: i8) -> Date {
        Date::new(year, month, day).expect("valid date")
    }

    #[test]
    fn local_report_date_range_accepts_ordered_dates() {
        let from = Date::new(2026, 1, 1).expect("valid date");
        let to = Date::new(2026, 12, 31).expect("valid date");

        let range = LocalReportDateRange::new(from, to).expect("range should validate");
        assert_eq!(range.from(), from);
        assert_eq!(range.to(), to);
    }

    #[test]
    fn full_calendar_year_recognizes_jan_to_dec_span() {
        let range = LocalReportDateRange::new(date(2024, 1, 1), date(2024, 12, 31)).expect("valid");
        assert_eq!(range.full_calendar_year(), Some(2024));
    }

    #[test]
    fn full_calendar_year_rejects_year_to_date_span() {
        let range = LocalReportDateRange::new(date(2026, 1, 1), date(2026, 3, 31)).expect("valid");
        assert_eq!(range.full_calendar_year(), None);
    }

    #[test]
    fn full_calendar_year_rejects_non_january_start() {
        let range = LocalReportDateRange::new(date(2024, 2, 1), date(2024, 12, 31)).expect("valid");
        assert_eq!(range.full_calendar_year(), None);
    }

    #[test]
    fn calendar_year_range_spans_whole_year() {
        let range = calendar_year_range(2023).expect("range should exist");
        assert_eq!(range.from(), date(2023, 1, 1));
        assert_eq!(range.to(), date(2023, 12, 31));
    }

    #[test]
    fn displayed_calendar_year_uses_full_year_directly() {
        let range = calendar_year_range(2022).expect("range");
        assert_eq!(displayed_calendar_year(range, None), Some(2022));
    }

    #[test]
    fn displayed_calendar_year_matches_year_to_date_preset() {
        let ytd = LocalReportDateRange::new(date(2026, 1, 1), date(2026, 3, 31)).expect("valid");
        assert_eq!(displayed_calendar_year(ytd, Some(ytd)), Some(2026));
    }

    #[test]
    fn displayed_calendar_year_returns_none_for_custom_span() {
        let custom = LocalReportDateRange::new(date(2025, 3, 1), date(2026, 8, 15)).expect("valid");
        let preset = LocalReportDateRange::new(date(2026, 1, 1), date(2026, 3, 31)).expect("valid");
        assert_eq!(displayed_calendar_year(custom, Some(preset)), None);
    }

    #[test]
    fn dial_year_range_reuses_preset_for_current_year() {
        let ytd = LocalReportDateRange::new(date(2026, 1, 1), date(2026, 3, 31)).expect("valid");
        assert_eq!(dial_year_range(2026, 2026, Some(ytd)), Some(ytd));
    }

    #[test]
    fn dial_year_range_uses_full_year_for_other_years() {
        assert_eq!(dial_year_range(2024, 2026, None), calendar_year_range(2024));
    }

    #[test]
    fn local_report_date_range_rejects_inverted_dates() {
        let from = Date::new(2026, 12, 31).expect("valid date");
        let to = Date::new(2026, 1, 1).expect("valid date");

        let result = LocalReportDateRange::new(from, to);
        assert_eq!(result, Err(LocalReportDateRangeError::InvertedRange));
    }

    #[test]
    fn transaction_filter_boundaries_recover_the_selected_local_day() {
        let day = date(2026, 3, 8);
        for name in ["Asia/Tokyo", "America/New_York"] {
            let zone: UserTimezone = name.parse().unwrap();
            for kind in [DateBoundaryKind::StartOfDay, DateBoundaryKind::EndOfDay] {
                let at = local_report_date_to_utc_boundary(day, zone, kind);
                assert_eq!(zone.local_date(at), day);
            }
        }
    }

    #[test]
    fn start_of_day_uses_user_timezone_in_winter() {
        let date = Date::new(2026, 1, 21).expect("valid date");
        let boundary = local_report_date_to_utc_boundary(
            date,
            "America/New_York".parse().expect("valid timezone"),
            DateBoundaryKind::StartOfDay,
        );

        assert_eq!(
            boundary,
            "2026-01-21T05:00:00Z"
                .parse::<Timestamp>()
                .expect("valid timestamp")
        );
    }

    #[test]
    fn end_of_day_uses_user_timezone_in_winter() {
        let date = Date::new(2026, 1, 21).expect("valid date");
        let boundary = local_report_date_to_utc_boundary(
            date,
            "America/New_York".parse().expect("valid timezone"),
            DateBoundaryKind::EndOfDay,
        );

        assert_eq!(
            boundary,
            "2026-01-22T04:59:59Z"
                .parse::<Timestamp>()
                .expect("valid timestamp")
        );
    }

    #[test]
    fn repeated_hour_is_included_in_the_report_day() {
        let day = date(2026, 10, 25);
        let zone = "Europe/Amsterdam".parse().unwrap();
        let start = local_report_date_to_utc_boundary(day, zone, DateBoundaryKind::StartOfDay);
        let end = local_report_date_to_utc_boundary(day, zone, DateBoundaryKind::EndOfDay);
        assert_eq!(end.duration_since(start).as_secs() + 1, 25 * 3600);
    }

    #[test]
    fn end_of_day_handles_dst_short_day() {
        let date = Date::new(2026, 3, 29).expect("valid date");
        let boundary = local_report_date_to_utc_boundary(
            date,
            "Europe/Amsterdam".parse().expect("valid timezone"),
            DateBoundaryKind::EndOfDay,
        );

        assert_eq!(
            boundary,
            "2026-03-29T21:59:59Z"
                .parse::<Timestamp>()
                .expect("valid timestamp")
        );
    }
}
