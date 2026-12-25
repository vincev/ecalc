//! Vectors, as in Emacs Calc.
//!
//! A vector is `[a, b, c]`, and an element may be a vector itself. Where
//! Calc computes a result, the result follows it: `+` and `-` go element by
//! element, a number times a vector scales it, `*` of two vectors is the dot
//! product, and `[1, 2, 3] 2 ^` is that product with itself (`14`). Where
//! Calc leaves a vector unevaluated, such as `sqrt([4, 9])` or
//! `2^[1, 2, 3]`, the operation goes element by element instead. A vector
//! of rows of one length is a matrix, and `matrix.rs` has its products,
//! inverse, and powers.

use crate::error::CalcError;
use crate::matrix::{self, NOT_A_MATRIX, Shape};
use crate::value::{self, Mode, NOT_FOR_VECTOR, Real, Value};
use num_bigint::BigInt;
use num_integer::Integer;
use num_rational::BigRational;
use num_traits::{One, Signed, Zero};
use std::cmp::Ordering;

const SAME_LENGTH: CalcError = CalcError::Domain("vectors need the same length");
const NEGATIVE_POWER: CalcError = CalcError::Domain("a vector has no negative power");
pub(crate) const TOO_DEEP: CalcError = CalcError::Domain("vectors nest too deep");
/// Deepest nesting of vectors. Each level is a recursion when a value is
/// parsed, computed, printed, or dropped.
pub(crate) const MAX_DEPTH: usize = 100;
/// Longest vector `v x` builds. Undo keeps up to 100 copies of the stack,
/// so a much longer one would cost hundreds of megabytes.
pub(crate) const MAX_INDEX: usize = 10_000;

pub(crate) type Unary<'a> = &'a dyn Fn(&Value) -> Result<Value, CalcError>;
pub(crate) type Binary<'a> = &'a dyn Fn(&Value, &Value) -> Result<Value, CalcError>;

/// `op` on every element, at any depth. A number is passed through.
pub(crate) fn map1(v: &Value, op: Unary<'_>) -> Result<Value, CalcError> {
    match v {
        Value::Vector(items) => items
            .iter()
            .map(|item| map1(item, op))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Vector),
        other => op(other),
    }
}

/// `op` element by element. A number meets every element of a vector, and
/// two vectors pair their elements, so they need the same length.
pub(crate) fn map2(a: &Value, b: &Value, op: Binary<'_>) -> Result<Value, CalcError> {
    let items = match (a, b) {
        (Value::Vector(x), Value::Vector(y)) => {
            if x.len() != y.len() {
                return Err(SAME_LENGTH);
            }
            x.iter()
                .zip(y)
                .map(|(x, y)| map2(x, y, op))
                .collect::<Result<Vec<_>, _>>()
        }
        (Value::Vector(x), _) => x.iter().map(|x| map2(x, b, op)).collect(),
        (_, Value::Vector(y)) => y.iter().map(|y| map2(a, y, op)).collect(),
        _ => return op(a, b),
    };
    items.map(Value::Vector)
}

fn flat(items: &[Value]) -> Result<&[Value], CalcError> {
    if items.iter().any(|item| matches!(item, Value::Vector(_))) {
        Err(NOT_A_MATRIX)
    } else {
        Ok(items)
    }
}

/// The sum of `x[i] * y[i]`, as Calc's `*` of two vectors. Nothing is
/// conjugated. An empty product is `0`. The products are kept in full and
/// the sum is rounded once.
pub(crate) fn dot(x: &[Value], y: &[Value], mode: &Mode) -> Result<Value, CalcError> {
    let (x, y) = (flat(x)?, flat(y)?);
    if x.len() != y.len() {
        return Err(SAME_LENGTH);
    }
    matrix::sum_products(x.iter().zip(y), mode)
}

/// `*`. Two flat vectors give the dot product, and a matrix with a matrix
/// or a flat vector gives the matrix product. A number scales.
pub(crate) fn mul(a: &Value, b: &Value, mode: &Mode) -> Result<Value, CalcError> {
    match (a, b) {
        (Value::Vector(_), Value::Vector(_)) => matrix::mul(a, b, mode),
        _ => map2(a, b, &|x, y| value::mul(x, y, mode)),
    }
}

