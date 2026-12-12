//! Bitwise operations on integers, as Calc's `calc-bin.el`: `and`, `or`,
//! `xor`, `diff`, `not`, `clip`, `lsh`, `rsh`, `ash`, `rash`, and `rot`.
//!
//! Every result is clipped to the word size `w` (`b w`). A positive `w`
//! keeps the low `w` bits, so the result lies in `[0, 2^w)`. A negative `w`
//! keeps `|w|` bits and reads them as two's complement, in
//! `[-2^(|w|-1), 2^(|w|-1))`. A word size of `0` does not clip.

use crate::error::CalcError;
use crate::value::{self, Rounding, Value};
use num_bigint::BigInt;
use num_integer::Integer;
use num_traits::{One, ToPrimitive, Zero};

const NEEDS_INTEGERS: CalcError = CalcError::Domain("bitwise operations need integers");

/// The most bits a left shift without a word size may make, as the largest
/// exact power (`MAX_POWER_BITS` in `value.rs`).
const MAX_BITS: u64 = 1 << 23;

fn pow2(n: i64) -> BigInt {
    BigInt::one() << n as usize
}

/// Calc's `clip`: the low bits of `a` for the word size `w`.
pub(crate) fn clip(a: &BigInt, w: i64) -> BigInt {
    if w < 0 {
        let low = clip(a, -w);
        if low < pow2(-w - 1) {
            low
        } else {
            low - pow2(-w)
        }
    } else if w == 0 {
        a.clone()
    } else {
        a & (pow2(w) - 1)
    }
}

/// The value as the bits of a word of `w`. Only the low `w` bits reach a
/// clipped result, so a huge value never builds a huge shift. Without a word
/// size (`w` of `0`) the value is used whole.
fn unsigned(a: &BigInt, w: i64) -> BigInt {
    if w == 0 { a.clone() } else { clip(a, w) }
}

/// Calc's `lsh`: a logical shift left by `n` (right for a negative `n`).
fn lsh(a: &BigInt, n: i64, w: i64) -> Result<BigInt, CalcError> {
    if w < 0 {
        return Ok(clip(&lsh(a, n, -w)?, w));
    }
    let a = unsigned(a, w);
    if w != 0 && (n < -w || n > w) {
        Ok(BigInt::zero())
    } else if n < 0 {
        Ok(clip(&a, w) >> (n.unsigned_abs() as usize))
    } else if a.bits() + n as u64 > MAX_BITS {
        Err(CalcError::Overflow)
    } else {
        Ok(clip(&(a << n as usize), w))
    }
}

/// Calc's `ash`: as `lsh`, but a right shift copies the top bit of the word.
fn ash(a: &BigInt, n: i64, w: i64) -> Result<BigInt, CalcError> {
    if n >= 0 {
        return lsh(a, n, w);
    }
    if w < 0 {
        return Ok(clip(&ash(a, n, -w)?, w));
    }
    let a = unsigned(a, w);
    let shifted = lsh(&a, n, w)?;
    if w == 0 || (&a & pow2(w - 1)).is_zero() {
        Ok(shifted)
    } else if n < 1 - w {
        Ok(pow2(w) - 1)
    } else {
        Ok(lsh(&(pow2(-n) - 1), w + n, w)? + shifted)
    }
}

/// Calc's `rot`: rotate left by `n` within the word (right for a negative `n`).
fn rot(a: &BigInt, n: &BigInt, w: i64) -> Result<BigInt, CalcError> {
    if w == 0 {
        return Err(CalcError::Domain("rotation needs a nonzero word size"));
    }
    if w < 0 {
        return Ok(clip(&rot(a, n, -w)?, w));
    }
    let a = unsigned(a, w);
    let n = n.mod_floor(&BigInt::from(w)).to_i64().unwrap_or(0);
    Ok(lsh(&a, n - w, w)? + lsh(&a, n, w)?)
}

/// An integer argument: an integer, or a float or fraction that is one.
fn integer(v: &Value) -> Result<BigInt, CalcError> {
    value::exact_int(v).ok_or(NEEDS_INTEGERS)
}

/// A shifted value or a count, truncated toward zero first, as Calc does.
fn truncated(v: &Value) -> Result<BigInt, CalcError> {
    match v {
        Value::Real(r) => value::round_real(r, Rounding::Trunc),
        _ => Err(NEEDS_INTEGERS),
    }
}

