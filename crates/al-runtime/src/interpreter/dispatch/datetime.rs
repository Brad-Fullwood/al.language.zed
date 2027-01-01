//! Date, Time and DateTime builtins, and the clock they read.
//!
//! The clock functions are the only place the interpreter reads wall time, so
//! a test can pin WORKDATE without pinning the host clock.

use crate::interpreter::eval_error;
use crate::interpreter::scope::Eval;
use crate::interpreter::value::Value;

use super::DispatchCtx;

/// `CreateDateTime(date, time)` — combine a Date and Time into a DateTime.
///
/// Carriers: `Date` is days since the AL epoch, `Time` is milliseconds since
/// midnight, `DateTime` is milliseconds since the AL epoch — so the result is
/// `days * MS_PER_DAY + time_ms`.
pub(super) fn builtin_createdatetime(args: &[Value]) -> Eval {
    match args {
        [Value::Date(d), time @ (Value::Time(_) | Value::UndefinedTime)] => {
            // 0T adds no milliseconds, so the result is midnight of the date, as before.
            let t = match time {
                Value::Time(t) => *t,
                _ => 0,
            };
            match d
                .checked_mul(crate::interpreter::value::MS_PER_DAY)
                .and_then(|ms| ms.checked_add(t))
            {
                Some(dt) => Eval::Normal(Value::DateTime(dt)),
                None => eval_error("CreateDateTime: datetime overflow"),
            }
        }
        [a, b] => eval_error(format!(
            "CreateDateTime expects (Date, Time), got ({}, {})",
            a.type_name(),
            b.type_name()
        )),
        _ => eval_error("CreateDateTime expects exactly 2 arguments"),
    }
}

/// `Date2DMY(date, what)` — extract day (1), month (2) or year (3).
pub(super) fn builtin_date2dmy(args: &[Value]) -> Eval {
    let (date, what) = match args {
        [Value::Date(d), Value::Integer(w)] => (*d, *w),
        _ => return eval_error("Date2DMY expects (Date, Integer)"),
    };
    // Server row date2dmy.zero (builtins_server.txt).
    if date == 0 {
        return crate::interpreter::coded_error("The date is not valid.", "DateInvalid");
    }
    let (year, month, day) = crate::interpreter::value::ymd_from_al_days(date);
    let part = match what {
        1 => day,
        2 => month,
        3 => year,
        // Server row date2dmy.bad (builtins_server.txt).
        other => {
            return crate::interpreter::coded_error(format!(
                "The value of DATE2DMY parameter 2 is outside of the permitted range. The current value is: {other}. The permitted range is: from 1 to 3."
            ), "OutsidePermittedRange")
        }
    };
    Eval::Normal(Value::Integer(part))
}

/// `DMY2Date(day [, month [, year]])` — build a Date; omitted month/year come
/// from the session work date (BC behaviour).
pub(super) fn builtin_dmy2date(args: &[Value], ctx: &mut DispatchCtx) -> Eval {
    if args.is_empty() || args.len() > 3 {
        return eval_error("DMY2Date expects 1 to 3 arguments");
    }
    let mut parts = [0i64; 3];
    for (i, arg) in args.iter().enumerate() {
        match arg {
            Value::Integer(n) => parts[i] = *n,
            other => {
                return eval_error(format!(
                    "DMY2Date expects Integer arguments, got {}",
                    other.type_name()
                ))
            }
        }
    }
    let work = current_work_date(ctx);
    let (work_year, work_month, _) = crate::interpreter::value::ymd_from_al_days(work);
    let day = parts[0];
    let month = if args.len() >= 2 {
        parts[1]
    } else {
        work_month
    };
    let year = if args.len() >= 3 { parts[2] } else { work_year };
    match checked_al_date(year, month, day) {
        Some(date) => Eval::Normal(Value::Date(date)),
        None => dmy2date_error(year, month, day),
    }
}

