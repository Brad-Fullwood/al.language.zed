//! Turning values into the text AL shows, and filling `%1` placeholders.
//!
//! StrSubstNo and Format share the substitution pass, which reads each
//! placeholder from the format string once so a substituted value carrying a
//! `%` is not rescanned.

use crate::interpreter::eval_error;
use crate::interpreter::scope::Eval;
use crate::interpreter::value::{check_text_size, Value};

/// `StrSubstNo(fmt, arg1, …)` — substitute %1, %2, … in `fmt`.
pub(super) fn builtin_strsubstno(args: &[Value]) -> Eval {
    let fmt = match args.first() {
        Some(Value::Text(s)) | Some(Value::Code(s)) => s.clone(),
        Some(v) => render_value(v),
        None => return eval_error("StrSubstNo requires at least 1 argument"),
    };
    match substitute_placeholders(&fmt, &args[1..]) {
        Ok(result) => Eval::Normal(Value::Text(result)),
        Err(error) => eval_error(format!("StrSubstNo: {error}")),
    }
}

/// `Format(value[, length[, format]])` — convert a value to Text.
///
/// Format numbers 0, 1, 2 and 9 and picture strings are implemented. A
/// format the runtime does not know is an explicit error.
///
/// `length` follows the server rows of builtins_server.txt (format.len.*,
/// format.int.length, format.neglength): a positive length keeps the first
/// `length` characters and pads to `length`, on the left for a number, Date,
/// Time or DateTime and on the right for anything else. A negative length
/// keeps the first `abs(length)` characters and adds no padding. 0 leaves the
/// text as it is.
pub(super) fn builtin_format(args: &[Value]) -> Eval {
    let Some(value) = args.first() else {
        return eval_error("Format() requires at least 1 argument");
    };
    if args.len() > 3 {
        return eval_error("Format expects at most 3 arguments");
    }
    let rendered = match args.get(2) {
        None | Some(Value::Integer(0)) => render_value(value),
        Some(Value::Integer(9)) => render_value_xml(value),
        // Server rows format.int.3 and format.int.4.
        Some(Value::Integer(n @ (3 | 4))) if matches!(value, Value::Integer(_)) => {
            return crate::interpreter::coded_error(
                format!("Standard format number {n} does not exist for the type 'Integer'."),
                "InvalidStandardFormat",
            )
        }
        Some(Value::Integer(n)) => match render_standard_by_type(value, *n) {
            Some(text) => text,
            None => match super::picture::render_standard(value, *n) {
                Ok(text) => text,
                Err(error) => {
                    return crate::interpreter::unsupported_error(format!("Format: {error}"))
                }
            },
        },
        Some(Value::Text(s)) | Some(Value::Code(s)) if s.is_empty() => render_value(value),
        Some(Value::Text(s)) | Some(Value::Code(s)) => {
            match super::picture::render_picture(value, s) {
                Ok(text) => text,
                Err(error) => {
                    return crate::interpreter::unsupported_error(format!("Format: {error}"))
                }
            }
        }
        Some(other) => {
            return eval_error(format!(
                "Format: format argument must be an Integer or Text, got {}",
                other.type_name()
            ))
        }
    };
    let length = match args.get(1) {
        None => 0,
        Some(Value::Integer(n)) => *n,
        Some(other) => {
            return eval_error(format!(
                "Format: length must be an Integer, got {}",
                other.type_name()
            ))
        }
    };
    if length == 0 {
        return Eval::Normal(Value::Text(rendered));
    }
    let width = usize::try_from(length.unsigned_abs()).unwrap_or(usize::MAX);
    let missing = width.saturating_sub(rendered.chars().count());
    if let Err(message) = check_text_size("Format", rendered.len().saturating_add(missing)) {
        return eval_error(message);
    }
    let mut chars: Vec<char> = rendered.chars().collect();
    if chars.len() >= width || length < 0 {
        chars.truncate(width);
        return Eval::Normal(Value::Text(chars.into_iter().collect()));
    }
    let padding = std::iter::repeat_n(' ', width - chars.len());
    let right_aligned = matches!(
        value,
        Value::Integer(_)
            | Value::BigInteger(_)
            | Value::Decimal(_)
            | Value::Date(_)
            | Value::Time(_)
            | Value::UndefinedTime
            | Value::DateTime(_)
    );
    let text: String = if right_aligned {
        padding.chain(chars).collect()
    } else {
        chars.into_iter().chain(padding).collect()
    };
    Eval::Normal(Value::Text(text))
}

