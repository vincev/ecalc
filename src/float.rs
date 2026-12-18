//! Decimal floating-point numbers.
//!
//! A value is `mantissa * 10^exponent`. `prec` is the number of significant
//! digits the value was rounded to. Arithmetic rounds to the precision the
//! caller asks for, with a few extra guard digits inside transcendentals.

use crate::error::CalcError;
use num_bigint::BigInt;
use num_integer::Integer;
use num_traits::{One, Signed, ToPrimitive, Zero};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt;
use std::sync::{LazyLock, Mutex};

pub const MIN_PRECISION: u32 = 3;
pub const MAX_PRECISION: u32 = 1000;
pub const DEFAULT_PRECISION: u32 = 12;
/// Largest power of ten materialized as an integer.
pub(crate) const MAX_INTEGER_EXPONENT: u32 = 100_000;
/// Largest `|order|` a result may have. Exponent arithmetic saturates, so a
/// runaway power lands past this bound and the caller reports overflow
/// instead of showing a saturated or wrapped exponent.
const MAX_ORDER: u64 = 1_000_000_000_000_000_000;

#[derive(Clone)]
pub struct DecFloat {
    mantissa: BigInt,
    exponent: i64,
    prec: u32,
}

impl DecFloat {
    /// Bytes held by the mantissa, roughly. The trail budgets by it.
    pub(crate) fn mantissa_bytes(&self) -> usize {
        usize::try_from(self.mantissa.bits().div_ceil(8)).unwrap_or(usize::MAX)
    }

    pub fn zero(prec: u32) -> Self {
        Self {
            mantissa: BigInt::zero(),
            exponent: 0,
            prec: prec.max(1),
        }
    }

    pub fn one(prec: u32) -> Self {
        Self::from_i64(1, prec)
    }

    pub fn from_i64(n: i64, prec: u32) -> Self {
        Self::from_bigint(&BigInt::from(n), prec)
    }

    /// Exact when `n` has at most `prec` digits. Otherwise rounded.
    pub fn from_bigint(n: &BigInt, prec: u32) -> Self {
        if n.is_zero() {
            return Self::zero(prec);
        }
        Self::from_unnormalized(n.clone(), 0, prec)
    }

    /// Build a float from an exact decimal `mantissa * 10^exponent`.
    /// `prec` is the number of significant digits the user typed or the
    /// operation asked to keep.
    pub fn from_decimal(mantissa: BigInt, exponent: i64, prec: u32) -> Self {
        Self::from_unnormalized(mantissa, exponent, prec)
    }

    pub fn is_zero(&self) -> bool {
        self.mantissa.is_zero()
    }

    pub fn is_negative(&self) -> bool {
        self.mantissa.is_negative()
    }

    pub fn is_positive(&self) -> bool {
        self.mantissa.is_positive()
    }

    pub fn prec(&self) -> u32 {
        self.prec
    }

    /// `(mantissa, exponent)` with the sign still on the mantissa.
    pub(crate) fn signed_decimal(&self) -> (BigInt, i64) {
        (self.mantissa.clone(), self.exponent)
    }

    /// Floor of log10(|x|). Zero maps to 0.
    pub fn order(&self) -> i64 {
        if self.mantissa.is_zero() {
            0
        } else {
            self.exponent
                .saturating_add(digit_count(&self.mantissa) as i64 - 1)
        }
    }

    /// False when the exponent ran past [`MAX_ORDER`] in either direction.
    pub(crate) fn in_range(&self) -> bool {
        self.is_zero() || self.order().unsigned_abs() <= MAX_ORDER
    }

    pub fn neg(&self) -> Self {
        Self {
            mantissa: -&self.mantissa,
            exponent: self.exponent,
            prec: self.prec,
        }
    }

    pub fn abs(&self) -> Self {
        if self.is_negative() {
            self.neg()
        } else {
            self.clone()
        }
    }

    pub fn round_to(&self, prec: u32) -> Self {
        let prec = prec.max(1);
        if self.mantissa.is_zero() {
            return Self::zero(prec);
        }
        Self::from_unnormalized(self.mantissa.clone(), self.exponent, prec)
    }

    pub fn add(&self, rhs: &Self, prec: u32) -> Self {
        let work = work_prec(prec) + 2;
        let a = self.round_to(work);
        let b = rhs.round_to(work);
        if a.is_zero() {
            return b.round_to(prec);
        }
        if b.is_zero() {
            return a.round_to(prec);
        }
        let exp_diff = a.exponent.saturating_sub(b.exponent);
        if exp_diff > digit_count(&b.mantissa) as i64 + work as i64 + 2 {
            return a.round_to(prec);
        }
        if exp_diff.saturating_neg() > digit_count(&a.mantissa) as i64 + work as i64 + 2 {
            return b.round_to(prec);
        }
        let (am, bm, exp) = if a.exponent <= b.exponent {
            let shift = (b.exponent - a.exponent) as u32;
            (a.mantissa, &b.mantissa * pow10(shift), a.exponent)
        } else {
            let shift = (a.exponent - b.exponent) as u32;
            (&a.mantissa * pow10(shift), b.mantissa, b.exponent)
        };
        Self::from_unnormalized(&am + bm, exp, prec)
    }

    pub fn sub(&self, rhs: &Self, prec: u32) -> Self {
        self.add(&rhs.neg(), prec)
    }

    pub fn mul(&self, rhs: &Self, prec: u32) -> Self {
        if self.is_zero() || rhs.is_zero() {
            return Self::zero(prec);
        }
        let work = work_prec(prec) + 2;
        let a = self.round_to(work);
        let b = rhs.round_to(work);
        let exp = a.exponent.saturating_add(b.exponent);
        Self::from_unnormalized(&a.mantissa * &b.mantissa, exp, prec)
    }

    pub fn div(&self, rhs: &Self, prec: u32) -> Result<Self, CalcError> {
        if rhs.is_zero() {
            return Err(CalcError::DivideByZero);
        }
        if self.is_zero() {
            return Ok(Self::zero(prec));
        }
        let work = work_prec(prec);
        // The quotient has to keep `guard` digits when the dividend's
        // mantissa is shorter than the divisor's. `1e100 / (pi/2)` is
        // the case argument reduction rounds to an integer.
        let guard = work.saturating_add(2);
        let a = self.round_to(guard);
        let b = rhs.round_to(guard);
        let scale = guard
            .saturating_add(digit_count(&b.mantissa))
            .saturating_sub(digit_count(&a.mantissa));
        let num = &a.mantissa * pow10(scale);
        let q = div_round(&num, &b.mantissa);
        let exp = a
            .exponent
            .checked_sub(b.exponent)
            .and_then(|e| e.checked_sub(i64::from(scale)))
            .ok_or(CalcError::Overflow)?;
        Ok(Self::from_unnormalized(q, exp, prec))
    }

    pub fn cmp_val(&self, rhs: &Self) -> Ordering {
        match (self.is_zero(), rhs.is_zero()) {
            (true, true) => return Ordering::Equal,
            (true, false) => {
                return if rhs.is_negative() {
                    Ordering::Greater
                } else {
                    Ordering::Less
                };
            }
            (false, true) => {
                return if self.is_negative() {
                    Ordering::Less
                } else {
                    Ordering::Greater
                };
            }
            _ => {}
        }
        match (self.is_negative(), rhs.is_negative()) {
            (true, false) => return Ordering::Less,
            (false, true) => return Ordering::Greater,
            _ => {}
        }
        if self.order().saturating_sub(rhs.order()).unsigned_abs() > 1 {
            let ord = self.order().cmp(&rhs.order());
            return if self.is_negative() {
                ord.reverse()
            } else {
                ord
            };
        }
        let exp_diff = self.exponent.saturating_sub(rhs.exponent);
        let (left, right) = if exp_diff >= 0 {
            (
                &self.mantissa * pow10(exp_diff as u32),
                rhs.mantissa.clone(),
            )
        } else {
            (
                self.mantissa.clone(),
                &rhs.mantissa * pow10((-exp_diff) as u32),
            )
        };
        left.cmp(&right)
    }