/// Server rows dmy2date.bad, dmy2date.day32 and dmy2date.month13 name the
/// parameter that is out of range. A bad year keeps the older text, since no
/// server row covers it.
fn dmy2date_error(year: i64, month: i64, day: i64) -> Eval {
    if (1..=9999).contains(&year) {
        if !(1..=12).contains(&month) {
            return crate::interpreter::coded_error(format!(
                "The value of DMY2Date parameter 2 is outside of the permitted range. The current value is: {month}. The permitted range is: from 1 to 12."
            ), "OutsidePermittedRange");
        }
        let max_day = days_in_month(year, month);
        if !(1..=max_day).contains(&day) {
            return crate::interpreter::coded_error(format!(
                "The value of DMY2Date parameter 1 is outside of the permitted range. The current value is: {day}. The permitted range is: from 1 to {max_day}."
            ), "OutsidePermittedRange");
        }
    }
    eval_error(format!(
        "DMY2Date: {day}/{month}/{year} is not a valid date"
    ))
}

/// Days in `month` of `year`. The caller checks that `month` is 1 to 12.
fn days_in_month(year: i64, month: i64) -> i64 {
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        _ => 28,
    }
}

/// Validate a year/month/day and convert it to the AL day carrier.
pub(super) fn checked_al_date(year: i64, month: i64, day: i64) -> Option<i64> {
    if !(1..=9999).contains(&year) || !(1..=12).contains(&month) {
        return None;
    }
    let max_day = days_in_month(year, month);
    if !(1..=max_day).contains(&day) {
        return None;
    }
    Some(crate::interpreter::value::al_days_from_ymd(
        year, month, day,
    ))
}

/// `DT2Date(datetime)` — the date part of a DateTime.
pub(super) fn builtin_dt2date(args: &[Value]) -> Eval {
    match args {
        [Value::DateTime(dt)] => Eval::Normal(Value::Date(
            dt.div_euclid(crate::interpreter::value::MS_PER_DAY),
        )),
        _ => eval_error("DT2Date expects exactly 1 DateTime argument"),
    }
}

/// `DT2Time(datetime)` — the time part of a DateTime.
pub(super) fn builtin_dt2time(args: &[Value]) -> Eval {
    match args {
        // 0DT has no time part. Its time is the undefined time, not midnight.
        [Value::DateTime(0)] => Eval::Normal(Value::UndefinedTime),
        [Value::DateTime(dt)] => Eval::Normal(Value::Time(
            dt.rem_euclid(crate::interpreter::value::MS_PER_DAY),
        )),
        _ => eval_error("DT2Time expects exactly 1 DateTime argument"),
    }
}

/// The effective session work date: the value set through `WorkDate(d)`, or
/// today (BC's session default) when never set.
fn current_work_date(ctx: &DispatchCtx) -> i64 {
    ctx.work_date.unwrap_or_else(clock_today)
}

/// `WorkDate([newdate])` — read or set the session work date.
pub(super) fn builtin_workdate(args: &[Value], ctx: &mut DispatchCtx) -> Eval {
    match args {
        [] => Eval::Normal(Value::Date(current_work_date(ctx))),
        [Value::Date(d)] => {
            ctx.work_date = Some(*d);
            Eval::Normal(Value::Date(*d))
        }
        [v] => eval_error(format!("WorkDate expects a Date, got {}", v.type_name())),
        _ => eval_error("WorkDate expects at most 1 argument"),
    }
}

/// The date `Evaluate` reads into a Date from `t` (today), `w` (the work
/// date) or a day number of the work date's month, in either letter case
/// (server rows evaluate.date.t, evaluate.date.w and evaluate.date.day).
/// `None` for any other text, and with format number 9.
pub(super) fn relative_date(args: &[Value], ctx: &DispatchCtx) -> Option<i64> {
    let text = match args {
        [Value::Date(_), Value::Text(text) | Value::Code(text)]
        | [Value::Date(_), Value::Text(text) | Value::Code(text), Value::Integer(0)] => text.trim(),
        _ => return None,
    };
    if text.eq_ignore_ascii_case("t") {
        return Some(clock_today());
    }
    if text.eq_ignore_ascii_case("w") {
        return Some(current_work_date(ctx));
    }
    if text.is_empty() || text.len() > 2 || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let day: i64 = text.parse().ok()?;
    let (year, month, _) = crate::interpreter::value::ymd_from_al_days(current_work_date(ctx));
    checked_al_date(year, month, day)
}

