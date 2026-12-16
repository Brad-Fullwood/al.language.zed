//! Numeric builtins: Abs, Round and Power.
//!
//! Round follows the BC rounding directions, which is why the precision and
//! direction arguments are read before any arithmetic happens.

use crate::interpreter::eval_error;
use crate::interpreter::scope::Eval;
use crate::interpreter::value::Value;

/// Numeric view of an argument for the math builtins.
fn arg_decimal(v: &Value) -> Option<crate::interpreter::value::Decimal> {
    v.as_decimal()
}

/// `Abs(n)` — absolute value, preserving the argument's numeric type and its
/// overflow trap (`Abs(-2147483648)` overflows Integer in BC).
pub(super) fn builtin_abs(args: &[Value]) -> Eval {
    match args {
        [Value::Integer(n)] => match n.checked_abs() {
            Some(a) if (i32::MIN as i64..=i32::MAX as i64).contains(&a) => {
                Eval::Normal(Value::Integer(a))
            }
            _ => eval_error("Abs: integer overflow"),
        },
        [Value::BigInteger(n)] => match n.checked_abs() {
            Some(a) => Eval::Normal(Value::BigInteger(a)),
            None => eval_error("Abs: integer overflow"),
        },
        [Value::Decimal(d)] => Eval::Normal(Value::Decimal(d.abs())),
        [v] => eval_error(format!(
            "Abs expects a numeric value, got {}",
            v.type_name()
        )),
        _ => eval_error("Abs expects exactly 1 argument"),
    }
}

/// `Round(Number [, Precision [, Direction]])`.
///
/// Defaults follow BC: precision `0.01`, direction `'='`, which rounds to the
/// nearest multiple and takes a midpoint away from zero. `'<'` rounds the
/// magnitude down and `'>'` rounds it up, so `Round(-1234.56789, 0.001, '<')`
/// is `-1234.567`. The three directions are the example table on the
/// System.Round reference page. Always returns a `Decimal`.
pub(super) fn builtin_round(args: &[Value]) -> Eval {
    use crate::interpreter::value::Decimal;
    if args.is_empty() || args.len() > 3 {
        return eval_error("Round expects 1 to 3 arguments");
    }
    let Some(number) = arg_decimal(&args[0]) else {
        return eval_error(format!(
            "Round expects a numeric value, got {}",
            args[0].type_name()
        ));
    };
    let precision = match args.get(1) {
        None => Decimal::new(1, 2), // 0.01, BC's default rounding precision
        Some(v) => match arg_decimal(v) {
            Some(p) if p > Decimal::ZERO => p,
            // Server row round.badprec (builtins_server.txt).
            Some(p) => return crate::interpreter::coded_error(format!(
                "The value of ROUND parameter 2 is outside of the permitted range. The current value is: {p}. The permitted range is: from 1 to 2,147,483,647."
            ), "OutsidePermittedRange"),
            None => {
                return eval_error(format!(
                    "Round: precision must be numeric, got {}",
                    v.type_name()
                ))
            }
        },
    };
    let direction = match args.get(2) {
        None => "=".to_string(),
        Some(Value::Text(s)) | Some(Value::Code(s)) => s.clone(),
        Some(v) => {
            return eval_error(format!(
                "Round: direction must be Text, got {}",
                v.type_name()
            ))
        }
    };
    let Some(quotient) = number.checked_div(precision) else {
        return eval_error("Round: arithmetic overflow");
    };
    // '<' and '>' move the magnitude, not the signed value: the System.Round
    // page rounds -1234.56789 to -1234.567 with '<' and to -1234.568 with '>'.
    let rounded = match direction.as_str() {
        "=" => {
            quotient.round_dp_with_strategy(0, rust_decimal::RoundingStrategy::MidpointAwayFromZero)
        }
        "<" => quotient.round_dp_with_strategy(0, rust_decimal::RoundingStrategy::ToZero),
        ">" => quotient.round_dp_with_strategy(0, rust_decimal::RoundingStrategy::AwayFromZero),
        // Server row round.baddir (builtins_server.txt).
        _ => {
            return crate::interpreter::coded_error(
                "The supplied value is not valid.",
                "InvalidValue",
            )
        }
    };
    match rounded.checked_mul(precision) {
        Some(result) => Eval::Normal(Value::Decimal(result.normalize())),
        None => eval_error("Round: arithmetic overflow"),
    }
}