/// `/`. A vector divided by a number goes element by element. Dividing by
/// a square matrix solves a linear system, as in Calc. Dividing by a flat
/// vector would need its inverse, which Calc does not have either.
pub(crate) fn div(a: &Value, b: &Value, mode: &Mode) -> Result<Value, CalcError> {
    match matrix::shape(b) {
        Shape::Number => map2(a, b, &|x, y| value::div(x, y, mode)),
        Shape::Matrix(_, _) => matrix::divide(a, b, mode),
        Shape::Flat(_) => Err(NOT_FOR_VECTOR),
        Shape::Ragged => Err(NOT_A_MATRIX),
    }
}

/// `^`. A flat vector to a positive exact integer power repeats Calc's
/// `*`: `v^2` is `v.v`, `v^3` is `(v.v) v`. A square matrix to any exact
/// integer power is the matrix power. Calc leaves any other power of a
/// vector unevaluated (`[4, 9]^0.5`, `[1, 2, 3]^2.`, `[1, 2]^0`), so that
/// goes element by element, as does a number to a vector power:
/// `3M7 [1, 2, 3] ^` is `[3 mod 7, 2 mod 7, 6 mod 7]`. A negative integer
/// power of a flat vector would need an inverse, which Calc does not find
/// either.
pub(crate) fn pow(base: &Value, exp: &Value, mode: &Mode) -> Result<Value, CalcError> {
    match (base, exp) {
        (Value::Vector(_), Value::Vector(_)) => Err(NOT_FOR_VECTOR),
        (Value::Vector(items), Value::Real(Real::Int(n))) => match matrix::shape(base) {
            Shape::Matrix(_, _) => matrix::power(base, n, mode),
            _ if n.is_zero() => map2(base, exp, &|x, y| value::pow(x, y, mode)),
            _ => vector_power(items, n, mode),
        },
        _ => map2(base, exp, &|x, y| value::pow(x, y, mode)),
    }
}

fn vector_power(items: &[Value], n: &BigInt, mode: &Mode) -> Result<Value, CalcError> {
    if n.is_negative() {
        return Err(NEGATIVE_POWER);
    }
    let items = flat(items)?;
    let half: BigInt = n / 2u32;
    let odd = n.is_odd();
    if half.is_zero() {
        return Ok(Value::Vector(items.to_vec()));
    }
    let squared = dot(items, items, mode)?;
    let scale = if half.is_one() {
        squared
    } else {
        value::pow(&squared, &Value::from_int(half), mode)?
    };
    if odd {
        map2(&scale, &Value::Vector(items.to_vec()), &|x, y| {
            value::mul(x, y, mode)
        })
    } else {
        Ok(scale)
    }
}

/// `I Q`. A flat vector squares to its dot product with itself, and a
/// matrix to its product with itself.
pub(crate) fn square(v: &Value, mode: &Mode) -> Result<Value, CalcError> {
    match v {
        Value::Vector(_) => matrix::mul(v, v, mode),
        _ => value::square(v, mode),
    }
}

/// `f A`. The sum of the squared magnitudes, as Calc's `abssqr`. A matrix
/// sums over all its elements.
pub(crate) fn abssqr(v: &Value, mode: &Mode) -> Result<Value, CalcError> {
    let Value::Vector(items) = v else {
        return value::abssqr(v, mode);
    };
    let rows = match matrix::shape(v) {
        Shape::Matrix(_, _) => items.as_slice(),
        _ => std::slice::from_ref(v),
    };
    // `x conj(x)` summed exactly and rounded once, like a dot product.
    let mut cells = Vec::new();
    for row in rows {
        let Value::Vector(row) = row else {
            return Err(NOT_A_MATRIX);
        };
        for item in flat(row)? {
            if item.is_mod() {
                return Err(value::NOT_FOR_MOD);
            }
            cells.push(item);
        }
    }
    let conjugates: Vec<Value> = cells.iter().map(|item| value::conj(item)).collect();
    matrix::sum_products(cells.iter().copied().zip(&conjugates), mode)
}