    /// Integer toward -infinity.
    pub fn floor_to_bigint(&self) -> Result<BigInt, CalcError> {
        if self.is_zero() {
            return Ok(BigInt::zero());
        }
        if self.exponent >= 0 {
            let exp = u32::try_from(self.exponent).map_err(|_| CalcError::Overflow)?;
            if exp > MAX_INTEGER_EXPONENT {
                return Err(CalcError::Overflow);
            }
            return Ok(&self.mantissa * pow10(exp));
        }
        let Some(mag) = self.exponent.checked_neg() else {
            return Err(CalcError::Overflow);
        };
        let shift = u32::try_from(mag).map_err(|_| CalcError::Overflow)?;
        if shift > MAX_INTEGER_EXPONENT {
            return Err(CalcError::Overflow);
        }
        let (q, r) = self.mantissa.div_rem(&pow10(shift));
        if self.is_negative() && !r.is_zero() {
            Ok(q - 1)
        } else {
            Ok(q)
        }
    }

    /// Whether the value is a whole number, `0` included.
    pub(crate) fn is_whole(&self) -> bool {
        if self.mantissa.is_zero() || self.exponent >= 0 {
            return true;
        }
        let shift = self.exponent.unsigned_abs();
        shift <= digit_count(&self.mantissa) as u64
            && (&self.mantissa % pow10(shift as u32)).is_zero()
    }

    /// `|x|` split at the point: `(q, r, d)` with `|x| = q + r / d` and
    /// `0 <= r < d`, where `d` is a power of ten. The caller keeps the order
    /// within `[-1, MAX_INTEGER_EXPONENT]`, so no power of ten is huge.
    pub(crate) fn split_abs(&self) -> Result<(BigInt, BigInt, BigInt), CalcError> {
        let mantissa = self.mantissa.abs();
        if self.exponent >= 0 {
            let exp = u32::try_from(self.exponent).map_err(|_| CalcError::Overflow)?;
            if exp > MAX_INTEGER_EXPONENT {
                return Err(CalcError::Overflow);
            }
            return Ok((mantissa * pow10(exp), BigInt::zero(), BigInt::one()));
        }
        let shift = self
            .exponent
            .checked_neg()
            .and_then(|mag| u32::try_from(mag).ok())
            .filter(|&shift| shift <= MAX_INTEGER_EXPONENT.saturating_add(self.prec.max(1)))
            .ok_or(CalcError::Overflow)?;
        let d = pow10(shift);
        let (q, r) = mantissa.div_rem(&d);
        Ok((q, r, d))
    }

    /// Nearest integer, ties away from zero.
    pub fn round_half_away(&self) -> Result<BigInt, CalcError> {
        let half = Self::from_unnormalized(BigInt::from(5), -1, self.prec.max(4));
        let prec = self.prec.max(4) + 2;
        if self.is_negative() {
            self.abs().add(&half, prec).floor_to_bigint().map(|n| -n)
        } else {
            self.add(&half, prec).floor_to_bigint()
        }
    }

    /// Exact comparison with a rational, for any exponent. The orders
    /// settle most cases; only values within a factor of ten or so are
    /// multiplied out.
    pub fn cmp_rational(&self, q: &num_rational::BigRational) -> Ordering {
        let sign = |negative: bool, zero: bool| match (zero, negative) {
            (true, _) => 0,
            (false, true) => -1,
            (false, false) => 1,
        };
        let (a, b) = (
            sign(self.is_negative(), self.is_zero()),
            sign(q.is_negative(), q.is_zero()),
        );
        if a != b || a == 0 {
            return a.cmp(&b);
        }
        // |q| lies in (10^(order - 1), 10^(order + 1)).
        let order = i64::from(digit_count(q.numer())) - i64::from(digit_count(q.denom()));
        let magnitude = if self.order() > order {
            Ordering::Greater
        } else if self.order() < order - 1 {
            Ordering::Less
        } else {
            let (num, den) = (q.numer().abs(), q.denom());
            let mantissa = self.mantissa.abs();
            // Close orders keep the exponent within the digits of `q`.
            match u32::try_from(self.exponent) {
                Ok(e) => (mantissa * pow10(e) * den).cmp(&num),
                Err(_) => {
                    let e = u32::try_from(-self.exponent).unwrap_or(u32::MAX);
                    (mantissa * den).cmp(&(num * pow10(e)))
                }
            }
        };
        if a < 0 {
            magnitude.reverse()
        } else {
            magnitude
        }
    }

    /// Exact rational `mantissa * 10^exponent`.
    pub fn to_rational(&self) -> Option<num_rational::BigRational> {
        use num_rational::BigRational;
        if self.is_zero() {
            return Some(BigRational::from(BigInt::zero()));
        }
        if self.exponent >= 0 {
            let exp = u32::try_from(self.exponent).ok()?;
            if exp > MAX_INTEGER_EXPONENT {
                return None;
            }
            Some(BigRational::from(&self.mantissa * pow10(exp)))
        } else {
            let exp = u32::try_from(-self.exponent).ok()?;
            if exp > MAX_INTEGER_EXPONENT {
                return None;
            }
            Some(num_rational::BigRational::new(
                self.mantissa.clone(),
                pow10(exp),
            ))
        }
    }

    /// Whether [`Self::to_integer_exact`] can return a value without building
    /// a power of ten that is past the integer bound.
    pub fn is_integral(&self) -> bool {
        self.is_zero()
            || (self.exponent >= 0
                && u32::try_from(self.exponent).is_ok_and(|exp| exp <= MAX_INTEGER_EXPONENT))
    }

    /// Exact integer when the decimal has no fractional part.
    pub fn to_integer_exact(&self) -> Option<BigInt> {
        if self.is_zero() {
            return Some(BigInt::zero());
        }
        // `from_unnormalized` strips trailing zeros from the mantissa, so a
        // negative exponent always means a real fractional part. Do not build
        // 10^99999 just to discover that `1e-99999` is not an integer.
        if !self.is_integral() {
            return None;
        }
        let exp = u32::try_from(self.exponent).ok()?;
        Some(&self.mantissa * pow10(exp))
    }

    pub fn sqrt(&self, prec: u32) -> Result<Self, CalcError> {
        if self.is_negative() {
            return Err(CalcError::Domain("square root of a negative number"));
        }
        if self.is_zero() {
            return Ok(Self::zero(prec));
        }
        let work = work_prec(prec);
        let x = self.round_to(work);
        // The integer square root of the mantissa, scaled to twice the
        // working digits with an even exponent. Newton on decimal floats
        // started from one digit and ran every step at full precision.
        let digits = digit_count(&x.mantissa);
        let mut shift = work.saturating_mul(2).saturating_sub(digits);
        if x.exponent.saturating_sub(i64::from(shift)).rem_euclid(2) != 0 {
            shift += 1;
        }
        let exponent = x.exponent.saturating_sub(i64::from(shift));
        let root = (&x.mantissa * pow10(shift)).sqrt();
        let guess = Self::from_unnormalized(root, exponent.div_euclid(2), work);
        Ok(snap_close_integer(guess, prec))
    }

    /// Positive integer root. Degree 2 is [`Self::sqrt`].
    pub fn nth_root(&self, n: u32, prec: u32) -> Result<Self, CalcError> {
        if n == 0 {
            return Err(CalcError::Domain("root degree must not be zero"));
        }
        if self.is_negative() {
            return Err(CalcError::Domain("root of a negative number"));
        }
        if n == 1 || self.is_zero() {
            return Ok(self.round_to(prec));
        }
        if n == 2 {
            return self.sqrt(prec);
        }
        let work = work_prec(prec);
        let x = self.round_to(work);
        let mut guess = nth_root_guess(&x, n, work)?;
        let degree = Self::from_i64(i64::from(n), work);
        let degree_m1 = Self::from_i64(i64::from(n - 1), work);
        let mut converged = false;
        for _ in 0..80 {
            let power = guess.powi(i64::from(n - 1), work)?;
            if power.is_zero() {
                break;
            }
            let next = degree_m1
                .mul(&guess, work)
                .add(&x.div(&power, work)?, work)
                .div(&degree, work)?;
            if next.nearly(&guess, work.saturating_sub(1)) {
                guess = next;
                converged = true;
                break;
            }
            guess = next;
        }
        if !converged {
            // Newton is sensitive when the degree is large. Fall back to the
            // well-conditioned exp(ln(x) / n) form rather than return a guess
            // that never settled.
            let ln = self.ln(work)?;
            let scaled = ln.div(&DecFloat::from_i64(i64::from(n), work), work)?;
            return Ok(snap_close_integer(scaled.exp(work)?, prec));
        }
        Ok(snap_close_integer(guess, prec))
    }

