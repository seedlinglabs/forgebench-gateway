//! UTC calendar days as Python's `date` counts them.

/// Whole days since 1970-01-01, in the years 1 to 9999.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct UtcDay(i64);

const FIRST: i64 = -719_162; // 0001-01-01
const LAST: i64 = 2_932_896; // 9999-12-31

impl UtcDay {
    pub fn from_days(days: i64) -> Option<Self> {
        (FIRST..=LAST).contains(&days).then_some(Self(days))
    }

    /// The day that contains this moment. Out of range clamps, which every ledger then refuses.
    pub fn at(seconds: f64) -> Self {
        Self(((seconds / 86400.0).floor() as i64).clamp(FIRST, LAST))
    }

    pub fn new(year: i64, month: i64, day: i64) -> Option<Self> {
        if !(1..=9999).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
            return None;
        }
        let y = if month <= 2 { year - 1 } else { year };
        let era = y.div_euclid(400);
        let yoe = y.rem_euclid(400);
        let doy = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
        let result = Self(era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468);
        (result.civil() == (year, month, day)).then_some(result)
    }

    /// Exactly `YYYY-MM-DD`.
    pub fn parse(text: &str) -> Option<Self> {
        let b = text.as_bytes();
        if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
            return None;
        }
        Self::new(digits(&b[..4])?, digits(&b[5..7])?, digits(&b[8..])?)
    }

    pub fn civil(self) -> (i64, i64, i64) {
        let z = self.0 + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        (yoe + era * 400 + i64::from(month <= 2), month, doy - (153 * mp + 2) / 5 + 1)
    }

    pub fn days(self) -> i64 {
        self.0
    }

    /// `YYYY-MM`
    pub fn month(self) -> String {
        let (year, month, _) = self.civil();
        format!("{year:04}-{month:02}")
    }

    /// `YYYY-MM-DD`
    pub fn iso(self) -> String {
        let (year, month, day) = self.civil();
        format!("{year:04}-{month:02}-{day:02}")
    }

    /// `YYYY-MM:DD:`, the start of every attempt ID admitted on this day.
    pub fn label(self) -> String {
        let (year, month, day) = self.civil();
        format!("{year:04}-{month:02}:{day:02}:")
    }

    /// The day in an attempt ID, if it is in its one valid form with a nonblank rest.
    pub fn of_attempt(attempt: &str) -> Option<Self> {
        let b = attempt.as_bytes();
        if b.len() < 12
            || b[4] != b'-'
            || b[7] != b':'
            || b[10] != b':'
            || gw_types::text::is_blank(attempt.get(11..)?)
        {
            return None;
        }
        Self::new(digits(&b[..4])?, digits(&b[5..7])?, digits(&b[8..10])?)
    }
}

fn digits(text: &[u8]) -> Option<i64> {
    text.iter().try_fold(0, |n, b| b.is_ascii_digit().then(|| n * 10 + i64::from(b - b'0')))
}

/// First and last day of `YYYY-MM`.
pub(crate) fn month_days(month: &str) -> Option<(UtcDay, UtcDay)> {
    let first = UtcDay::parse(&format!("{month}-01"))?;
    let (year, number, _) = first.civil();
    let last = (28..=31).rev().find_map(|day| UtcDay::new(year, number, day))?;
    Some((first, last))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_day_round_trips() {
        let mut before = (0, 12, 31);
        for days in FIRST..=LAST {
            let day = UtcDay(days);
            let (y, m, d) = day.civil();
            assert_eq!(UtcDay::new(y, m, d), Some(day));
            assert!((y, m, d) > before && (d == before.2 + 1 || d == 1), "{before:?} {y}-{m}-{d}");
            before = (y, m, d);
        }
        assert_eq!(before, (9999, 12, 31));
        assert_eq!(UtcDay(20_814).iso(), "2026-12-27");
        assert_eq!(UtcDay::at(-0.5).iso(), "1969-12-31");
    }

    #[test]
    fn attempts() {
        let day = |text| UtcDay::of_attempt(text).map(UtcDay::iso);
        assert_eq!(day("2024-02:29:x").as_deref(), Some("2024-02-29"));
        for bad in [
            "2023-02:29:x",
            "2024-02:29:",
            "2024-02:29: ",
            "2024-2:29:xx",
            "0000-01:01:x",
            "２024-02:29:x",
            "",
        ] {
            assert_eq!(day(bad), None, "{bad}");
        }
        let (first, last) = month_days("2024-02").unwrap();
        assert_eq!((first.iso().as_str(), last.iso().as_str()), ("2024-02-01", "2024-02-29"));
        assert_eq!(month_days("2024-13"), None);
    }
}