/// `A`. The length of a vector, as Calc's `abs`: `[3, 4]` is `5`. A matrix
/// gives the root of the sum of its squared elements, the Frobenius norm.
pub(crate) fn abs(v: &Value, mode: &Mode) -> Result<Value, CalcError> {
    match v {
        // The sum keeps guard digits, so only the root rounds to the
        // precision. Rounding the sum first left `A` a unit off.
        // `value::sqrt` would round a float argument to the precision
        // first, as for a typed number, and drop those guard digits.
        Value::Vector(_) => {
            let mut wide = mode.clone();
            wide.prec = mode.prec.saturating_add(10);
            match abssqr(v, &wide)? {
                Value::Real(Real::Float(sum)) => Ok(value::round_floats(
                    Value::Real(Real::Float(sum.sqrt(mode.prec)?)),
                    mode.prec,
                )),
                exact => value::sqrt(&exact, mode),
            }
        }
        _ => value::abs(v, mode),
    }
}

/// `&`. A square matrix has an inverse. A flat vector has no reciprocal.
pub(crate) fn recip(v: &Value, mode: &Mode) -> Result<Value, CalcError> {
    match matrix::shape(v) {
        Shape::Number => value::recip(v, mode),
        Shape::Matrix(_, _) => matrix::inverse(v, mode),
        Shape::Flat(_) => Err(NOT_FOR_VECTOR),
        Shape::Ragged => Err(NOT_A_MATRIX),
    }
}

/// `V S`: the elements in Calc's order, as its `sort`. Reals come first by
/// value, then complex numbers by real and imaginary part, then modulo
/// forms by residue and modulus, then vectors element by element. Equal
/// values keep an integer before a fraction before a float.
pub fn sort(v: &Value, _mode: &Mode) -> Result<Value, CalcError> {
    let Value::Vector(items) = v else {
        return Err(CalcError::Domain("V S needs a vector"));
    };
    let mut items = items.clone();
    items.sort_by(order);
    Ok(Value::Vector(items))
}

/// `I V S`: the reverse of `V S`, as Calc's `rsort`.
pub fn rsort(v: &Value, mode: &Mode) -> Result<Value, CalcError> {
    let Value::Vector(mut items) = sort(v, mode)? else {
        unreachable!("sort gives a vector");
    };
    items.reverse();
    Ok(Value::Vector(items))
}

/// `V +`: sorted, with values that are equal kept once, as Calc's `rdup`.
/// The first of equal values stays, so `[2., 2, 4:2]` is `[2]`. A number
/// becomes a vector of itself.
pub fn rdup(v: &Value, mode: &Mode) -> Result<Value, CalcError> {
    let Value::Vector(_) = v else {
        return Ok(Value::Vector(vec![v.clone()]));
    };
    let Value::Vector(mut items) = sort(v, mode)? else {
        unreachable!("sort gives a vector");
    };
    items.dedup_by(|later, kept| by_value(later, kept) == Ordering::Equal);
    Ok(Value::Vector(items))
}

/// `v f`: the 1-based position of the first element equal to `x`, or `0`,
/// as Calc's `find`. Equal is by value, so `2.` finds `2`, but a modulo
/// form only finds a modulo form of the same modulus.
pub fn find(v: &Value, x: &Value, _mode: &Mode) -> Result<Value, CalcError> {
    let Value::Vector(items) = v else {
        return Err(CalcError::Domain("v f needs a vector"));
    };
    let at = items
        .iter()
        .position(|item| by_value(item, x) == Ordering::Equal)
        .map_or(0, |i| i + 1);
    Ok(Value::from_int(at))
}