/// `Power(base, exponent)` — returns `Decimal`, like BC's `Power`.
pub(super) fn builtin_power(args: &[Value]) -> Eval {
    use rust_decimal::prelude::ToPrimitive;
    let (base, exponent) = match args {
        [a, b] => match (arg_decimal(a), arg_decimal(b)) {
            (Some(base), Some(exponent)) => (base, exponent),
            _ => {
                return eval_error(format!(
                    "Power expects numeric arguments, got ({}, {})",
                    a.type_name(),
                    b.type_name()
                ))
            }
        },
        _ => return eval_error("Power expects exactly 2 arguments"),
    };
    // Server rows power.*: the server raises in double precision and keeps
    // 15 significant digits of the result, as a .NET conversion of a double
    // to a Decimal does (Power(2, 0.5) is 1.4142135623731).
    let result = match (base.to_f64(), exponent.to_f64()) {
        (Some(base), Some(exponent)) => base.powf(exponent),
        _ => f64::NAN,
    };
    let decimal = result
        .is_finite()
        .then(|| format!("{result:.14e}"))
        .and_then(|text| rust_decimal::Decimal::from_scientific(&text).ok());
    match decimal {
        Some(result) => Eval::Normal(Value::Decimal(result.normalize())),
        None => eval_error("Power: arithmetic overflow or undefined result"),
    }
}

/// `Maximum(a, b)` / `Minimum(a, b)` over Integer and Decimal values; a mix
/// compares and returns as Decimal.
pub(super) fn builtin_extreme(args: &[Value], maximum: bool) -> Eval {
    let name = if maximum { "Maximum" } else { "Minimum" };
    match args {
        [Value::Integer(a), Value::Integer(b)] => {
            Eval::Normal(Value::Integer(if (a >= b) == maximum { *a } else { *b }))
        }
        [a, b] => {
            let (Some(x), Some(y)) = (decimal_of(a), decimal_of(b)) else {
                return eval_error(format!("{name} expects two numbers"));
            };
            Eval::Normal(Value::Decimal(if (x >= y) == maximum { x } else { y }))
        }
        _ => eval_error(format!("{name} expects exactly 2 arguments")),
    }
}

fn decimal_of(value: &Value) -> Option<rust_decimal::Decimal> {
    match value {
        Value::Integer(n) | Value::BigInteger(n) => Some(rust_decimal::Decimal::from(*n)),
        Value::Decimal(d) => Some(*d),
        _ => None,
    }
}