/// Format numbers 1 and 2 of the types whose text is not built from a number
/// picture, from the server rows format.bool.*, format.date.*, format.time.*,
/// format.datetime.* and format.dur.* (builtins_server.txt, language 1033).
/// `None` hands the value to the number pictures.
pub(super) fn render_standard_by_type(value: &Value, number: i64) -> Option<String> {
    use crate::interpreter::value::{ymd_from_al_days, MS_PER_DAY};
    let text = match (value, number) {
        (Value::Boolean(_) | Value::Duration(_), 1) => render_value(value),
        (Value::Duration(ms), 2) => return render_duration_codes(*ms),
        // Server row tb.appendline: formats 1 and 2 of a Char are the character.
        (Value::Char(_), 1 | 2) => render_value(value),
        (Value::Boolean(b), 2) => if *b { "1" } else { "0" }.to_string(),
        // Server rows format.opt.2, enum.nocap.2: the ordinal.
        (Value::Option { ordinal, .. }, 2) => ordinal.to_string(),
        (Value::Date(0) | Value::UndefinedTime | Value::DateTime(0), 1 | 2) => String::new(),
        (Value::Date(_), 1) => render_value(value),
        (Value::Time(t), 1) => render_clock(*t, true, true, false),
        (Value::Date(d), 2) => {
            let (y, m, day) = ymd_from_al_days(*d);
            format!("{m:02}{day:02}{:02}D", y.rem_euclid(100))
        }
        (Value::Time(t), 2) => {
            let seconds = t.div_euclid(1000);
            let (h, m, s) = (seconds / 3600, (seconds / 60) % 60, seconds % 60);
            format!("{h:02}{m:02}{s:02}T")
        }
        (Value::DateTime(dt), 1) => {
            let date = render_date_short(dt.div_euclid(MS_PER_DAY));
            format!(
                "{date} {}",
                render_clock(dt.rem_euclid(MS_PER_DAY), true, true, true)
            )
        }
        (Value::DateTime(_), 2) => render_value(value),
        _ => return None,
    };
    Some(text)
}

/// A date as `MM/DD/YY` (server rows format.date.default, strsubstno.date).
fn render_date_short(days: i64) -> String {
    let (y, m, day) = crate::interpreter::value::ymd_from_al_days(days);
    format!("{m:02}/{day:02}/{:02}", y.rem_euclid(100))
}

/// A milliseconds carrier as a 12 hour clock with AM or PM. `zero_pad_hour`
/// gives `01:30` (DateTime rows) where a Time shows ` 1:30` (row
/// format.time.default). `with_millis` adds `.fff` after the seconds when the
/// value has milliseconds: format 1 keeps them (rows time.ms.1,
/// datetime.ms.1), the default format and `StrSubstNo` drop them (rows
/// time.ms.default, time.ms.strsubstno, S3-5).
fn render_clock(ms: i64, with_seconds: bool, with_millis: bool, zero_pad_hour: bool) -> String {
    let seconds = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let (h, m, s) = (seconds / 3600, (seconds / 60) % 60, seconds % 60);
    let (hour, suffix) = match h {
        0 => (12, "AM"),
        1..=11 => (h, "AM"),
        12 => (12, "PM"),
        _ => (h - 12, "PM"),
    };
    let mut text = if zero_pad_hour {
        format!("{hour:02}:{m:02}")
    } else {
        format!("{hour:>2}:{m:02}")
    };
    if with_seconds {
        text.push_str(&format!(":{s:02}"));
        if with_millis && millis != 0 {
            text.push_str(&format!(".{millis:03}"));
        }
    }
    format!("{text} {suffix}")
}