/// `H v f`: the position of every element equal to `x`, always as a vector,
/// empty when there is none. Calc has no such command; its
/// `vmask(map(eq, v, x), index(n))` is the same.
pub fn find_all(v: &Value, x: &Value, _mode: &Mode) -> Result<Value, CalcError> {
    let Value::Vector(items) = v else {
        return Err(CalcError::Domain("v f needs a vector"));
    };
    let found = items
        .iter()
        .enumerate()
        .filter(|(_, item)| by_value(item, x) == Ordering::Equal)
        .map(|(i, _)| Value::from_int(i + 1))
        .collect();
    Ok(Value::Vector(found))
}

/// `v r`: vector under the position `n`, element `n` counting from 1, as
/// Calc's `mrow`. A vector of positions picks each, so `[5, 6, 7] [1, 3]`
/// is `[5, 7]`. Of a matrix it is a row.
pub fn element(v: &Value, n: &Value, _mode: &Mode) -> Result<Value, CalcError> {
    let Value::Vector(items) = v else {
        return Err(CalcError::Domain("v r needs a vector"));
    };
    pick(items, n, &mut 0)
}

/// `held` is the size of what has been picked so far: positions may repeat,
/// and each repeat copies a whole element.
fn pick(items: &[Value], n: &Value, held: &mut usize) -> Result<Value, CalcError> {
    if let Value::Vector(positions) = n {
        let picked = positions
            .iter()
            .map(|p| pick(items, p, held))
            .collect::<Result<_, _>>()?;
        return Ok(Value::Vector(picked));
    }
    let at = value::exact_int(n)
        .filter(|n| n.is_positive())
        .ok_or(CalcError::Domain("v r needs a position from 1"))?;
    let item = usize::try_from(&at)
        .ok()
        .and_then(|k| items.get(k - 1))
        .ok_or(CalcError::Domain("index out of range"))?;
    hold(held, item)?;
    Ok(item.clone())
}

/// `V G`: the positions that put the vector in `V S` order, as Calc's
/// `grade`. Equal values keep their order. `I V G` is the reverse, as
/// `rgrade`. Applied to the powers of a primitive root, element `k` is the
/// discrete log of `k`.
pub fn grade(v: &Value, reverse: bool) -> Result<Value, CalcError> {
    let Value::Vector(items) = v else {
        return Err(CalcError::Domain("V G needs a vector"));
    };
    let mut at: Vec<usize> = (0..items.len()).collect();
    at.sort_by(|&i, &j| order(&items[i], &items[j]));
    if reverse {
        at.reverse();
    }
    Ok(Value::Vector(
        at.into_iter().map(|i| Value::from_int(i + 1)).collect(),
    ))
}

/// `V H`: vector under the count `n`. Element `k` of the result, from 0,
/// counts the elements whose floor is `k`, as Calc's `histogram`; the rest
/// are left out. A modulo form counts its residue, where Calc leaves the
/// histogram unevaluated.
pub fn histogram(v: &Value, n: &Value, _mode: &Mode) -> Result<Value, CalcError> {
    let Value::Vector(items) = v else {
        return Err(CalcError::Domain("V H needs a vector"));
    };
    let n = value::exact_int(n)
        .and_then(|n| usize::try_from(n).ok())
        .ok_or(CalcError::Domain("V H needs a count"))?;
    if n > MAX_INDEX {
        return Err(CalcError::Overflow);
    }
    let top = Real::Int(BigInt::from(n));
    let zero = Real::Int(BigInt::zero());
    let mut bins = vec![0usize; n];
    for item in items {
        let bin = match item {
            Value::Mod(a, _) => a.clone(),
            // Out of range is skipped before the floor, so a huge float
            // never forms its integer.
            Value::Real(x) if real_cmp(x, &zero).is_lt() || real_cmp(x, &top).is_ge() => {
                continue;
            }
            Value::Real(x) => value::round_real(x, value::Rounding::Floor)?,
            _ => return Err(CalcError::Domain("V H needs real numbers")),
        };
        if let Some(k) = usize::try_from(&bin).ok().filter(|&k| k < n) {
            bins[k] += 1;
        }
    }
    Ok(Value::Vector(
        bins.into_iter().map(Value::from_int).collect(),
    ))
}