/// Signed milliseconds since the Unix epoch.
fn unix_now_ms() -> i64 {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_millis()).expect("system time exceeds i64"),
        Err(error) => {
            -i64::try_from(error.duration().as_millis()).expect("system time exceeds i64")
        }
    }
}

/// Current date as days since the AL epoch (0001-01-01).
pub(crate) fn clock_today() -> i64 {
    unix_now_ms() / crate::interpreter::value::MS_PER_DAY
        + crate::interpreter::value::AL_EPOCH_TO_UNIX_DAYS
}

/// Current wall-clock time as milliseconds since midnight UTC.
pub(crate) fn clock_time() -> i64 {
    unix_now_ms().rem_euclid(crate::interpreter::value::MS_PER_DAY)
}

/// Current date-time as milliseconds since the AL epoch (0001-01-01).
pub(crate) fn clock_current_datetime() -> i64 {
    unix_now_ms()
        + crate::interpreter::value::AL_EPOCH_TO_UNIX_DAYS * crate::interpreter::value::MS_PER_DAY
}

/// Monday = 1 … Sunday = 7 for an AL day count.
pub(super) fn weekday_of(date: i64) -> i64 {
    // 1970-01-01, day AL_EPOCH_TO_UNIX_DAYS, was a Thursday.
    let unix = date - crate::interpreter::value::AL_EPOCH_TO_UNIX_DAYS;
    (unix.rem_euclid(7) + 3) % 7 + 1
}

/// The ISO week number of an AL day count and the year that week belongs
/// to: the year of its Thursday.
pub(super) fn iso_week(date: i64) -> (i64, i64) {
    let thursday = date - weekday_of(date) + 4;
    let (year, _, _) = crate::interpreter::value::ymd_from_al_days(thursday);
    let week = (thursday - crate::interpreter::value::al_days_from_ymd(year, 1, 1)) / 7 + 1;
    (week, year)
}

/// `Date2DWY(date, what)` — 1: weekday (Monday = 1), 2: ISO week number,
/// 3: the year that week belongs to.
pub(super) fn builtin_date2dwy(args: &[Value]) -> Eval {
    let (date, what) = match args {
        [Value::Date(d), Value::Integer(w)] => (*d, *w),
        _ => return eval_error("Date2DWY expects (Date, Integer)"),
    };
    if date == 0 {
        return eval_error("Date2DWY is undefined for 0D");
    }
    let weekday = weekday_of(date);
    let (week, year) = iso_week(date);
    match what {
        1 => Eval::Normal(Value::Integer(weekday)),
        2 => Eval::Normal(Value::Integer(week)),
        3 => Eval::Normal(Value::Integer(year)),
        other => eval_error(format!(
            "Date2DWY: the what argument must be 1, 2 or 3, got {other}"
        )),
    }
}

/// `CalcDate(formula[, date])` for the invariant date formula language:
/// terms such as `WD2` (next Tuesday), `+1D`, `-2W`, `3M`, `1Q`, `1Y`, and `CD`/`CW`/`CM`/`CQ`/`CY`
/// for the end of the current period (`-CM` for its start), applied left to
/// right (`<CM+1D>` is the first of next month). Without `date`, today.
pub(super) fn builtin_calcdate(args: &[Value]) -> Eval {
    let (formula, date) = match args {
        [Value::Text(f) | Value::Code(f) | Value::DateFormula(f)] => (f.as_str(), clock_today()),
        [Value::Text(f) | Value::Code(f) | Value::DateFormula(f), Value::Date(d) | Value::ClosingDate(d)] => {
            (f.as_str(), *d)
        }
        _ => return eval_error("CalcDate expects (Text[, Date])"),
    };
    let shown = formula.trim().trim_start_matches('<').trim_end_matches('>');
    // Server rows calcdate.undefined and calcdate.empty (builtins_server.txt).
    if date == 0 {
        return crate::interpreter::coded_error(
            format!(
            "You cannot base a date calculation on an undefined date.\r\n\r\nDate: 0D\r\nFormula: \
             {shown}."
        ),
            "Argument",
        );
    }
    if formula.trim().is_empty() {
        return Eval::Normal(Value::Date(date));
    }
    match calc_date_terms(formula, Some(date)) {
        // Server row calcdate.pastmax: a result after 9999-12-31 is an error.
        Ok(result) if result > crate::interpreter::value::al_days_from_ymd(9999, 12, 31) => {
            crate::interpreter::coded_error("The date is not valid.", "DateInvalid")
        }
        Ok(result) => Eval::Normal(Value::Date(result)),
        Err(error) => formula_error(formula, error, false),
    }
}