    pub fn exp(&self, prec: u32) -> Result<Self, CalcError> {
        if self.is_zero() {
            return Ok(Self::one(prec));
        }
        let work = work_prec(prec);
        // `n` and `r` need the extra digits. The series only needs `work`.
        let high = reduction_prec(self.order(), work, 8)?;
        let x = self.round_to(high);
        let ln10 = Self::ln10(high);
        let n = x.div(&ln10, high)?.round_half_away()?;
        if n.bits() > 62 {
            return Err(CalcError::Overflow);
        }
        let r = x.sub(&ln10.mul(&Self::from_bigint(&n, high), high), high);
        let y = exp_reduced(&r.round_to(work), work)?;
        let n_i = n.to_i64().ok_or(CalcError::Overflow)?;
        let exp = y.exponent.saturating_add(n_i);
        Ok(snap_close_integer(
            Self::from_unnormalized(y.mantissa, exp, work),
            prec,
        ))
    }

    /// `exp(x) - 1`, kept accurate when `x` is small.
    pub fn exp_minus_one(&self, prec: u32) -> Result<Self, CalcError> {
        exp_minus_one_series(self, prec)
    }

    /// `ln(1 + x)`, kept accurate for a small `x` where `1 + x` would round
    /// away. Uses `ln(1 + x) = 2 artanh(x / (2 + x))`.
    pub fn ln_1p(&self, prec: u32) -> Result<Self, CalcError> {
        let work = work_prec(prec);
        let x = self.round_to(work);
        let one_plus = Self::one(work).add(&x, work);
        if !one_plus.is_positive() {
            return Err(CalcError::Domain("logarithm of a non-positive number"));
        }
        let tenth = Self::from_decimal(BigInt::one(), -1, work);
        if x.abs().cmp_val(&tenth) == Ordering::Greater {
            return one_plus.ln(prec);
        }
        let two = Self::from_i64(2, work);
        let y = x.div(&two.add(&x, work), work)?;
        Ok(snap_close_integer(ln_from_artanh(&y, work)?, prec))
    }

    pub fn ln(&self, prec: u32) -> Result<Self, CalcError> {
        if !self.is_positive() {
            return Err(CalcError::Domain("logarithm of a non-positive number"));
        }
        let work = work_prec(prec);
        let mut powered = self.order();
        let mut m = self.round_to(work + 4);
        // A value in [0.7071, 1) is already in the series range. Scaling it
        // to 9.99... and subtracting ln(10) cancels every digit that
        // `1 - x` is short of 1: `ln(1 - 5e-19)` kept one digit in 20.
        let low = Self::from_unnormalized(BigInt::from(7071), -4, 4);
        if powered == -1 && m.cmp_val(&low) != Ordering::Less {
            powered = 0;
        }
        m.exponent -= powered;
        m.prec = work + 4;
        // Halve into [1/sqrt(2), sqrt(2)), so the artanh argument stays near 0.17.
        let sqrt2 = Self::sqrt2(work + 4);
        let mut halves = 0i64;
        while m.cmp_val(&sqrt2) != Ordering::Less && halves < 8 {
            m = m.div(&Self::from_i64(2, work + 4), work + 4)?;
            halves += 1;
        }
        let one = Self::one(work + 4);
        let y = m
            .sub(&one, work + 4)
            .div(&m.add(&one, work + 4), work + 4)?;
        let mut sum = ln_from_artanh(&y, work + 4)?;
        if halves != 0 {
            let scaled = Self::ln2(work + 6).mul(&Self::from_i64(halves, work + 6), work + 6);
            sum = sum.add(&scaled, work + 4);
        }
        if powered != 0 {
            let scaled = Self::ln10(work + 6).mul(&Self::from_i64(powered, work + 6), work + 6);
            sum = sum.add(&scaled, work + 4);
        }
        Ok(snap_close_integer(sum, prec))
    }

    pub fn sin_cos(&self, prec: u32) -> Result<(Self, Self), CalcError> {
        if self.is_zero() {
            return Ok((Self::zero(prec), Self::one(prec)));
        }
        let work = work_prec(prec);
        // The quadrant split needs the extra digits. The series only needs `work`.
        let high = reduction_prec(self.order(), work, 12)?;
        let half_pi = Self::pi(high).div(&Self::from_i64(2, high), high)?;
        let x = self.round_to(high);
        let q = x.div(&half_pi, high)?.round_half_away()?;
        let r = x.sub(&half_pi.mul(&Self::from_bigint(&q, high), high), high);
        let (mut s, mut c) = sin_cos_series(&r.round_to(work), work)?;
        let qmod = q.mod_floor(&BigInt::from(4));
        match qmod.to_i32().unwrap_or(0) {
            0 => {}
            1 => {
                let ns = c;
                c = s.neg();
                s = ns;
            }
            2 => {
                s = s.neg();
                c = c.neg();
            }
            _ => {
                let ns = c.neg();
                c = s;
                s = ns;
            }
        }
        // A non-zero quadrant multiple can leave a rounding speck where the
        // true value is 0 (sin of pi, cos of pi/2).
        if !q.is_zero() {
            s = snap_noise(s, prec);
            c = snap_noise(c, prec);
        }
        Ok((snap_close_integer(s, prec), snap_close_integer(c, prec)))
    }

    pub fn sin(&self, prec: u32) -> Result<Self, CalcError> {
        Ok(self.sin_cos(prec)?.0)
    }

    pub fn cos(&self, prec: u32) -> Result<Self, CalcError> {
        Ok(self.sin_cos(prec)?.1)
    }

    pub fn tan(&self, prec: u32) -> Result<Self, CalcError> {
        let (s, c) = self.sin_cos(work_prec(prec))?;
        if c.is_zero() {
            return Err(CalcError::Domain("tangent is undefined"));
        }
        Ok(snap_close_integer(s.div(&c, work_prec(prec))?, prec))
    }

    pub fn atan(&self, prec: u32) -> Result<Self, CalcError> {
        if self.is_zero() {
            return Ok(Self::zero(prec));
        }
        if self.is_negative() {
            return Ok(self.neg().atan(prec)?.neg());
        }
        let work = work_prec(prec);
        let one = Self::one(work);
        let x = self.round_to(work);
        if x.cmp_val(&one) == Ordering::Greater {
            let half_pi = Self::pi(work).div(&Self::from_i64(2, work), work)?;
            let inv = one.div(&x, work)?;
            return Ok(snap_close_integer(
                half_pi.sub(&atan_unit(&inv, work)?, work),
                prec,
            ));
        }
        Ok(snap_close_integer(atan_unit(&x, work)?, prec))
    }

    /// `atan2(y, x)`, range (-pi, pi].
    pub fn atan2(y: &Self, x: &Self, prec: u32) -> Result<Self, CalcError> {
        if y.is_zero() && x.is_zero() {
            return Ok(Self::zero(prec));
        }
        if y.is_zero() {
            return if x.is_negative() {
                Ok(Self::pi(prec))
            } else {
                Ok(Self::zero(prec))
            };
        }
        if x.is_zero() {
            let half = Self::pi_over(2, prec);
            return Ok(if y.is_positive() { half } else { half.neg() });
        }
        // The half turn is added at working precision and rounded once.
        let work = work_prec(prec);
        let slope = y.div(x, work)?;
        let angle = slope.atan(work)?;
        let angle = if x.is_positive() {
            angle
        } else if y.is_positive() {
            angle.add(&Self::pi(work), work)
        } else {
            angle.sub(&Self::pi(work), work)
        };
        Ok(snap_close_integer(angle, prec))
    }

    pub fn asin(&self, prec: u32) -> Result<Self, CalcError> {
        let work = work_prec(prec);
        let one = Self::one(work);
        let x = self.round_to(work);
        if x.abs().cmp_val(&one) == Ordering::Greater {
            return Err(CalcError::Domain("inverse sine argument out of range"));
        }
        if x.abs().cmp_val(&one) == Ordering::Equal {
            let half = Self::pi_over(2, prec);
            return Ok(if x.is_negative() { half.neg() } else { half });
        }
        let under = one.sub(&x, work).mul(&one.add(&x, work), work);
        let adjacent = under.sqrt(work)?;
        Self::atan2(&x, &adjacent, prec)
    }

    /// `atan2(sqrt((1 - x)(1 + x)), x)`. `pi/2 - asin(x)` cancels near 1:
    /// `acos(0.999999999999)` would keep six digits.
    pub fn acos(&self, prec: u32) -> Result<Self, CalcError> {
        let work = work_prec(prec);
        let one = Self::one(work);
        let x = self.round_to(work);
        if x.abs().cmp_val(&one) == Ordering::Greater {
            return Err(CalcError::Domain("inverse cosine argument out of range"));
        }
        let under = one.sub(&x, work).mul(&one.add(&x, work), work);
        let opposite = under.sqrt(work)?;
        Self::atan2(&opposite, &x, prec)
    }