/// A shift count as an `i64`. A count past the word is the same as one
/// just past it, so a huge count is held at a bound that is still huge.
fn count(v: &Value) -> Result<i64, CalcError> {
    let n = truncated(v)?;
    let bound = BigInt::from(1i64 << 40);
    Ok(n.clamp(-bound.clone(), bound).to_i64().unwrap_or(0))
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Logic {
    And,
    Or,
    Xor,
    Diff,
}

/// `b a`, `b o`, `b x`, and `b d` (`a` and not `b`).
pub(crate) fn logic(op: Logic, a: &Value, b: &Value, w: i64) -> Result<Value, CalcError> {
    let (a, b) = (integer(a)?, integer(b)?);
    let r = match op {
        Logic::And => a & b,
        Logic::Or => a | b,
        Logic::Xor => a ^ b,
        Logic::Diff => a & !b,
    };
    Ok(Value::from_int(clip(&r, w)))
}

/// `b n`: every bit of the word flipped.
pub(crate) fn not(a: &Value, w: i64) -> Result<Value, CalcError> {
    Ok(Value::from_int(clip(&!integer(a)?, w)))
}

/// `b c`: the value clipped to the word size.
pub(crate) fn clip_value(a: &Value, w: i64) -> Result<Value, CalcError> {
    Ok(Value::from_int(clip(&integer(a)?, w)))
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Shift {
    /// `b l`, Calc's `lsh`.
    Left,
    /// `b r`, Calc's `rsh`.
    Right,
    /// `b L`, Calc's `ash`.
    ArithLeft,
    /// `b R`, Calc's `rash`.
    ArithRight,
    /// `b t`, Calc's `rot`.
    Rotate,
    /// `I b t`: `rot` the other way.
    RotateRight,
}

/// A shift or rotation of `a` by `n` places.
pub(crate) fn shift(op: Shift, a: &Value, n: &Value, w: i64) -> Result<Value, CalcError> {
    let a = truncated(a)?;
    let r = match op {
        Shift::Left => lsh(&a, count(n)?, w)?,
        Shift::Right => lsh(&a, -count(n)?, w)?,
        Shift::ArithLeft => ash(&a, count(n)?, w)?,
        Shift::ArithRight => ash(&a, -count(n)?, w)?,
        Shift::Rotate => rot(&a, &truncated(n)?, w)?,
        Shift::RotateRight => rot(&a, &-truncated(n)?, w)?,
    };
    Ok(Value::from_int(r))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(n: i64) -> BigInt {
        BigInt::from(n)
    }

    #[test]
    fn clip_follows_the_word_size() {
        assert_eq!(clip(&b(-1), 8), b(255));
        assert_eq!(clip(&b(300), 8), b(44));
        assert_eq!(clip(&b(255), -8), b(-1));
        assert_eq!(clip(&b(127), -8), b(127));
        assert_eq!(clip(&b(-5), 0), b(-5));
    }

    #[test]
    fn shifts_follow_calc() {
        assert_eq!(lsh(&b(0x81), 1, 8).unwrap(), b(2));
        assert_eq!(lsh(&b(0x81), -1, 8).unwrap(), b(0x40));
        assert_eq!(lsh(&b(1), 9, 8).unwrap(), b(0));
        assert_eq!(ash(&b(0x81), -1, 8).unwrap(), b(0xC0));
        assert_eq!(ash(&b(0x81), -20, 8).unwrap(), b(0xFF));
        assert_eq!(ash(&b(0x41), -1, 8).unwrap(), b(0x20));
        assert_eq!(rot(&b(0x81), &b(1), 8).unwrap(), b(3));
        assert_eq!(rot(&b(0x81), &b(-1), 8).unwrap(), b(0xC0));
        assert!(rot(&b(1), &b(1), 0).is_err());
        // A value past the shift limit still shifts within a word.
        let huge = BigInt::one() << MAX_BITS as usize;
        assert_eq!(lsh(&(&huge + 3), 1, 8).unwrap(), b(6));
        assert_eq!(rot(&(&huge + 0x81), &b(1), 8).unwrap(), b(3));
        assert!(lsh(&huge, 1, 0).is_err());
    }
}