/// Validate with the CalcDate parser without applying the terms to a date.
pub(super) fn evaluate_formula(text: &str) -> Result<Value, Eval> {
    let formula = text
        .strip_prefix('<')
        .and_then(|s| s.strip_suffix('>'))
        .unwrap_or(text)
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_uppercase();
    if !formula.is_empty() {
        calc_date_terms(&formula, None).map_err(|error| formula_error(&formula, error, true))?;
    }
    Ok(Value::DateFormula(formula))
}

/// Keep unverified terms (e.g. 1WD, CWD, D10 and W3) distinct from
/// catchable Business Central errors (checks-A5.md round 4, D8).
fn formula_error(formula: &str, error: DateFormulaError, evaluating: bool) -> Eval {
    let shown = formula.trim().trim_start_matches('<').trim_end_matches('>');
    // The CalcDate check D8-8 uses LF. Evaluate(DateFormula) captures
    // CRLF in evaluate.dateformula.bad and df.evaluate.bad.
    let newline = if evaluating { "\r\n" } else { "\n" };
    match error {
        DateFormulaError::Invalid(message) if evaluating => crate::interpreter::coded_error(message, "Evaluate"),
        DateFormulaError::Invalid(message) => eval_error(format!("CalcDate: {message}")),
        DateFormulaError::NoNumber => crate::interpreter::coded_error(
            format!("The date formula '{shown}' should include a number."),
            "Evaluate",
        ),
        DateFormulaError::TooLarge => crate::interpreter::coded_error(
            format!(
            "The date formula '{shown}' contains a number that is too large.\r\n\r\nThe number \
             must be in the range 0 - 9999."
        ),
            "Evaluate",
        ),
        DateFormulaError::NoUnit => crate::interpreter::coded_error(
            format!(
                "The date formula '{shown}' should include a time unit.{newline}{newline}Time units can be: \
             D,WD,W,M,Q, or Y.{newline}C, meaning current time unit based on date, can be specified \
             as a prefix to the time unit."
            ),
            "Evaluate",
        ),
        DateFormulaError::Unsupported(what) => {
            crate::interpreter::unsupported_error(format!("CalcDate with {what} in '{formula}'"))
        }
    }
}