    /// Positive integer power, then one rounding. Negative exponents invert.
    pub fn powi(&self, exp: i64, prec: u32) -> Result<Self, CalcError> {
        if exp == 0 {
            return Ok(Self::one(prec));
        }
        if self.is_zero() {
            return if exp > 0 {
                Ok(Self::zero(prec))
            } else {
                Err(CalcError::DivideByZero)
            };
        }
        let neg = exp < 0;
        // `unsigned_abs` keeps `i64::MIN`, which has no `i64` magnitude.
        let mut e = exp.unsigned_abs();
        let bits = 64 - e.leading_zeros();
        let work = work_prec(prec).saturating_add(bits);
        let mut result = Self::one(work);
        let mut base = self.round_to(work);
        while e > 0 {
            if e & 1 == 1 {
                result = result.mul(&base, work);
            }
            e >>= 1;
            if e > 0 {
                base = base.mul(&base, work);
            }
        }
        // One rounding: invert the working value, not the rounded one.
        if neg {
            Self::one(work).div(&result, prec)
        } else {
            Ok(result.round_to(prec))
        }
    }

    /// `pi / n`, rounded once. Dividing `pi(prec)` rounds twice, and
    /// `pi / 2` came out as `1.5707963268`.
    pub fn pi_over(n: i64, prec: u32) -> Self {
        let work = prec.saturating_add(4);
        Self::pi(work)
            .div(&Self::from_i64(n, work), prec)
            .expect("n is not zero")
    }

    pub fn pi(prec: u32) -> Self {
        with_const(ConstId::Pi, prec, |prec| {
            pi_unrounded(const_work(prec)).round_to(prec)
        })
    }

    pub fn ln2(prec: u32) -> Self {
        with_const(ConstId::Ln2, prec, |prec| {
            ln2_unrounded(const_work(prec)).round_to(prec)
        })
    }

    pub fn ln10(prec: u32) -> Self {
        with_const(ConstId::Ln10, prec, |prec| {
            let work = const_work(prec);
            // ln(10) = 3 ln(2) + ln(5/4). The series for ln(2) runs at `work`,
            // matching the digits from before the cache.
            let ln2 = ln2_unrounded(work);
            let ln_5_4 = ln_from_artanh(&recip_int(9, work), work).expect("ln(5/4)");
            ln2.mul(&Self::from_i64(3, work), work)
                .add(&ln_5_4, work)
                .round_to(prec)
        })
    }

    /// Round to `prec` and collapse values that sit a hair below an integer.
    pub fn polished(&self, prec: u32) -> Self {
        snap_close_integer(self.clone(), prec)
    }

    pub fn e(prec: u32) -> Self {
        with_const(ConstId::E, prec, |prec| {
            let root = Self::sqrt_e(prec.saturating_add(4));
            root.mul(&root, prec.saturating_add(4)).round_to(prec)
        })
    }

    pub(crate) fn sqrt_e(prec: u32) -> Self {
        with_const(ConstId::SqrtE, prec, |prec| {
            let half = Self::from_decimal(BigInt::from(5), -1, prec.saturating_add(4));
            half.exp(prec).expect("sqrt e")
        })
    }

    pub(crate) fn sqrt2(prec: u32) -> Self {
        with_const(ConstId::Sqrt2, prec, |prec| {
            let work = const_work(prec);
            Self::from_i64(2, work)
                .sqrt(work)
                .expect("sqrt 2")
                .round_to(prec)
        })
    }

    fn from_unnormalized(mantissa: BigInt, exponent: i64, prec: u32) -> Self {
        let prec = prec.max(1);
        if mantissa.is_zero() {
            return Self::zero(prec);
        }
        let (mut mantissa, adj) = round_mantissa(&mantissa, prec);
        let mut exponent = exponent.saturating_add(adj);
        if mantissa.is_zero() {
            return Self::zero(prec);
        }
        strip_trailing_zeros(&mut mantissa, &mut exponent);
        Self {
            mantissa,
            exponent,
            prec,
        }
    }

    fn nearly(&self, other: &Self, prec: u32) -> bool {
        if self.cmp_val(other) == Ordering::Equal {
            return true;
        }
        let diff = self.sub(other, prec.saturating_add(2));
        if diff.is_zero() {
            return true;
        }
        let scale = self.order().max(other.order());
        diff.order() <= scale - prec as i64 + 1
    }

    /// Decimal rendering at a display precision.
    ///
    /// This is Emacs Calc's normal format, `(float 0)`. `calc-display-sci-high`
    /// is 0 and `calc-display-sci-low` is -3, so the number is written in full
    /// while its order runs from -2 through `prec - 1`. The stored `self.prec`
    /// is the digits the value keeps, which is not this display precision.
    pub(crate) fn format_decimal(&self, prec: u32) -> String {
        if self.is_zero() {
            // A float zero is `0.`, so it is distinct from the integer 0.
            return "0.".to_string();
        }
        let neg = if self.is_negative() { "-" } else { "" };
        let digits = self.mantissa.abs().to_str_radix(10);
        let order = self.exponent.saturating_add(digits.len() as i64 - 1);
        if uses_scientific(order, prec) {
            format!("{neg}{}e{order}", scientific_mantissa(&digits))
        } else {
            format!("{neg}{}", fixed_point(&digits, self.exponent))
        }
    }
}

/// Fixed notation, Calc's `(fix n)` float format (`n d f`).
///
/// A value of at least about `10^-n` is written with exactly `n` digits after
/// the point, rounded half away from zero (`0.125` is `0.13` at 2). A smaller
/// one would read as zero, so it is written in scientific notation rounded to
/// `n` significant digits, trailing zeros kept (`0.0000099999` is `1.000e-5`
/// at 3). A negative `n` always writes `|n|` places, so `0.0004` is `0.000`
/// at -3. A value past `10^MAX_FIX_ORDER` stays scientific, where Calc would
/// write every digit.
pub(crate) fn format_fix(f: &DecFloat, figs: i32) -> String {
    let forced = figs < 0;
    let figs = i64::from(figs.unsigned_abs());
    if f.is_zero() {
        return fixed_places(&BigInt::zero(), figs);
    }
    let neg = if f.is_negative() { "-" } else { "" };
    let (mut mant, mut exp) = (f.mantissa.abs(), f.exponent);
    while (&mant % 10u32).is_zero() {
        mant /= 10u32;
        exp += 1;
    }
    let digits = digit_count(&mant) as i64;
    let order = exp + digits - 1;
    if order < MAX_FIX_ORDER && (forced || exp + digits > -figs) {
        let scaled = shift_rounding(&mant, exp + figs, digits);
        return format!("{neg}{}", fixed_places(&scaled, figs));
    }
    if figs > 0 && digits > figs {
        mant = shift_rounding(&mant, figs - digits, digits);
        exp += digits - figs;
    }
    let text = mant.to_str_radix(10);
    let order = exp + text.len() as i64 - 1;
    let body = if text.len() > 1 {
        format!("{}.{}", &text[..1], &text[1..])
    } else {
        text
    };
    format!("{neg}{body}e{order}")
}

/// Past this order a fixed float stays scientific: it would be that many
/// digits long.
const MAX_FIX_ORDER: i64 = 10_000;

/// `m * 10^shift`, rounded half away from zero when `shift` is negative.
/// `digits` is the length of `m`, so a shift far past it is `0` at once.
fn shift_rounding(m: &BigInt, shift: i64, digits: i64) -> BigInt {
    if shift >= 0 {
        return m * pow10(shift as u32);
    }
    let k = -shift;
    if k > digits {
        return BigInt::zero();
    }
    let unit = pow10(k as u32);
    let (q, r) = m.div_rem(&unit);
    if r * 2u32 >= unit { q + 1u32 } else { q }
}

/// The integer `n` read with `figs` digits after the point: `5` at 3 is
/// `0.005`, and at 0 it is `5.`.
fn fixed_places(n: &BigInt, figs: i64) -> String {
    let mut text = n.to_str_radix(10);
    let figs = figs as usize;
    if text.len() <= figs {
        text = format!("{}{text}", "0".repeat(figs + 1 - text.len()));
    }
    let split = text.len() - figs;
    format!("{}.{}", &text[..split], &text[split..])
}

/// Scientific notation when `order` is at least `prec`, or at most -3.
pub(crate) fn uses_scientific(order: i64, prec: u32) -> bool {
    let prec = i64::from(prec.max(1));
    order >= prec || order <= -3
}

