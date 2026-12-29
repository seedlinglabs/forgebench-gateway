//! Scope names per UTC day and month, as `calendar_budgets.py` writes them.

use crate::text::{dump_list, is_blank, parse_list, string_list};
use gw_types::{JsonText, PyStyle, Value};

pub const CLIENT_NAMESPACE: &str = "standalone-policy-client";
pub const TEAM_NAMESPACE: &str = "standalone-policy-team";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Period {
    Day,
    Month,
}
impl Period {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Day => "day",
            Self::Month => "month",
        }
    }
    /// The name in the policy file and in balance reports.
    pub fn bound(self) -> &'static str {
        match self {
            Self::Day => "daily",
            Self::Month => "monthly",
        }
    }
}

/// `YYYY-MM-DD` and `YYYY-MM` for a Unix time in whole seconds.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Labels {
    pub day: String,
    pub month: String,
}
impl Labels {
    pub fn at(unix_seconds: i64) -> Self {
        // Days to a civil date, after Howard Hinnant's algorithm.
        let days = unix_seconds.div_euclid(86_400) + 719_468;
        let era = days.div_euclid(146_097);
        let doe = days.rem_euclid(146_097);
        let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = doy - (153 * mp + 2) / 5 + 1;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = yoe + era * 400 + i64::from(month <= 2);
        let month = format!("{year:04}-{month:02}");
        Self { day: format!("{month}-{day:02}"), month }
    }
    pub fn get(&self, period: Period) -> &str {
        match period {
            Period::Day => &self.day,
            Period::Month => &self.month,
        }
    }
}

pub fn scope_name(namespace: &str, owner: &str, period: Period, label: &str) -> String {
    dump_list(&["calendar-v1", namespace, owner, period.as_str(), label], PyStyle::Compact)
}

/// The parts of a scope that the standalone policy wrote.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ScopeParts {
    pub namespace: String,
    pub owner: String,
    pub period: Period,
    pub label: String,
}

/// None unless the policy could have written exactly this text.
pub fn parse_scope(scope: &str) -> Option<ScopeParts> {
    let [version, namespace, owner, period, label]: [String; 5] =
        parse_list(scope)?.try_into().ok()?;
    let period = match period.as_str() {
        "day" => Period::Day,
        "month" => Period::Month,
        _ => return None,
    };
    let known = version == "calendar-v1"
        && (namespace == CLIENT_NAMESPACE || namespace == TEAM_NAMESPACE)
        && !is_blank(&owner)
        && valid_label(period, &label)
        && scope_name(&namespace, &owner, period, &label) == scope;
    known.then_some(ScopeParts { namespace, owner, period, label })
}

/// The scopes in a group's binding, and whether an operation owns the group.
pub(crate) fn parse_binding(binding: &str) -> Option<(Vec<String>, bool)> {
    match JsonText::client(binding.as_bytes().to_vec().into()).ok()?.value() {
        Value::Object(members) => match <[_; 1]>::try_from(members).ok()? {
            [(tag, scopes)] if tag == "operation-v1" => Some((string_list(scopes)?, true)),
            _ => None,
        },
        list => Some((string_list(list)?, false)),
    }
}

fn valid_label(period: Period, label: &str) -> bool {
    let bytes = label.as_bytes();
    let number = |from: usize, to: usize| {
        let part = bytes.get(from..to)?;
        part.iter().try_fold(0u32, |n, b| b.is_ascii_digit().then(|| n * 10 + u32::from(b - b'0')))
    };
    let (Some(year), Some(month)) = (number(0, 4), number(5, 7)) else { return false };
    if year == 0 || !(1..=12).contains(&month) || bytes.get(4) != Some(&b'-') {
        return false;
    }
    if period == Period::Month {
        return bytes.len() == 7;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let last = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    bytes.len() == 10
        && bytes.get(7) == Some(&b'-')
        && number(8, 10).is_some_and(|day| (1..=last).contains(&day))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_dates() {
        for (time, day) in [
            (0, "1970-01-01"),
            (-1, "1969-12-31"),
            (951_782_400, "2000-02-29"),
            (1_798_761_599, "2026-12-31"),
            (1_798_761_600, "2027-01-01"),
        ] {
            assert_eq!(Labels::at(time).day, day);
            assert_eq!(Labels::at(time).month, day[..7]);
        }
    }

    #[test]
    fn only_canonical_scopes_parse() {
        let scope = scope_name(CLIENT_NAMESPACE, "a\u{e9}", Period::Day, "2028-02-29");
        assert_eq!(
            scope,
            r#"["calendar-v1","standalone-policy-client","a\u00e9","day","2028-02-29"]"#
        );
        assert_eq!(parse_scope(&scope).unwrap().owner, "a\u{e9}");
        for bad in [
            scope.replace(",", ", "),
            scope.replace("2028", "2027"),
            scope.replace("v1", "v2"),
            scope.replace("policy-client", "other"),
            scope.replace("day", "month"),
            scope.replace("2028-02-29", "20280229"),
        ] {
            assert_eq!(parse_scope(&bad), None, "{bad}");
        }
    }
}
