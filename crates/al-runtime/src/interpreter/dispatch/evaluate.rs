//! The text forms `Evaluate` reads into a Date, Time, DateTime, Duration or
//! Guid, from the server rows evaluate.* of `tests/fixtures/builtins_server.txt`
//! (platform 29.1, language 1033).
//!
//! Format number 9 reads the XML forms (`2026-01-05`, `13:30:01.5`,
//! `2026-01-05T13:30:01Z`). Without it a Date reads `01/05/26`, `2026-01-05`
//! or `010526`, and a Time reads `13:30:01` or `1:30 PM`. Each parser returns
//! `None` for text it does not read, which Evaluate reports as a failure.

use crate::interpreter::value::{Value, MS_PER_DAY};

use super::datetime::checked_al_date;

/// The text a failed `Evaluate` statement raises. Server rows
/// evaluate.int.bad.stmt and evaluate.date.bad.
pub(super) fn failure_text(target: &Value, raw: &str) -> String {
    match target {
        Value::Date(_) => format!(
            "The format of the Date '{raw}' does not match your device's date settings.\r\n\r\n\
             Make sure that the day, month, and year are in the correct order and use the correct \
             separator (such as - or /). Alternatively, you can always use the format 'yyyy-mm-dd'."
        ),
        _ => format!(
            "The value \"{raw}\" can't be evaluated into type {}.",
            target.type_name()
        ),
    }
}

/// A Date. An empty text is the undefined date 0D (row evaluate.date.empty).
pub(crate) fn parse_date(text: &str, xml: bool) -> Option<Value> {
    if text.is_empty() {
        return Some(Value::Date(0));
    }
    let parts: Vec<&str> = text.split(['/', '-', '.']).collect();
    let (year, month, day) = match parts.as_slice() {
        [y, m, d] if y.len() == 4 => (number(y)?, number(m)?, number(d)?),
        _ if xml => return None,
        [m, d, y] => (year_of(y)?, number(m)?, number(d)?),
        [digits] if digits.is_ascii() && matches!(digits.len(), 6 | 8) => (
            year_of(&digits[4..])?,
            number(&digits[..2])?,
            number(&digits[2..4])?,
        ),
        _ => return None,
    };
    checked_al_date(year, month, day).map(Value::Date)
}

/// A Time as milliseconds after midnight. An empty text is the undefined
/// time 0T.
pub(super) fn parse_time(text: &str, xml: bool) -> Option<Value> {
    if text.is_empty() {
        return Some(Value::UndefinedTime);
    }
    time_ms(text, xml).map(Value::Time)
}

/// A DateTime. Format 9 reads `yyyy-mm-ddThh:mm:ss[.f]Z`. Without it the
/// date and the time are separated by a space.
pub(super) fn parse_datetime(text: &str, xml: bool) -> Option<Value> {
    if text.is_empty() {
        return Some(Value::DateTime(0));
    }
    let (date, time) = if xml {
        let (date, time) = text.split_once('T')?;
        (date, time.strip_suffix('Z').unwrap_or(time))
    } else {
        text.split_once(' ')?
    };
    let Value::Date(days) = parse_date(date, xml)? else {
        return None;
    };
    if days == 0 {
        return None;
    }
    let ms = time_ms(time.trim(), xml)?;
    days.checked_mul(MS_PER_DAY)?
        .checked_add(ms)
        .map(Value::DateTime)
}

/// A Duration from `<number> <unit>` pairs, such as `2 hours` (row
/// evaluate.duration) or `1 day 30 minutes`.
pub(super) fn parse_duration(text: &str) -> Option<Value> {
    let (negative, text) = match text.strip_prefix('-') {
        Some(rest) => (true, rest.trim_start()),
        None => (false, text),
    };
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.is_empty() || !words.len().is_multiple_of(2) {
        return None;
    }
    let mut total = rust_decimal::Decimal::ZERO;
    for pair in words.chunks(2) {
        let count: rust_decimal::Decimal = pair[0].parse().ok()?;
        let unit: i64 = match pair[1].to_ascii_lowercase().as_str() {
            "day" | "days" => MS_PER_DAY,
            "hour" | "hours" => 3_600_000,
            "minute" | "minutes" => 60_000,
            "second" | "seconds" => 1_000,
            "millisecond" | "milliseconds" => 1,
            _ => return None,
        };
        total = total.checked_add(count.checked_mul(unit.into())?)?;
    }
    let ms = i64::try_from(total.round()).ok()?;
    Some(Value::Duration(if negative { -ms } else { ms }))
}