impl fmt::Display for DecFloat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.format_decimal(DEFAULT_PRECISION))
    }
}

impl fmt::Debug for DecFloat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} (man={}, exp={}, prec={})",
            self.format_decimal(DEFAULT_PRECISION),
            self.mantissa,
            self.exponent,
            self.prec
        )
    }
}

/// `d` or `d.ddd`, with trailing zeros removed from the fraction.
pub(crate) fn scientific_mantissa(digits: &str) -> String {
    let mut frac: String = digits.chars().skip(1).collect();
    while frac.ends_with('0') {
        frac.pop();
    }
    if frac.is_empty() {
        digits[..1].to_string()
    } else {
        format!("{}.{}", &digits[..1], frac)
    }
}

/// Fixed-point digits. A whole number keeps a trailing point (`6378137.`)
/// so a float does not look like an integer. Scientific form is unchanged:
/// the exponent already sets it apart.
pub(crate) fn fixed_point(digits: &str, exponent: i64) -> String {
    let body = if exponent >= 0 {
        let zeros = exponent as usize;
        format!("{digits}{}", "0".repeat(zeros))
    } else {
        let places = (-exponent) as usize;
        if places < digits.len() {
            let split = digits.len() - places;
            let (whole, frac) = digits.split_at(split);
            let frac = frac.trim_end_matches('0');
            if frac.is_empty() {
                whole.to_string()
            } else {
                format!("{whole}.{frac}")
            }
        } else {
            let zeros = places - digits.len();
            let frac = digits.trim_end_matches('0');
            if frac.is_empty() {
                "0".to_string()
            } else {
                format!("0.{}{frac}", "0".repeat(zeros))
            }
        }
    };
    if body.contains('.') {
        body
    } else {
        format!("{body}.")
    }
}

fn work_prec(prec: u32) -> u32 {
    prec.saturating_add(8).saturating_add(prec / 5).max(16)
}

/// Extra digits for argument reduction. Past this, `pi` and `ln10` take
/// seconds, so the call overflows instead.
const MAX_REDUCTION_EXTRA: u32 = 2_048;

fn reduction_prec(order: i64, work: u32, pad: u32) -> Result<u32, CalcError> {
    // Only a large argument loses digits to the reduction. A tiny one is
    // already its own remainder, so `exp(1e-3000)` needs nothing extra.
    let mag = u32::try_from(order.max(0)).map_err(|_| CalcError::Overflow)?;
    let extra = mag.saturating_add(pad);
    if extra > MAX_REDUCTION_EXTRA {
        return Err(CalcError::Overflow);
    }
    Ok(work.saturating_add(extra))
}

pub(crate) fn digit_count(n: &BigInt) -> u32 {
    if n.is_zero() {
        return 1;
    }
    // `(bits - 1) * log10(2) + 1` is the digit count or one below it.
    // Correct the estimate against powers of ten instead of printing the
    // number: `to_str_radix` is quadratic and this runs on every rounding.
    let mag = n.magnitude();
    let bits = n.bits();
    let mut digits = ((bits - 1) as f64 * std::f64::consts::LOG10_2) as u32 + 1;
    while digits > 1 && mag < pow10(digits - 1).magnitude() {
        digits -= 1;
    }
    while mag >= pow10(digits).magnitude() {
        digits += 1;
    }
    digits
}

/// Powers of ten below this exponent are kept in a per-thread table.
const POW10_CACHED: usize = 4096;

/// `10^n`. Every rounding asks for a few of these, and raising 10 afresh
/// each time was most of the cost of a 1000-digit `exp`.
pub(crate) fn pow10(n: u32) -> BigInt {
    thread_local! {
        static TABLE: std::cell::RefCell<Vec<BigInt>> =
            std::cell::RefCell::new(vec![BigInt::one()]);
    }
    let index = n as usize;
    if index >= POW10_CACHED {
        return BigInt::from(10).pow(n);
    }
    TABLE.with(|table| {
        let mut table = table.borrow_mut();
        while table.len() <= index {
            let next = &table[table.len() - 1] * 10u32;
            table.push(next);
        }
        table[index].clone()
    })
}

fn div_round(num: &BigInt, den: &BigInt) -> BigInt {
    let (q, r) = num.div_rem(den);
    if r.is_zero() {
        return q;
    }
    if r.abs() * BigInt::from(2) >= den.abs() {
        if num.sign() == den.sign() {
            q + 1
        } else {
            q - 1
        }
    } else {
        q
    }
}

/// Round `m` to `prec` significant digits. The second value is added to the exponent.
fn round_mantissa(m: &BigInt, prec: u32) -> (BigInt, i64) {
    if m.is_zero() {
        return (BigInt::zero(), 0);
    }
    let digits = digit_count(m);
    if digits <= prec {
        return (m.clone(), 0);
    }
    let drop = digits - prec;
    let mut q = div_round(m, &pow10(drop));
    let mut adj = drop as i64;
    let qd = digit_count(&q);
    if qd > prec {
        let extra = qd - prec;
        q = div_round(&q, &pow10(extra));
        adj += extra as i64;
    }
    (q, adj)
}

fn strip_trailing_zeros(mantissa: &mut BigInt, exponent: &mut i64) {
    if mantissa.is_zero() {
        *exponent = 0;
        return;
    }
    let ten = BigInt::from(10);
    loop {
        let (q, r) = mantissa.div_rem(&ten);
        if !r.is_zero() {
            break;
        }
        *mantissa = q;
        *exponent = exponent.saturating_add(1);
    }
}

/// Extra digits the constant series keep before the final rounding.
fn const_work(prec: u32) -> u32 {
    prec.saturating_add(8).max(16)
}

/// A low-precision initial guess for Newton's nth root.
///
/// An integer root of the scaled mantissa is not good enough: for large
/// degrees it can be off by a factor of two, and the Newton iteration has a
/// narrow convergence basin. The exp/ln form is accurate enough at 16–24
/// digits, and those constants are cached.
fn nth_root_guess(x: &DecFloat, n: u32, work: u32) -> Result<DecFloat, CalcError> {
    let guess_prec = work.clamp(16, 24);
    let x = x.round_to(guess_prec);
    let ln = x.ln(guess_prec)?;
    let scaled = ln.div(&DecFloat::from_i64(i64::from(n), guess_prec), guess_prec)?;
    Ok(scaled.exp(guess_prec)?.round_to(work))
}

fn pi_unrounded(prec: u32) -> DecFloat {
    let a = atan_series(&recip_int(5, prec), prec);
    let b = atan_series(&recip_int(239, prec), prec);
    a.mul(&DecFloat::from_i64(16, prec), prec)
        .sub(&b.mul(&DecFloat::from_i64(4, prec), prec), prec)
}

fn ln2_unrounded(prec: u32) -> DecFloat {
    // ln(2) = 2 artanh(1/3).
    ln_from_artanh(&recip_int(3, prec), prec).expect("ln2")
}

#[derive(Clone, Copy, Eq, PartialEq, Hash)]
enum ConstId {
    Pi,
    Ln2,
    Ln10,
    E,
    SqrtE,
    Sqrt2,
}

struct ConstSlot {
    prec: u32,
    value: DecFloat,
}

fn const_cache() -> &'static Mutex<HashMap<ConstId, ConstSlot>> {
    static CACHE: LazyLock<Mutex<HashMap<ConstId, ConstSlot>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    &CACHE
}

/// 110 significant digits from the series above. A request that fits in the
/// table is a rounding, and a wider request replaces the slot. `e` is
/// `sqrt(e)^2` and is computed, because that formula is not this table.
fn seed_text(id: ConstId) -> Option<&'static str> {
    match id {
        ConstId::Pi => Some(
            "3.1415926535897932384626433832795028841971693993751058209749445923078164062862089986280348253421170679821480865",
        ),
        ConstId::Ln2 => Some(
            "0.69314718055994530941723212145817656807550013436025525412068000949339362196969471560586332699641868754200148102",
        ),
        ConstId::Ln10 => Some(
            "2.302585092994045684017991454684364207601101488628772976033327900967572609677352480235997205089598298341967784",
        ),
        ConstId::Sqrt2 => Some(
            "1.4142135623730950488016887242096980785696718753769480731766797379907324784621070388503875343276415727350138462",
        ),
        ConstId::E | ConstId::SqrtE => None,
    }
}