/// Render a value with Format's XML format (format number 9).
pub(crate) fn render_value_xml(v: &Value) -> String {
    match v {
        // XML format is culture-invariant: no thousands separators.
        Value::Integer(n) | Value::BigInteger(n) => n.to_string(),
        Value::Decimal(n) => n.normalize().to_string(),
        Value::Boolean(b) => b.to_string(),
        Value::Date(0) | Value::UndefinedTime | Value::DateTime(0) => String::new(),
        Value::Date(d) | Value::ClosingDate(d) => {
            let (y, m, day) = crate::interpreter::value::ymd_from_al_days(*d);
            format!("{y:04}-{m:02}-{day:02}")
        }
        Value::Time(t) => render_time_ms(*t),
        Value::DateTime(dt) => {
            let (y, m, day) = crate::interpreter::value::ymd_from_al_days(
                dt.div_euclid(crate::interpreter::value::MS_PER_DAY),
            );
            let time = render_time_ms(dt.rem_euclid(crate::interpreter::value::MS_PER_DAY));
            format!("{y:04}-{m:02}-{day:02}T{time}Z")
        }
        Value::Duration(d) => render_duration_xml(*d),
        // Server rows format.opt.9, enum.cap.9: the ordinal.
        Value::Option { ordinal, .. } => ordinal.to_string(),
        other => render_value(other),
    }
}

/// Render a milliseconds-since-midnight carrier as the XML `HH:MM:SS[.f]`,
/// the fraction without trailing zeros (server row evaluate.time.xml gives
/// `13:30:01.5`).
fn render_time_ms(ms: i64) -> String {
    let seconds = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let (h, m, s) = (seconds / 3600, (seconds / 60) % 60, seconds % 60);
    if millis == 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        let fraction = format!("{millis:03}");
        format!("{h:02}:{m:02}:{s:02}.{}", fraction.trim_end_matches('0'))
    }
}

/// Render a `Value` as AL would show it in StrSubstNo / Format.
///
/// Date/Time/DateTime render as invariant-culture date strings
/// (`MM/DD/YYYY`, `HH:MM:SS`), not their raw integer carriers; the undefined
/// values (0D/0T and the zero DateTime) render as the empty string, matching
/// BC.
pub(crate) fn render_value(v: &Value) -> String {
    match v {
        // Server rows format.int.default, format.bigint.default and
        // strsubstno.int: an Integer or BigInteger shows no thousands
        // separator. A Decimal does (row strsubstno.decimal.million).
        Value::Integer(n) | Value::BigInteger(n) => n.to_string(),
        Value::Decimal(n) => {
            let text = n.normalize().to_string();
            let (sign, digits) = match text.strip_prefix('-') {
                Some(digits) => ("-", digits),
                None => ("", text.as_str()),
            };
            match digits.split_once('.') {
                Some((integer, fraction)) => format!(
                    "{sign}{}.{fraction}",
                    super::picture::group_thousands(integer)
                ),
                None => format!("{sign}{}", super::picture::group_thousands(digits)),
            }
        }
        Value::Boolean(true) => "Yes".to_string(),
        Value::Boolean(false) => "No".to_string(),
        Value::Text(s) | Value::Code(s) => s.clone(),
        Value::TextBuilder(s) => s.snapshot(),
        Value::Date(0) | Value::UndefinedTime | Value::DateTime(0) => String::new(),
        Value::Date(d) => render_date_short(*d),
        Value::ClosingDate(d) => format!("C{}", render_date_short(*d)),
        Value::DateFormula(text) => text.clone(),
        // Server row format.time.default: ` 1:30:01 PM`.
        Value::Time(t) => render_clock(*t, true, false, false),
        // Server row format.datetime.default: `01/05/26 01:30 PM`.
        Value::DateTime(dt) => {
            let day = dt.div_euclid(crate::interpreter::value::MS_PER_DAY);
            let ms = dt.rem_euclid(crate::interpreter::value::MS_PER_DAY);
            format!(
                "{} {}",
                render_date_short(day),
                render_clock(ms, false, false, true)
            )
        }
        Value::Duration(d) => render_duration(*d),
        Value::Guid(g) => g.clone(),
        Value::Char(c) => c.to_string(),
        Value::Null => String::new(),
        Value::Empty => String::new(),
        Value::Option { member, .. } => member.clone(),
        other => format!("<{}>", other.type_name()),
    }
}