/// `ArrayLen(a)` — the number of elements of a one-dimensional array.
pub(super) fn builtin_arraylen(args: &[Value]) -> Eval {
    match args {
        [Value::Array(items)] | [Value::Array(items), Value::Integer(1)] => {
            match i64::try_from(items.len()) {
                Ok(len) => Eval::Normal(Value::Integer(len)),
                Err(_) => eval_error("ArrayLen exceeds the supported Integer range"),
            }
        }
        [Value::Array(_), _] => {
            crate::interpreter::unsupported_error("ArrayLen of a dimension other than 1")
        }
        _ => eval_error("ArrayLen expects an array"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::interpreter::dispatch::routing::dispatch_call;
    use crate::interpreter::dispatch::test_support::{ctx, ok};
    use crate::interpreter::dispatch::DispatchCtx;

    #[test]
    fn abs_preserves_numeric_type_and_traps_overflow() {
        let mut ctx = ctx();
        assert_eq!(
            ok(dispatch_call(
                None,
                "Abs",
                vec![Value::Integer(-5)],
                &mut ctx
            )),
            Value::Integer(5)
        );
        assert_eq!(
            ok(dispatch_call(
                None,
                "Abs",
                vec![Value::Decimal(rust_decimal_macros::dec!(-1.25))],
                &mut ctx
            )),
            Value::Decimal(rust_decimal_macros::dec!(1.25))
        );
        assert!(
            dispatch_call(None, "Abs", vec![Value::Integer(i32::MIN as i64)], &mut ctx).is_error()
        );
    }

    #[test]
    fn round_matches_the_documented_bc_directions() {
        use rust_decimal_macros::dec;
        let mut ctx = ctx();
        let round =
            |ctx: &mut DispatchCtx, args: Vec<Value>| dispatch_call(None, "Round", args, ctx);

        // Default precision 0.01: 2.675 → 2.68.
        assert_eq!(
            ok(round(&mut ctx, vec![Value::Decimal(dec!(2.675))])),
            Value::Decimal(dec!(2.68))
        );
        // '=' takes midpoints away from zero: 2.5 → 3, 1.5 → 2, -2.5 → -3.
        assert_eq!(
            ok(round(
                &mut ctx,
                vec![Value::Decimal(dec!(2.5)), Value::Integer(1)]
            )),
            Value::Decimal(dec!(3))
        );
        assert_eq!(
            ok(round(
                &mut ctx,
                vec![Value::Decimal(dec!(1.5)), Value::Integer(1)]
            )),
            Value::Decimal(dec!(2))
        );
        assert_eq!(
            ok(round(
                &mut ctx,
                vec![Value::Decimal(dec!(-2.5)), Value::Integer(1)]
            )),
            Value::Decimal(dec!(-3))
        );
        assert_eq!(
            ok(round(
                &mut ctx,
                vec![Value::Decimal(dec!(0.125)), Value::Decimal(dec!(0.01))]
            )),
            Value::Decimal(dec!(0.13))
        );
        // Every row of the example table on the System.Round reference page,
        // except Round(-1234.56789, 1, '='), which the page prints as -1234
        // while every neighbouring row rounds the magnitude away from zero.
        for (number, precision, direction, expected) in [
            (dec!(1234.56789), dec!(100), "=", dec!(1200)),
            (dec!(1234.56789), dec!(10), "=", dec!(1230)),
            (dec!(1234.56789), dec!(1), "=", dec!(1235)),
            (dec!(1234.56789), dec!(0.1), "=", dec!(1234.6)),
            (dec!(1234.56789), dec!(0.001), "=", dec!(1234.568)),
            (dec!(1234.56789), dec!(0.001), "<", dec!(1234.567)),
            (dec!(1234.56789), dec!(0.001), ">", dec!(1234.568)),
            (dec!(-1234.56789), dec!(100), "=", dec!(-1200)),
            (dec!(-1234.56789), dec!(10), "=", dec!(-1230)),
            (dec!(-1234.56789), dec!(0.1), "=", dec!(-1234.6)),
            (dec!(-1234.56789), dec!(0.001), "=", dec!(-1234.568)),
            (dec!(-1234.56789), dec!(0.001), "<", dec!(-1234.567)),
            (dec!(-1234.56789), dec!(0.001), ">", dec!(-1234.568)),
        ] {
            assert_eq!(
                ok(round(
                    &mut ctx,
                    vec![
                        Value::Decimal(number),
                        Value::Decimal(precision),
                        Value::Text(direction.into())
                    ]
                )),
                Value::Decimal(expected),
                "Round({number}, {precision}, '{direction}')"
            );
        }
        // Explicit directions.
        assert_eq!(
            ok(round(
                &mut ctx,
                vec![
                    Value::Decimal(dec!(2.1)),
                    Value::Integer(1),
                    Value::Text("<".into())
                ]
            )),
            Value::Decimal(dec!(2))
        );
        assert_eq!(
            ok(round(
                &mut ctx,
                vec![
                    Value::Decimal(dec!(2.1)),
                    Value::Integer(1),
                    Value::Text(">".into())
                ]
            )),
            Value::Decimal(dec!(3))
        );
        assert!(round(
            &mut ctx,
            vec![
                Value::Decimal(dec!(1.0)),
                Value::Integer(1),
                Value::Text("?".into())
            ]
        )
        .is_error());
    }
}