fn parse_seed(text: &str) -> DecFloat {
    let (head, frac) = text.split_once('.').expect("constant seed");
    let mut digits = String::with_capacity(head.len() + frac.len());
    digits.push_str(head);
    digits.push_str(frac);
    let mantissa = BigInt::parse_bytes(digits.as_bytes(), 10).expect("constant seed");
    let prec = digit_count(&mantissa);
    DecFloat::from_unnormalized(mantissa, -(frac.len() as i64), prec)
}

fn load_const(id: ConstId, prec: u32) -> Option<DecFloat> {
    let guard = const_cache().lock().unwrap_or_else(|err| err.into_inner());
    let slot = guard.get(&id)?;
    (slot.prec >= prec).then(|| slot.value.round_to(prec))
}

fn store_const(id: ConstId, prec: u32, value: DecFloat) {
    let mut guard = const_cache().lock().unwrap_or_else(|err| err.into_inner());
    let replace = guard.get(&id).is_none_or(|slot| slot.prec < prec);
    if replace {
        guard.insert(id, ConstSlot { prec, value });
    }
}

fn with_const(id: ConstId, prec: u32, compute: impl FnOnce(u32) -> DecFloat) -> DecFloat {
    if let Some(hit) = load_const(id, prec) {
        return hit;
    }
    if let Some(text) = seed_text(id) {
        let seed = parse_seed(text);
        if seed.prec() >= prec {
            let rounded = seed.round_to(prec);
            store_const(id, seed.prec(), seed);
            return rounded;
        }
    }
    let value = compute(prec);
    store_const(id, prec, value.clone());
    value
}

fn recip_int(n: i64, prec: u32) -> DecFloat {
    DecFloat::one(prec)
        .div(&DecFloat::from_i64(n, prec), prec)
        .expect("reciprocal of a small integer")
}

fn negligible(term: &DecFloat, sum: &DecFloat, prec: u32) -> bool {
    if term.is_zero() {
        return true;
    }
    if sum.is_zero() {
        return false;
    }
    term.order() < sum.order() - prec as i64 - 1
}

fn snap_noise(value: DecFloat, prec: u32) -> DecFloat {
    if value.is_zero() || value.order() < 1 - prec as i64 {
        DecFloat::zero(prec)
    } else {
        value
    }
}

/// Turn a value that is only a guard-digit speck away from an integer into
/// that integer: Newton's `sqrt(4)` or `81^(1/4)` can stop a few units past
/// the last digit. The test reads the unrounded value. Judging the rounded
/// one would also snap a true result one unit below a power of ten, so
/// `sqrt(0.999999999998)` would come back as `1.` instead of
/// `0.999999999999`, which Emacs Calc and PARI/GP both give.
fn snap_close_integer(value: DecFloat, prec: u32) -> DecFloat {
    let rounded = value.round_to(prec);
    if rounded.is_zero() {
        return rounded;
    }
    let Ok(nearest) = rounded.round_half_away() else {
        return rounded;
    };
    // A value that rounds to zero is a genuine small number, not an integer
    // with a rounding speck. Snapping it would turn `exp(-100)` into `0`.
    if nearest.is_zero() {
        return rounded;
    }
    let wide = value.prec().max(prec.saturating_add(4));
    let diff = value.sub(&DecFloat::from_bigint(&nearest, wide), wide);
    if diff.is_zero() {
        return DecFloat::from_bigint(&nearest, prec);
    }
    // Within 5 * 10^(scale - prec - 3): three digits past the last one shown.
    let scale = digit_count(&nearest) as i64 - 1;
    let speck = DecFloat::from_unnormalized(BigInt::from(5), scale - prec as i64 - 3, wide);
    if diff.abs().cmp_val(&speck) == Ordering::Less {
        DecFloat::from_bigint(&nearest, prec)
    } else {
        rounded
    }
}

/// `exp(x) - 1`, accurate when `x` is small.
fn exp_minus_one_series(x: &DecFloat, prec: u32) -> Result<DecFloat, CalcError> {
    let mut term = x.round_to(prec + 4);
    let mut sum = term.clone();
    for k in 2..(prec as i64 + 30) {
        term = term
            .mul(x, prec + 4)
            .div(&DecFloat::from_i64(k, prec + 4), prec + 4)?;
        sum = sum.add(&term, prec + 4);
        if term.order() < sum.order() - prec as i64 - 2 {
            break;
        }
    }
    Ok(sum)
}

/// `exp` of a remainder already reduced by a multiple of `ln(10)`.
fn exp_reduced(r: &DecFloat, work: u32) -> Result<DecFloat, CalcError> {
    let half = DecFloat::from_decimal(BigInt::from(5), -1, work);
    if r.abs().cmp_val(&half) != Ordering::Greater {
        return Ok(DecFloat::one(work).add(&exp_minus_one_series(r, work)?, work));
    }
    let twice = r.mul(&DecFloat::from_i64(2, work), work);
    let hint = trunc_toward_zero(&twice)?;
    let hint_i = hint.to_i64().ok_or(CalcError::Overflow)?;
    let shift = DecFloat::from_i64(hint_i, work).div(&DecFloat::from_i64(2, work), work)?;
    let hfrac = r.sub(&shift, work);
    let mut y = DecFloat::one(work).add(&exp_minus_one_series(&hfrac, work)?, work);
    if hint_i != 0 {
        y = y.mul(&DecFloat::sqrt_e(work).powi(hint_i, work)?, work);
    }
    Ok(y)
}

/// Integer toward zero. `floor` of a negative value goes the other way.
fn trunc_toward_zero(x: &DecFloat) -> Result<BigInt, CalcError> {
    if x.is_negative() {
        x.abs().floor_to_bigint().map(|n| -n)
    } else {
        x.floor_to_bigint()
    }
}

/// `ln((1+y)/(1-y))` = 2 (y + y^3/3 + y^5/5 + ...).
fn ln_from_artanh(y: &DecFloat, prec: u32) -> Result<DecFloat, CalcError> {
    let y2 = y.mul(y, prec);
    let mut power = y.round_to(prec);
    let mut sum = power.clone();
    let mut n = 1i64;
    let limit = prec as usize * 4 + 40;
    for _ in 0..limit {
        power = power.mul(&y2, prec);
        n += 2;
        let term = power.div(&DecFloat::from_i64(n, prec), prec)?;
        let done = negligible(&term, &sum, prec);
        sum = sum.add(&term, prec);
        if done {
            break;
        }
    }
    Ok(sum.mul(&DecFloat::from_i64(2, prec), prec))
}

fn atan_series(x: &DecFloat, prec: u32) -> DecFloat {
    let x2 = x.mul(x, prec);
    let mut power = x.round_to(prec);
    let mut sum = power.clone();
    let mut subtract = true;
    let mut n = 1i64;
    let limit = prec as usize * 3 + 40;
    for _ in 0..limit {
        power = power.mul(&x2, prec);
        n += 2;
        let term = match power.div(&DecFloat::from_i64(n, prec), prec) {
            Ok(t) => t,
            Err(_) => break,
        };
        let done = negligible(&term, &sum, prec);
        sum = if subtract {
            sum.sub(&term, prec)
        } else {
            sum.add(&term, prec)
        };
        subtract = !subtract;
        if done {
            break;
        }
    }
    sum
}

/// Arctan of a non-negative argument that is at most 1.
fn atan_unit(x: &DecFloat, prec: u32) -> Result<DecFloat, CalcError> {
    let one = DecFloat::one(prec);
    // sqrt(2) - 1, so the remaining series argument stays below ~0.42.
    let thresh = DecFloat::from_unnormalized(BigInt::from(414_213_562_373_i64), -12, prec);
    if x.cmp_val(&thresh) == Ordering::Greater {
        let quarter = DecFloat::pi(prec).div(&DecFloat::from_i64(4, prec), prec)?;
        let t = one.sub(x, prec).div(&one.add(x, prec), prec)?;
        return Ok(quarter.sub(&atan_series(&t, prec), prec));
    }
    Ok(atan_series(x, prec))
}

fn sin_cos_series(x: &DecFloat, prec: u32) -> Result<(DecFloat, DecFloat), CalcError> {
    let x2 = x.mul(x, prec);
    let mut s_term = x.round_to(prec);
    let mut c_term = DecFloat::one(prec);
    let mut s = s_term.clone();
    let mut c = c_term.clone();
    let mut sk = 1i64;
    let mut ck = 0i64;
    let limit = prec as usize * 2 + 40;
    for _ in 0..limit {
        s_term = s_term.mul(&x2, prec).neg();
        s_term = s_term.div(&DecFloat::from_i64((sk + 1) * (sk + 2), prec), prec)?;
        sk += 2;
        c_term = c_term.mul(&x2, prec).neg();
        c_term = c_term.div(&DecFloat::from_i64((ck + 1) * (ck + 2), prec), prec)?;
        ck += 2;
        let s_done = negligible(&s_term, &s, prec);
        let c_done = negligible(&c_term, &c, prec);
        s = s.add(&s_term, prec);
        c = c.add(&c_term, prec);
        if s_done && c_done {
            break;
        }
    }
    Ok((s, c))
}