/// Render a Duration as BC's `Format` does: the non-zero components from days
/// down, each singular or plural.
///
/// `CreateDateTime(20090505D, 133001T) - CreateDateTime(20090101D, 080000T)`
/// formats as `124 days 4 hours 30 minutes 1 second` (Microsoft Learn,
/// Duration data type, Example 1). A Duration carries milliseconds, so a
/// sub-second remainder shows as its own component.
pub(crate) fn render_duration(milliseconds: i64) -> String {
    let parts: Vec<_> = duration_parts(milliseconds)
        .map(|(count, name)| {
            let plural = if count == 1 { "" } else { "s" };
            format!("{count} {name}{plural}")
        })
        .collect();
    // Server row format.dur.zero: a zero Duration formats as an empty text.
    if parts.is_empty() {
        return String::new();
    }
    let rendered = parts.join(" ");
    if milliseconds < 0 {
        format!("-{rendered}")
    } else {
        rendered
    }
}

/// Non-zero components of the magnitude, in BC display order.
fn duration_parts(milliseconds: i64) -> impl Iterator<Item = (u64, &'static str)> {
    const MS_PER_SECOND: u64 = 1_000;
    const MS_PER_MINUTE: u64 = 60 * MS_PER_SECOND;
    const MS_PER_HOUR: u64 = 60 * MS_PER_MINUTE;
    const MS_PER_DAY: u64 = 24 * MS_PER_HOUR;

    let mut rest = milliseconds.unsigned_abs();
    [
        (MS_PER_DAY, "day"),
        (MS_PER_HOUR, "hour"),
        (MS_PER_MINUTE, "minute"),
        (MS_PER_SECOND, "second"),
        (1, "millisecond"),
    ]
    .into_iter()
    .filter_map(move |(unit, name)| {
        let count = rest / unit;
        rest %= unit;
        (count != 0).then_some((count, name))
    })
}

/// BC format.dur.2 pairs each count with a numeric unit label. The capture
/// establishes only singular hours and plural minutes. Keep other labels,
/// zero and the negative sign convention unsupported until measured.
fn render_duration_codes(milliseconds: i64) -> Option<String> {
    if milliseconds <= 0 {
        return None;
    }
    let mut parts = Vec::new();
    for (count, name) in duration_parts(milliseconds) {
        let code = match (count, name) {
            (1, "hour") => 2,
            (2.., "minute") => 5,
            _ => return None,
        };
        parts.push(format!("{count} {code}"));
    }
    Some(parts.join(" "))
}

/// Render a Duration with Format's XML format (format number 9), as
/// `P{days}DT{hours}H{minutes}M{seconds}.{fraction}S`.
///
/// Server row format.dur.9: 5400000 ms formats as `P0DT1H30M0.0S`.
fn render_duration_xml(milliseconds: i64) -> String {
    let rest = milliseconds.unsigned_abs();
    let (days, rest) = (rest / 86_400_000, rest % 86_400_000);
    let (hours, rest) = (rest / 3_600_000, rest % 3_600_000);
    let (minutes, rest) = (rest / 60_000, rest % 60_000);
    let (seconds, millis) = (rest / 1_000, rest % 1_000);
    let fraction = format!("{millis:03}");
    let fraction = match fraction.trim_end_matches('0') {
        "" => "0",
        trimmed => trimmed,
    };
    let sign = if milliseconds < 0 { "-" } else { "" };
    format!("{sign}P{days}DT{hours}H{minutes}M{seconds}.{fraction}S")
}