/// A Guid with or without braces, held braced and in capitals (rows
/// evaluate.guid and format.guid).
pub(super) fn parse_guid(text: &str) -> Option<Value> {
    let bare = text
        .strip_prefix('{')
        .and_then(|rest| rest.strip_suffix('}'))
        .unwrap_or(text);
    let groups: Vec<&str> = bare.split('-').collect();
    let lengths: Vec<usize> = groups.iter().map(|group| group.len()).collect();
    let hex = groups
        .iter()
        .all(|group| group.chars().all(|c| c.is_ascii_hexdigit()));
    (lengths == [8, 4, 4, 4, 12] && hex)
        .then(|| Value::Guid(format!("{{{}}}", bare.to_ascii_uppercase())))
}

/// `hh:mm[:ss[.f]]`, with ` AM` or ` PM` unless `xml`, or `hhmmss`.
fn time_ms(text: &str, xml: bool) -> Option<i64> {
    let upper = text.to_ascii_uppercase();
    let (clock, pm) = match (xml, upper.strip_suffix("PM"), upper.strip_suffix("AM")) {
        (false, Some(clock), _) => (clock.trim_end().to_string(), Some(true)),
        (false, _, Some(clock)) => (clock.trim_end().to_string(), Some(false)),
        _ => (upper.clone(), None),
    };
    let parts: Vec<&str> = clock.split(':').collect();
    let (hour, minute, seconds) = match parts.as_slice() {
        [h, m] if !xml => (number(h)?, number(m)?, "0"),
        [h, m, s] => (number(h)?, number(m)?, *s),
        [digits] if !xml && digits.len() == 6 => {
            (number(&digits[..2])?, number(&digits[2..4])?, &digits[4..])
        }
        _ => return None,
    };
    let (whole, fraction) = seconds.split_once('.').unwrap_or((seconds, ""));
    let second = number(whole)?;
    if fraction.len() > 3 || !fraction.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let millis = format!("{fraction:0<3}").parse::<i64>().ok()?;
    let hour = match pm {
        Some(_) if !(1..=12).contains(&hour) => return None,
        Some(true) => hour % 12 + 12,
        Some(false) => hour % 12,
        None => hour,
    };
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    Some(((hour * 60 + minute) * 60 + second) * 1_000 + millis)
}

/// A run of ASCII digits.
fn number(text: &str) -> Option<i64> {
    if text.is_empty() || !text.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// A year of two or four digits. Two digits read 00 to 29 as 2000 to 2029
/// and 30 to 99 as 1930 to 1999 (row evaluate.date.us reads `26` as 2026).
fn year_of(text: &str) -> Option<i64> {
    let year = number(text)?;
    match text.len() {
        2 if year < 30 => Some(2000 + year),
        2 => Some(1900 + year),
        4 => Some(year),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interpreter::value::al_days_from_ymd;

    #[test]
    fn the_parsers_read_the_forms_next_to_the_server_rows() {
        assert_eq!(
            parse_date("12/31/99", false),
            Some(Value::Date(al_days_from_ymd(1999, 12, 31)))
        );
        assert_eq!(
            parse_date("01/05/26", true),
            None,
            "format 9 reads yyyy-mm-dd only"
        );
        assert_eq!(parse_date("02/30/26", false), None);
        assert_eq!(parse_time("12:00 AM", false), Some(Value::Time(0)));
        assert_eq!(parse_time("12:15 PM", false), Some(Value::Time(44_100_000)));
        assert_eq!(
            parse_time("1:30 PM", true),
            None,
            "format 9 has no AM or PM"
        );
        assert_eq!(parse_time("24:00:00", false), None);
        assert_eq!(
            parse_duration("1 day 30 minutes"),
            Some(Value::Duration(MS_PER_DAY + 1_800_000))
        );
        assert_eq!(parse_duration("2 weeks"), None);
        assert_eq!(parse_duration("2"), None);
        assert_eq!(
            parse_guid("{abcdef01-2222-3333-4444-555555555555}"),
            Some(Value::Guid("{ABCDEF01-2222-3333-4444-555555555555}".into()))
        );
        assert_eq!(parse_guid("1111-2222"), None);
        assert_eq!(parse_datetime("2026-01-05 13:30", true), None);
    }
}