#[cfg(test)]
mod tests {
    use super::*;
    use num_bigint::BigInt;

    fn p(s: &str, prec: u32) -> DecFloat {
        // Test helper: "3.14", "-0.5", "1e-3", "150".
        let neg = s.starts_with('-');
        let s = s.trim_start_matches('-');
        let (body, exp10) = if let Some((m, e)) = s.split_once(['e', 'E']) {
            (m, e.parse::<i64>().unwrap())
        } else {
            (s, 0)
        };
        let (digits, exp) = if let Some((w, f)) = body.split_once('.') {
            let digs = format!("{w}{f}").trim_start_matches('0').to_string();
            let digs = if digs.is_empty() {
                "0".to_string()
            } else {
                digs
            };
            let exp = exp10 - f.len() as i64;
            (digs, exp)
        } else {
            let digs = body.trim_start_matches('0').to_string();
            let digs = if digs.is_empty() {
                "0".to_string()
            } else {
                digs
            };
            (digs, exp10)
        };
        let mut m = BigInt::parse_bytes(digits.as_bytes(), 10).unwrap();
        if neg {
            m = -m;
        }
        DecFloat::from_unnormalized(m, exp, prec)
    }

    fn assert_starts(value: &DecFloat, prefix: &str) {
        let shown = value.to_string();
        assert!(
            shown.starts_with(prefix),
            "{shown} does not start with {prefix} ({value:?})"
        );
    }

    #[test]
    fn digit_count_matches_the_printed_length() {
        let mut cases = vec![BigInt::one(), BigInt::from(9), BigInt::from(-10)];
        for k in 1..400u32 {
            let p = pow10(k);
            cases.push(&p - 1);
            cases.push(p.clone());
            cases.push(-&p);
            cases.push(BigInt::one() << k);
            cases.push((BigInt::one() << k) - 1);
        }
        for n in cases {
            let printed = n.abs().to_str_radix(10).len() as u32;
            assert_eq!(digit_count(&n), printed, "{n}");
        }
    }

    #[test]
    fn decimal_addition_is_exact() {
        let prec = 12;
        let sum = p("0.1", prec).add(&p("0.2", prec), prec);
        assert_eq!(sum.to_string(), "0.3");
    }

    #[test]
    fn division_and_display() {
        let third = DecFloat::one(12)
            .div(&DecFloat::from_i64(3, 12), 12)
            .unwrap();
        assert_eq!(third.to_string(), "0.333333333333");
        let two_thirds = DecFloat::from_i64(2, 12)
            .div(&DecFloat::from_i64(3, 12), 12)
            .unwrap();
        assert_eq!(two_thirds.to_string(), "0.666666666667");
        assert_eq!(
            DecFloat::from_i64(1, 12)
                .div(&DecFloat::from_i64(2, 12), 12)
                .unwrap()
                .to_string(),
            "0.5"
        );
        assert_eq!(
            DecFloat::from_i64(1, 12)
                .div(&DecFloat::from_i64(8, 12), 12)
                .unwrap()
                .to_string(),
            "0.125"
        );
        assert_eq!(p("75.75", 12).to_string(), "75.75");
        assert_eq!(p("1.5e20", 12).to_string(), "1.5e20");
        assert_eq!(p("1e-6", 12).to_string(), "1e-6");
    }

    #[test]
    fn notation_follows_the_display_precision() {
        // Emacs Calc `(float 0)`: fixed from order -2 through precision-1.
        let typed = p("4.2e10", 2);
        assert_eq!(typed.format_decimal(12), "42000000000.");
        assert_eq!(typed.to_string(), "42000000000.");
        assert_eq!(typed.format_decimal(6), "4.2e10");
        assert_eq!(p("-4.2e10", 2).format_decimal(12), "-42000000000.");
        assert_eq!(p("1e11", 1).format_decimal(12), "100000000000.");
        assert_eq!(p("4.2e11", 2).format_decimal(12), "420000000000.");
        assert_eq!(p("1e12", 1).format_decimal(12), "1e12");
        assert_eq!(p("0.01", 1).format_decimal(12), "0.01");
        assert_eq!(p("0.001", 1).format_decimal(12), "1e-3");
        assert_eq!(p("1.2e-4", 2).format_decimal(12), "1.2e-4");
        assert_eq!(p("4.2e19", 2).format_decimal(20), "42000000000000000000.");
        assert_eq!(p("1e20", 1).format_decimal(20), "1e20");
    }

    #[test]
    fn known_constants() {
        assert_starts(&DecFloat::pi(20), "3.141592653589793");
        assert_starts(&DecFloat::e(20), "2.718281828459045");
        assert_starts(&DecFloat::ln10(20), "2.302585092994045");
        let ln2 = DecFloat::from_i64(2, 20).ln(20).unwrap();
        assert_starts(&ln2, "0.693147180559945");
    }

    #[test]
    fn cached_constants_match_the_series() {
        for prec in 12..=40 {
            let pi = pi_unrounded(const_work(prec)).round_to(prec);
            assert_eq!(
                DecFloat::pi(prec).format_decimal(prec),
                pi.format_decimal(prec),
                "pi {prec}"
            );
            let ln2 = ln2_unrounded(const_work(prec)).round_to(prec);
            assert_eq!(
                DecFloat::ln2(prec).format_decimal(prec),
                ln2.format_decimal(prec),
                "ln2 {prec}"
            );
            let work = const_work(prec);
            let ln10 = ln2_unrounded(work)
                .mul(&DecFloat::from_i64(3, work), work)
                .add(
                    &ln_from_artanh(&recip_int(9, work), work).expect("ln(5/4)"),
                    work,
                )
                .round_to(prec);
            assert_eq!(
                DecFloat::ln10(prec).format_decimal(prec),
                ln10.format_decimal(prec),
                "ln10 {prec}"
            );
            let e = DecFloat::one(prec.saturating_add(4))
                .exp(prec)
                .expect("exp(1)");
            assert_eq!(
                DecFloat::e(prec).format_decimal(prec),
                e.format_decimal(prec),
                "e {prec}"
            );
        }

        assert_eq!(DecFloat::pi(12).format_decimal(12), "3.14159265359");
        assert_eq!(DecFloat::pi(20).format_decimal(20), "3.1415926535897932385");
        assert_eq!(DecFloat::e(12).format_decimal(12), "2.71828182846");
        assert_eq!(DecFloat::e(20).format_decimal(20), "2.7182818284590452354");
        assert_eq!(
            DecFloat::from_i64(2, 12).ln(12).unwrap().format_decimal(12),
            "0.69314718056"
        );
        assert_eq!(
            DecFloat::from_i64(2, 20).ln(20).unwrap().format_decimal(20),
            "0.69314718055994530942"
        );
        assert_eq!(
            DecFloat::from_i64(3, 12).ln(12).unwrap().format_decimal(12),
            "1.09861228867"
        );
        assert_eq!(
            DecFloat::from_i64(3, 20).ln(20).unwrap().format_decimal(20),
            "1.0986122886681096914"
        );
        assert_eq!(DecFloat::ln10(12).format_decimal(12), "2.30258509299");
        assert_eq!(
            DecFloat::ln10(20).format_decimal(20),
            "2.302585092994045684"
        );

        let wide = DecFloat::pi(50);
        assert_eq!(DecFloat::pi(50).format_decimal(50), wide.format_decimal(50));
        assert_eq!(
            DecFloat::pi(20).format_decimal(20),
            wide.round_to(20).format_decimal(20)
        );
        let again = DecFloat::e(50);
        assert_eq!(DecFloat::e(50).format_decimal(50), again.format_decimal(50));
        assert_eq!(
            DecFloat::e(20).format_decimal(20),
            again.round_to(20).format_decimal(20)
        );
    }