/// Substitute `%1`, `%2`, … placeholders in `fmt`, rendering the 1-based
/// argument `n` (for `n` in `1..=arg_count`) through `render`.
///
/// Single left-to-right pass over `fmt`: inserted argument text is never
/// re-scanned, so an argument whose value contains `%1` stays literal (BC
/// behaviour). Digit runs are read maximally (`%10` targets the 10th
/// argument); a placeholder with no matching argument is left verbatim. A
/// `render` error aborts the substitution, as does a result that grows past
/// [`crate::interpreter::value::MAX_TEXT_BYTES`]: `%1%1` doubles a text.
pub(crate) fn substitute_placeholders_with(
    fmt: &str,
    arg_count: usize,
    mut render: impl FnMut(usize) -> Result<String, String>,
) -> Result<String, String> {
    let mut result = String::with_capacity(fmt.len());
    let mut chars = fmt.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '%' {
            result.push(c);
            continue;
        }
        let mut digits = String::new();
        while let Some(d) = chars.peek().filter(|d| d.is_ascii_digit()) {
            digits.push(*d);
            chars.next();
        }
        match digits.parse::<usize>() {
            Ok(n) if n >= 1 && n <= arg_count => {
                let value = render(n)?;
                check_text_size("Substituting placeholders", result.len() + value.len())?;
                result.push_str(&value);
            }
            _ => {
                result.push('%');
                result.push_str(&digits);
            }
        }
    }
    check_text_size("Substituting placeholders", result.len())?;
    Ok(result)
}

