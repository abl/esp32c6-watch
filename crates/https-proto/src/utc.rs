//! Unix time to a UTC calendar date.
//!
//! The TLS library asks for the current date to check certificate validity, and
//! the watch only has seconds from NTP.

/// A UTC date and time in the Gregorian calendar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Civil {
    pub year: i32,
    /// 1-12.
    pub month: u8,
    /// 1-31.
    pub day: u8,
    /// 0-23.
    pub hour: u8,
    pub min: u8,
    /// 0-59: Unix time has no leap seconds.
    pub sec: u8,
}

/// 9999-12-31 23:59:59, the last second a certificate date can express.
const LAST: u64 = 253_402_300_799;

const SECS_PER_DAY: u64 = 86_400;
/// Days from 0000-03-01 to 1970-01-01.
const EPOCH_SHIFT: u64 = 719_468;
/// Days in the 400 years after which the calendar repeats.
const DAYS_PER_ERA: u64 = 146_097;

/// Converts seconds since 1970-01-01 00:00:00 UTC.
///
/// Times after the year 9999 give its last second. That is past the end of any
/// ordinary certificate, so a nonsense clock fails the check instead of
/// wrapping around to a date that passes it.
//
// Howard Hinnant's `civil_from_days`. Years are counted from 1 March, which
// puts the leap day last, where it shifts no other month. The bounds in the
// comments are why nothing here can overflow or truncate.
#[allow(clippy::arithmetic_side_effects)]
pub fn from_unix(secs: u64) -> Civil {
    let secs = secs.min(LAST);
    let time = secs % SECS_PER_DAY;
    let days = secs / SECS_PER_DAY + EPOCH_SHIFT;
    let era = days / DAYS_PER_ERA; // 4..=24
    let day_of_era = days % DAYS_PER_ERA; // 0..=146_096
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365; // 0..=399
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100); // 0..=365
    let march_month = (5 * day_of_year + 2) / 153; // 0 = March ..= 11 = February
    let day = day_of_year - (153 * march_month + 2) / 5 + 1; // 1..=31
    let month = if march_month < 10 {
        march_month + 3
    } else {
        march_month - 9
    }; // 1..=12
    let year = era * 400 + year_of_era + u64::from(month <= 2); // 1970..=9999
    Civil {
        year: year as i32,
        month: month as u8,
        day: day as u8,
        hour: (time / 3_600) as u8,
        min: (time / 60 % 60) as u8,
        sec: (time % 60) as u8,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn civil(year: i32, month: u8, day: u8, hour: u8, min: u8, sec: u8) -> Civil {
        Civil {
            year,
            month,
            day,
            hour,
            min,
            sec,
        }
    }

    // Expected values come from `date -u -r <secs>`, not from this code.
    #[test]
    fn known_instants() {
        for (secs, want) in [
            (0, civil(1970, 1, 1, 0, 0, 0)),
            (86_399, civil(1970, 1, 1, 23, 59, 59)),
            (86_400, civil(1970, 1, 2, 0, 0, 0)),
            (951_782_400, civil(2000, 2, 29, 0, 0, 0)),
            (1_000_000_000, civil(2001, 9, 9, 1, 46, 40)),
            (1_709_164_800, civil(2024, 2, 29, 0, 0, 0)),
            (1_735_689_599, civil(2024, 12, 31, 23, 59, 59)),
            (1_735_689_600, civil(2025, 1, 1, 0, 0, 0)),
            (2_147_483_648, civil(2038, 1, 19, 3, 14, 8)),
            (4_294_967_296, civil(2106, 2, 7, 6, 28, 16)),
        ] {
            assert_eq!(from_unix(secs), want, "{secs}");
        }
    }

    #[test]
    fn year_2100_is_not_a_leap_year() {
        assert_eq!(from_unix(4_107_542_399), civil(2100, 2, 28, 23, 59, 59));
        assert_eq!(from_unix(4_107_542_400), civil(2100, 3, 1, 0, 0, 0));
    }

    /// Walks a calendar kept only by month lengths, so an error in the closed
    /// formula cannot hide in the expected values.
    #[test]
    fn every_day_from_1970_to_2110_matches_a_day_by_day_calendar() {
        let (mut year, mut month, mut day) = (1970, 1u8, 1u8);
        let mut midnight = 0u64;
        while year <= 2110 {
            assert_eq!(from_unix(midnight), civil(year, month, day, 0, 0, 0));
            assert_eq!(
                from_unix(midnight + 45_296),
                civil(year, month, day, 12, 34, 56)
            );
            assert_eq!(
                from_unix(midnight + 86_399),
                civil(year, month, day, 23, 59, 59)
            );
            let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
            let month_len = match month {
                2 if leap => 29,
                2 => 28,
                4 | 6 | 9 | 11 => 30,
                _ => 31,
            };
            midnight += 86_400;
            day += 1;
            if day > month_len {
                (day, month) = (1, month + 1);
            }
            if month > 12 {
                (month, year) = (1, year + 1);
            }
        }
        assert_eq!(midnight / 86_400, 51_499); // 141 years, 34 of them leap
    }

    #[test]
    fn far_future_saturates_at_the_end_of_year_9999() {
        let end = civil(9999, 12, 31, 23, 59, 59);
        assert_eq!(from_unix(253_402_300_798), civil(9999, 12, 31, 23, 59, 58));
        assert_eq!(from_unix(253_402_300_799), end);
        assert_eq!(from_unix(253_402_300_800), end);
        assert_eq!(from_unix(u64::MAX), end);
    }
}