    #[test]
    fn exp_ln_roundtrip_and_trig() {
        // At 16 digits e rounds down to 2.718281828459045, and the log of
        // that is 0.99999999999999991, which PARI/GP rounds the same way.
        let one = DecFloat::one(16);
        assert_eq!(
            one.exp(16).unwrap().ln(16).unwrap().format_decimal(16),
            "0.9999999999999999"
        );
        assert_eq!(one.exp(12).unwrap().ln(12).unwrap().to_string(), "1.");
        assert_eq!(DecFloat::zero(12).exp(12).unwrap().to_string(), "1.");
        assert_eq!(DecFloat::one(12).ln(12).unwrap().to_string(), "0.");

        let one_rad = DecFloat::one(16);
        assert_starts(&one_rad.sin(16).unwrap(), "0.84147098480789");
        assert_starts(&one_rad.cos(16).unwrap(), "0.54030230586813");

        let pi = DecFloat::pi(16);
        assert_eq!(pi.sin(16).unwrap().to_string(), "0.");
        assert_eq!(pi.cos(16).unwrap().to_string(), "-1.");
        let half_pi = pi.div(&DecFloat::from_i64(2, 16), 16).unwrap();
        assert_eq!(half_pi.sin(16).unwrap().to_string(), "1.");
        assert_eq!(half_pi.cos(16).unwrap().to_string(), "0.");

        let quarter = pi.div(&DecFloat::from_i64(4, 16), 16).unwrap();
        assert_eq!(quarter.tan(16).unwrap().to_string(), "1.");
        assert_starts(&DecFloat::one(16).atan(16).unwrap(), "0.78539816339744");
        assert_eq!(
            DecFloat::one(16).asin(16).unwrap().to_string(),
            half_pi.round_to(16).to_string()
        );
    }

    #[test]
    fn sqrt_and_powers() {
        assert_eq!(
            DecFloat::from_i64(4, 12).sqrt(12).unwrap().to_string(),
            "2."
        );
        assert_starts(
            &DecFloat::from_i64(2, 16).sqrt(16).unwrap(),
            "1.41421356237309",
        );
        assert_starts(
            &DecFloat::from_i64(2, 20).nth_root(3, 20).unwrap(),
            "1.25992104989487",
        );
        assert_eq!(
            DecFloat::from_i64(2, 20)
                .nth_root(2, 20)
                .unwrap()
                .format_decimal(20),
            DecFloat::from_i64(2, 20)
                .sqrt(20)
                .unwrap()
                .format_decimal(20)
        );
        assert_eq!(
            DecFloat::from_i64(81, 12)
                .nth_root(4, 12)
                .unwrap()
                .to_string(),
            "3."
        );
        assert_eq!(
            DecFloat::from_i64(2, 12).powi(10, 12).unwrap().to_string(),
            "1024."
        );
        assert_eq!(
            DecFloat::from_i64(2, 12).powi(-3, 12).unwrap().to_string(),
            "0.125"
        );
    }

    #[test]
    fn nth_root_handles_high_degrees_and_small_inputs() {
        // These used to leave Newton with a guess around 0.1 and return a
        // wildly wrong value. Keep degrees above 6, both sides of 1, and
        // values far from that guess.
        assert_starts(&p("0.5", 12).nth_root(8, 12).unwrap(), "0.917004043205");
        assert_starts(&p("0.5", 12).nth_root(10, 12).unwrap(), "0.933032991537");
        assert_starts(&p("1.1", 12).nth_root(7, 12).unwrap(), "1.0137088563");
        assert_starts(&p("1.5", 12).nth_root(10, 12).unwrap(), "1.04137974399");
        assert_starts(&p("1e-9", 12).nth_root(100, 12).unwrap(), "0.812830516164");
        assert_starts(&p("0.5", 12).nth_root(4096, 12).unwrap(), "0.999830788932");
        assert_starts(&p("2", 12).nth_root(4096, 12).unwrap(), "1.0001692397");
    }

    #[test]
    fn integer_conversion_uses_the_normalized_exponent() {
        // 120 * 10^-1 is 12, and trailing zeros are stripped on the way in.
        assert_eq!(
            DecFloat::from_decimal(BigInt::from(120), -1, 12).to_integer_exact(),
            Some(BigInt::from(12))
        );
        assert_eq!(
            DecFloat::from_decimal(BigInt::from(15), -1, 12).to_integer_exact(),
            None
        );
        assert_eq!(
            DecFloat::from_decimal(BigInt::one(), -99_999, 12).to_integer_exact(),
            None
        );
        assert_eq!(
            DecFloat::from_decimal(BigInt::one(), 5, 12)
                .to_integer_exact()
                .map(|n| n.to_string()),
            Some("100000".to_string())
        );
    }

    #[test]
    fn floor_rejects_an_exponent_past_the_integer_bound() {
        let past = DecFloat::from_decimal(BigInt::from(1), 100_001, 12);
        assert_eq!(past.floor_to_bigint(), Err(CalcError::Overflow));
        // 2^32 + 5 truncates to 5 if the exponent is cast to u32.
        let wrapped = DecFloat::from_decimal(BigInt::from(1), 4_294_967_301, 12);
        assert_eq!(wrapped.floor_to_bigint(), Err(CalcError::Overflow));
        let min_exp = DecFloat::from_decimal(BigInt::from(1), i64::MIN, 12);
        assert_eq!(min_exp.floor_to_bigint(), Err(CalcError::Overflow));
        assert_eq!(
            DecFloat::from_decimal(BigInt::from(453), -1, 12)
                .floor_to_bigint()
                .unwrap()
                .to_string(),
            "45"
        );
        assert_eq!(
            DecFloat::from_decimal(BigInt::from(-453), -1, 12)
                .floor_to_bigint()
                .unwrap()
                .to_string(),
            "-46"
        );
    }

    #[test]
    fn results_below_a_power_of_ten_are_not_snapped_up() {
        // Emacs Calc and PARI/GP both give these. The old snap judged the
        // rounded value and turned each into the power of ten above it.
        assert_eq!(
            p("0.999999999998", 12).sqrt(12).unwrap().to_string(),
            "0.999999999999"
        );
        assert_eq!(
            p("99.9999999998", 12).sqrt(12).unwrap().to_string(),
            "9.99999999999"
        );
        assert_eq!(
            p("-1e-12", 12).exp(12).unwrap().to_string(),
            "0.999999999999"
        );
        assert_eq!(
            p("1.5e-6", 12).cos(12).unwrap().to_string(),
            "0.999999999999"
        );
        // A guard-digit speck past an exact integer still snaps.
        assert_eq!(p("81", 12).nth_root(4, 12).unwrap().to_string(), "3.");
        assert_eq!(
            p("2", 12).ln(12).unwrap().exp(12).unwrap().to_string(),
            "2."
        );
    }

    #[test]
    fn tiny_results_are_not_snapped_to_zero() {
        // exp(-100) is 3.72e-44. It used to be reported as 0 because a value
        // near zero was treated as a rounding speck of the integer 0.
        let tiny = DecFloat::from_i64(-100, 12).exp(12).unwrap();
        assert!(tiny.is_positive());
        assert_eq!(tiny.to_string(), "3.72007597602e-44");

        // ln(1 + 1e-20) keeps the small value instead of rounding 1 + x to 1.
        let eps = DecFloat::from_decimal(BigInt::one(), -20, 12);
        assert_eq!(eps.ln_1p(12).unwrap().to_string(), "1e-20");
        assert_eq!(eps.ln_1p(12).unwrap().prec(), 12);
    }

    #[test]
    fn huge_magnitude_transcendentals_overflow() {
        let huge = DecFloat::from_decimal(BigInt::from(1), 10_000, 12);
        assert!(matches!(huge.exp(12), Err(CalcError::Overflow)));
        assert!(matches!(huge.sin(12), Err(CalcError::Overflow)));
        assert!(matches!(huge.neg().exp(12), Err(CalcError::Overflow)));
    }

    #[test]
    fn short_dividend_keeps_divisor_digits() {
        // 1/pi at 40 digits. The old scale stopped around 20 digits.
        let inv = DecFloat::one(40).div(&DecFloat::pi(40), 40).unwrap();
        assert_eq!(
            inv.to_string(),
            "0.3183098861837906715377675267450287240689"
        );
    }

    #[test]
    fn large_radian_sine_is_reduced() {
        // Checked against Emacs Calc 31.1 at precision 140, where the
        // reduction has enough digits of pi. Precision 12 rounds those.
        assert_eq!(
            p("1e100", 12).sin(12).unwrap().to_string(),
            "-0.372376123661"
        );
        assert_eq!(
            p("1e24", 12).sin(12).unwrap().to_string(),
            "-0.996472229103"
        );
        assert_eq!(
            p("1.23456789012e40", 12).sin(12).unwrap().to_string(),
            "-0.937086713817"
        );
    }
}