/// Substitute %1, %2, … placeholders in `fmt` with rendered arg values
/// (see [`substitute_placeholders_with`] for the scanning rules).
pub(super) fn substitute_placeholders(fmt: &str, args: &[Value]) -> Result<String, String> {
    substitute_placeholders_with(fmt, args.len(), |n| Ok(render_value(&args[n - 1])))
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::interpreter::dispatch::routing::dispatch_call;
    use crate::interpreter::dispatch::test_support::{ctx, ok};

    #[test]
    fn strsubstno_formats_correctly() {
        let mut ctx = ctx();
        let result = dispatch_call(
            None,
            "StrSubstNo",
            vec![
                Value::Text("Hello %1, you are %2 years old".into()),
                Value::Text("Alice".into()),
                Value::Integer(30),
            ],
            &mut ctx,
        );
        match ok(result) {
            Value::Text(s) => assert_eq!(s, "Hello Alice, you are 30 years old"),
            other => panic!("expected Text, got {:?}", other),
        }
    }

    #[test]
    fn strsubstno_no_args_is_error() {
        let mut ctx = ctx();
        let result = dispatch_call(None, "StrSubstNo", vec![], &mut ctx);
        assert!(result.is_error());
    }

    #[test]
    fn format_integer_to_text() {
        let mut ctx = ctx();
        let result = dispatch_call(None, "Format", vec![Value::Integer(42)], &mut ctx);
        match ok(result) {
            Value::Text(s) => assert_eq!(s, "42"),
            other => panic!("expected Text, got {:?}", other),
        }
    }

    #[test]
    fn strsubstno_handles_percent10_without_corrupting_percent1() {
        let mut ctx = ctx();
        let result = dispatch_call(
            None,
            "StrSubstNo",
            vec![
                Value::Text("%1 and %10".into()),
                Value::Text("FIRST".into()),
                Value::Text("TWO".into()),
                Value::Text("THREE".into()),
                Value::Text("FOUR".into()),
                Value::Text("FIVE".into()),
                Value::Text("SIX".into()),
                Value::Text("SEVEN".into()),
                Value::Text("EIGHT".into()),
                Value::Text("NINE".into()),
                Value::Text("TENTH".into()),
            ],
            &mut ctx,
        );
        match ok(result) {
            Value::Text(s) => assert_eq!(
                s, "FIRST and TENTH",
                "%%10 must map to 10th arg; got: {s:?}"
            ),
            other => panic!("expected Text, got {other:?}"),
        }
    }

    #[test]
    fn format_renders_dates_not_raw_carriers() {
        let mut ctx = ctx();
        let date = crate::interpreter::value::al_days_from_ymd(2024, 1, 31);
        assert_eq!(
            ok(dispatch_call(
                None,
                "Format",
                vec![Value::Date(date)],
                &mut ctx
            )),
            Value::Text("01/31/24".into())
        );
        assert_eq!(
            ok(dispatch_call(
                None,
                "Format",
                vec![Value::Date(0)],
                &mut ctx
            )),
            Value::Text(String::new()),
            "the undefined date renders as ''"
        );
        assert_eq!(
            ok(dispatch_call(
                None,
                "Format",
                vec![Value::Time(6 * 3_600_000 + 30 * 60_000)],
                &mut ctx
            )),
            Value::Text(" 6:30:00 AM".into())
        );
        // StrSubstNo renders through the same path.
        assert_eq!(
            ok(dispatch_call(
                None,
                "StrSubstNo",
                vec![Value::Text("on %1".into()), Value::Date(date)],
                &mut ctx
            )),
            Value::Text("on 01/31/24".into())
        );
    }

    #[test]
    fn duration_format_two_uses_numeric_units_and_respects_length() {
        let format = |ms, length, number| {
            ok(builtin_format(&[
                Value::Duration(ms),
                Value::Integer(length),
                Value::Integer(number),
            ]))
        };
        // Same input as the four adjacent format.dur captures.
        for (number, expected) in [
            (0, "1 hour 30 minutes"),
            (1, "1 hour 30 minutes"),
            (2, "1 2 30 5"),
            (9, "P0DT1H30M0.0S"),
        ] {
            assert_eq!(format(5_400_000, 0, number), Value::Text(expected.into()));
        }
        // Derived component boundaries, independent of the captured count.
        for (minutes, expected) in [(2, "2 5"), (59, "59 5"), (60, "1 2"), (119, "1 2 59 5")] {
            assert_eq!(format(minutes * 60_000, 0, 2), Value::Text(expected.into()));
        }
        assert_eq!(format(5_400_000, -3, 2), Value::Text("1 2".into()));
    }

    #[test]
    fn duration_standard_pictures_match_numbered_server_results() {
        // The server captured numbered formats, not the picture spelling.
        for (ms, number, expected) in [
            (5_400_000, 1, "1 hour 30 minutes"),
            (5_400_000, 2, "1 2 30 5"),
            (5_400_000, 9, "P0DT1H30M0.0S"),
            (0, 0, ""),
            (-5_400_000, 0, "-1 hour 30 minutes"),
            (1_500, 0, "1 second 500 milliseconds"),
        ] {
            let picture = format!("[<Standard Format,{number}>]");
            assert_eq!(
                ok(builtin_format(&[
                    Value::Duration(ms),
                    Value::Integer(0),
                    Value::Text(picture),
                ])),
                Value::Text(format!("[{expected}]"))
            );
        }
    }

    #[test]
    fn duration_format_two_never_drops_an_unknown_component() {
        use crate::interpreter::dispatch::test_support::error_of;
        use crate::interpreter::value::ERROR_TYPE_UNSUPPORTED;

        for ms in [
            i64::MIN,
            -5_400_000,
            0,
            500,
            60_000,
            3_660_000,
            5_400_001,
            5_401_000,
            7_200_000,
            86_400_000,
            178_200_000,
            i64::MAX,
        ] {
            for spec in [Value::Integer(2), Value::Text("<Standard Format,2>".into())] {
                let error = error_of(builtin_format(&[
                    Value::Duration(ms),
                    Value::Integer(0),
                    spec,
                ]));
                assert_eq!(
                    error.error_type.as_deref(),
                    Some(ERROR_TYPE_UNSUPPORTED),
                    "{ms}"
                );
            }
        }
        let error = error_of(builtin_format(&[
            Value::Duration(5_400_000),
            Value::Integer(0),
            Value::Text("<Precision,2:2><Standard Format,2>".into()),
        ]));
        assert_eq!(error.error_type.as_deref(), Some(ERROR_TYPE_UNSUPPORTED));
        assert!(builtin_format(&[
            Value::Duration(5_400_000),
            Value::Boolean(true),
            Value::Integer(2)
        ])
        .is_error());
    }

    #[test]
    fn format_supports_length_standard_formats_and_pictures() {
        let mut ctx = ctx();
        assert_eq!(
            ok(dispatch_call(
                None,
                "Format",
                vec![Value::Integer(42), Value::Integer(5)],
                &mut ctx
            )),
            Value::Text("   42".into()),
            "server row format.int.length: a positive length right-aligns a number"
        );
        assert_eq!(
            ok(dispatch_call(
                None,
                "Format",
                vec![Value::Integer(42), Value::Integer(-5)],
                &mut ctx
            )),
            Value::Text("42".into()),
            "server row format.neglength: a negative length adds no padding"
        );
        let date = crate::interpreter::value::al_days_from_ymd(2024, 1, 31);
        assert_eq!(
            ok(dispatch_call(
                None,
                "Format",
                vec![Value::Date(date), Value::Integer(0), Value::Integer(9)],
                &mut ctx
            )),
            Value::Text("2024-01-31".into()),
            "format 9 is the XML rendering"
        );
        assert_eq!(
            ok(dispatch_call(
                None,
                "Format",
                vec![
                    Value::Decimal(rust_decimal_macros::dec!(1234.5)),
                    Value::Integer(0),
                    Value::Text("<Precision,2:2><Standard Format,0>".into())
                ],
                &mut ctx
            )),
            Value::Text("1,234.50".into()),
            "a picture string renders its components"
        );
        assert_eq!(
            ok(dispatch_call(
                None,
                "Format",
                vec![Value::Integer(-1234567)],
                &mut ctx
            )),
            Value::Text("-1234567".into()),
            "server row format.int.default: an Integer shows no thousands separator"
        );
        assert_eq!(
            ok(dispatch_call(
                None,
                "Format",
                vec![
                    Value::Decimal(rust_decimal_macros::dec!(1234567.5)),
                    Value::Integer(0),
                    Value::Integer(9)
                ],
                &mut ctx
            )),
            Value::Text("1234567.5".into()),
            "XML format is invariant: no grouping"
        );
        // A format the runtime cannot render must error, not be ignored.
        assert!(dispatch_call(
            None,
            "Format",
            vec![Value::Integer(1), Value::Integer(0), Value::Integer(7)],
            &mut ctx
        )
        .is_error());
        assert!(dispatch_call(
            None,
            "Format",
            vec![
                Value::Integer(1),
                Value::Integer(0),
                Value::Text("<Galaxy>".into())
            ],
            &mut ctx
        )
        .is_error());
    }

    #[test]
    fn strsubstno_does_not_rescan_substituted_values() {
        let mut ctx = ctx();
        let result = dispatch_call(
            None,
            "StrSubstNo",
            vec![
                Value::Text("%2 %1".into()),
                Value::Text("A".into()),
                Value::Text("x%1y".into()),
            ],
            &mut ctx,
        );
        assert_eq!(
            ok(result),
            Value::Text("x%1y A".into()),
            "a %1 inside a substituted value must stay literal"
        );
    }
}