enum DateFormulaError {
    Invalid(String),
    /// A `C` with a letter that is no unit (`CX`), or a unit with neither
    /// a number nor `C` (`D`, server row calcdate.d).
    NoNumber,
    /// A number above 9999 (server row calcdate.big).
    TooLarge,
    /// A number with a letter that is no unit (`1X`).
    NoUnit,
    Unsupported(&'static str),
}

fn calc_date_terms(formula: &str, base: Option<i64>) -> Result<i64, DateFormulaError> {
    let mut date = base.unwrap_or_default();
    use crate::interpreter::value::{al_days_from_ymd, ymd_from_al_days};
    let text: String = formula
        .trim()
        .trim_start_matches('<')
        .trim_end_matches('>')
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_uppercase();
    if text.is_empty() {
        return Err(DateFormulaError::Invalid(format!(
            "'{formula}' is not a date formula"
        )));
    }
    let days_in_month = |year: i64, month: i64| {
        let (next_year, next_month) = if month == 12 {
            (year + 1, 1)
        } else {
            (year, month + 1)
        };
        al_days_from_ymd(next_year, next_month, 1) - al_days_from_ymd(year, month, 1)
    };
    let add_months = |date: i64, months: i64| {
        let (year, month, day) = ymd_from_al_days(date);
        let index = year * 12 + (month - 1) + months;
        let (year, month) = (index.div_euclid(12), index.rem_euclid(12) + 1);
        al_days_from_ymd(year, month, day.min(days_in_month(year, month)))
    };
    let chars: Vec<char> = text.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        let mut sign = 1;
        if chars[index] == '+' || chars[index] == '-' {
            if chars[index] == '-' {
                sign = -1;
            }
            index += 1;
        }
        let current = chars.get(index) == Some(&'C');
        if current {
            index += 1;
        }
        let start = index;
        while index < chars.len() && chars[index].is_ascii_digit() {
            index += 1;
        }
        let missing_number = start == index && !current;
        let count: i64 = if start == index {
            1
        } else {
            match chars[start..index].iter().collect::<String>().parse() {
                Ok(count) if count <= 9999 => count,
                _ => return Err(DateFormulaError::TooLarge),
            }
        };
        let Some(&unit) = chars.get(index) else {
            return Err(DateFormulaError::Invalid(format!(
                "'{formula}' ends without a unit"
            )));
        };
        index += 1;
        if unit == 'W' && chars.get(index) == Some(&'D') {
            index += 1;
            // System.CalcDate example 2: -WD2 on Tuesday 1996-05-21
            // selects the previous Tuesday, never the reference day.
            let Some(weekday @ 1..=7) = chars.get(index).and_then(|c| c.to_digit(10)) else {
                return Err(DateFormulaError::Unsupported("the unit WD"));
            };
            index += 1;
            if !missing_number || !matches!(chars.get(index), None | Some('+' | '-')) {
                return Err(DateFormulaError::Unsupported("the unit WD"));
            }
            if base.is_some() {
                let distance = sign * (i64::from(weekday) - weekday_of(date));
                date += sign * (1 + (distance - 1).rem_euclid(7));
            }
            continue;
        }
        if chars.get(index).is_some_and(char::is_ascii_digit) {
            return Err(DateFormulaError::Unsupported("a number after the unit"));
        }
        if !matches!(unit, 'D' | 'W' | 'M' | 'Q' | 'Y') {
            return Err(if current {
                DateFormulaError::NoNumber
            } else {
                DateFormulaError::NoUnit
            });
        }
        if missing_number {
            return Err(DateFormulaError::NoNumber);
        }
        if base.is_none() {
            continue;
        }
        let (year, month, _) = ymd_from_al_days(date);
        date = if current {
            let forward = sign > 0;
            match unit {
                'D' => date,
                'W' => {
                    let weekday = weekday_of(date);
                    if forward {
                        date + (7 - weekday)
                    } else {
                        date - (weekday - 1)
                    }
                }
                'M' => {
                    if forward {
                        al_days_from_ymd(year, month, days_in_month(year, month))
                    } else {
                        al_days_from_ymd(year, month, 1)
                    }
                }
                'Q' => {
                    let first = (month - 1) / 3 * 3 + 1;
                    if forward {
                        let last = first + 2;
                        al_days_from_ymd(year, last, days_in_month(year, last))
                    } else {
                        al_days_from_ymd(year, first, 1)
                    }
                }
                'Y' => {
                    if forward {
                        al_days_from_ymd(year, 12, 31)
                    } else {
                        al_days_from_ymd(year, 1, 1)
                    }
                }
                _ => return Err(DateFormulaError::NoNumber),
            }
        } else {
            let count = sign * count;
            match unit {
                'D' => date + count,
                'W' => date + 7 * count,
                'M' => add_months(date, count),
                'Q' => add_months(date, 3 * count),
                'Y' => add_months(date, 12 * count),
                _ => return Err(DateFormulaError::NoUnit),
            }
        };
    }
    Ok(date)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::interpreter::dispatch::routing::dispatch_call;
    use crate::interpreter::dispatch::test_support::{ctx, ok};