/// `v b`: value under the count `n`, the vector of `n` copies, as Calc's
/// `cvec`. The copies may hold `MAX_HELD_BYTES` in all.
pub fn build(x: &Value, n: &Value, _mode: &Mode) -> Result<Value, CalcError> {
    let n = value::exact_int(n)
        .and_then(|n| usize::try_from(n).ok())
        .ok_or(CalcError::Domain("v b needs a count"))?;
    if n > MAX_INDEX || n.saturating_mul(x.held_bytes()) > MAX_HELD_BYTES {
        return Err(CalcError::Overflow);
    }
    Ok(Value::Vector(vec![x.clone(); n]))
}

/// The most a vector may hold when one short command can make it far larger
/// than its arguments: `v b`, `v r`, `V R`, and `V U`. Undo keeps up to 100
/// stacks.
const MAX_HELD_BYTES: usize = 16 << 20;

/// Add the size of `v` to `held`. Past `MAX_HELD_BYTES` is an overflow.
pub(crate) fn hold(held: &mut usize, v: &Value) -> Result<(), CalcError> {
    *held = held.saturating_add(v.held_bytes());
    if *held > MAX_HELD_BYTES {
        return Err(CalcError::Overflow);
    }
    Ok(())
}

/// Calc's order: by value, then the more exact first. Sorting by value
/// before exactness keeps equal values together, so `V +` drops every
/// duplicate; Calc compares part by part and can leave `(1, 2)` and
/// `(1., 2)` apart.
fn order(a: &Value, b: &Value) -> Ordering {
    by_value(a, b).then_with(|| by_exactness(a, b))
}

fn kind(v: &Value) -> u8 {
    match v {
        Value::Real(_) => 0,
        Value::Complex(_, _) => 1,
        Value::Mod(_, _) => 2,
        Value::Vector(_) => 3,
    }
}

fn by_value(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Real(x), Value::Real(y)) => real_cmp(x, y),
        (Value::Complex(xr, xi), Value::Complex(yr, yi)) => {
            real_cmp(xr, yr).then_with(|| real_cmp(xi, yi))
        }
        (Value::Mod(x, m), Value::Mod(y, n)) => x.cmp(y).then_with(|| m.cmp(n)),
        (Value::Vector(xs), Value::Vector(ys)) => xs
            .iter()
            .zip(ys)
            .map(|(x, y)| by_value(x, y))
            .find(|o| o.is_ne())
            .unwrap_or_else(|| xs.len().cmp(&ys.len())),
        _ => kind(a).cmp(&kind(b)),
    }
}

fn by_exactness(a: &Value, b: &Value) -> Ordering {
    let rank = |r: &Real| match r {
        Real::Int(_) => 0,
        Real::Rat(_) => 1,
        Real::Float(_) => 2,
    };
    match (a, b) {
        (Value::Real(x), Value::Real(y)) => rank(x).cmp(&rank(y)),
        (Value::Complex(xr, xi), Value::Complex(yr, yi)) => rank(xr)
            .cmp(&rank(yr))
            .then_with(|| rank(xi).cmp(&rank(yi))),
        (Value::Vector(xs), Value::Vector(ys)) => xs
            .iter()
            .zip(ys)
            .map(|(x, y)| by_exactness(x, y))
            .find(|o| o.is_ne())
            .unwrap_or(Ordering::Equal),
        _ => Ordering::Equal,
    }
}

/// Two reals compared exactly, a float as the decimal it is.
fn real_cmp(a: &Real, b: &Real) -> Ordering {
    let exact = |r: &Real| match r {
        Real::Int(n) => Some(BigRational::from(n.clone())),
        Real::Rat(q) => Some(q.clone()),
        Real::Float(_) => None,
    };
    match (a, b) {
        (Real::Float(x), Real::Float(y)) => x.cmp_val(y),
        (Real::Float(x), _) => x.cmp_rational(&exact(b).expect("exact")),
        (_, Real::Float(y)) => y.cmp_rational(&exact(a).expect("exact")).reverse(),
        _ => exact(a).cmp(&exact(b)),
    }
}