    #[test]
    fn calcdate_selects_strictly_next_or_previous_weekday() {
        use crate::interpreter::value::al_days_from_ymd as date;
        let tuesday = date(1996, 5, 21);
        for (formula, base, expected) in [
            ("<-WD2>", tuesday, date(1996, 5, 14)),
            ("<WD2>", tuesday, date(1996, 5, 28)),
            ("<+WD7>", date(2026, 11, 25), date(2026, 11, 29)),
            ("<-WD6>", date(2026, 3, 1), date(2026, 2, 28)),
            ("WD1", date(2023, 12, 31), date(2024, 1, 1)),
            ("<-WD7>", date(2024, 1, 1), date(2023, 12, 31)),
            ("<CM+WD5-1D>", date(2024, 2, 1), date(2024, 2, 29)),
            ("<CW>", date(2026, 11, 25), date(2026, 11, 29)),
            ("<1M>", date(2026, 1, 31), date(2026, 2, 28)),
        ] {
            assert!(calc_date_terms(formula, None).is_ok(), "{formula}");
            assert_eq!(
                calc_date_terms(formula, Some(base)).ok(),
                Some(expected),
                "{formula}"
            );
        }
        for formula in ["1WD", "CWD", "WD0", "WD8", "WD12", "1WD2", "D10", "W3"] {
            for base in [None, Some(tuesday)] {
                assert!(
                    matches!(
                        calc_date_terms(formula, base),
                        Err(DateFormulaError::Unsupported(_))
                    ),
                    "{formula}"
                );
            }
        }
    }

    #[test]
    fn date_builtins_round_trip() {
        let mut ctx = ctx();
        let date = crate::interpreter::value::al_days_from_ymd(2024, 7, 31);
        assert_eq!(
            ok(dispatch_call(
                None,
                "Date2DMY",
                vec![Value::Date(date), Value::Integer(1)],
                &mut ctx
            )),
            Value::Integer(31)
        );
        assert_eq!(
            ok(dispatch_call(
                None,
                "Date2DMY",
                vec![Value::Date(date), Value::Integer(2)],
                &mut ctx
            )),
            Value::Integer(7)
        );
        assert_eq!(
            ok(dispatch_call(
                None,
                "Date2DMY",
                vec![Value::Date(date), Value::Integer(3)],
                &mut ctx
            )),
            Value::Integer(2024)
        );
        assert_eq!(
            ok(dispatch_call(
                None,
                "DMY2Date",
                vec![Value::Integer(31), Value::Integer(7), Value::Integer(2024)],
                &mut ctx
            )),
            Value::Date(date)
        );
        assert!(dispatch_call(
            None,
            "DMY2Date",
            vec![Value::Integer(31), Value::Integer(2), Value::Integer(2024)],
            &mut ctx
        )
        .is_error());

        let dt = date * crate::interpreter::value::MS_PER_DAY + 3_600_000;
        assert_eq!(
            ok(dispatch_call(
                None,
                "DT2Date",
                vec![Value::DateTime(dt)],
                &mut ctx
            )),
            Value::Date(date)
        );
        assert_eq!(
            ok(dispatch_call(
                None,
                "DT2Time",
                vec![Value::DateTime(dt)],
                &mut ctx
            )),
            Value::Time(3_600_000)
        );
        // 0DT has no time part, so DT2Time gives 0T rather than midnight.
        assert_eq!(
            ok(dispatch_call(
                None,
                "DT2Time",
                vec![Value::DateTime(0)],
                &mut ctx
            )),
            Value::UndefinedTime
        );
    }

    #[test]
    fn workdate_defaults_to_today_and_is_settable() {
        let mut ctx = ctx();
        assert_eq!(
            ok(dispatch_call(None, "WorkDate", vec![], &mut ctx)),
            Value::Date(clock_today()),
            "the session work date defaults to Today"
        );
        let date = crate::interpreter::value::al_days_from_ymd(2025, 1, 2);
        assert_eq!(
            ok(dispatch_call(
                None,
                "WorkDate",
                vec![Value::Date(date)],
                &mut ctx
            )),
            Value::Date(date)
        );
        assert_eq!(
            ok(dispatch_call(None, "WorkDate", vec![], &mut ctx)),
            Value::Date(date)
        );
    }
}
