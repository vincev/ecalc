//! RPN stack, undo, and the operations behind the keys.
//!
//! Index 0 is the oldest value. The last element is stack level 1.
//! A checkpoint is taken only after a computation succeeds. It saves the
//! stack and the variables. Mode changes are not undoable. `push` and `dup`
//! only change the stack, so a one-shot prefix can survive them.
//!
//! Every pushed number and every result goes on the trail, with the label
//! the key map set for the command. The trail is a log, so undo leaves it.
//!
//! `unary` and `binop` reject a modulo form. The operations Calc defines on
//! one (`+ - * / ^`, negate, reciprocal, square) use `unary_mod` and
//! `binop_mod`, so a new operation cannot take one by accident.
//!
//! All four go element by element through a vector (`vector::map1` and
//! `vector::map2`), so a new operation works on vectors without more code.
//! The few that mean something else for a whole vector or matrix (`*`, `/`,
//! `^`, `A`, `I Q`, `f A`, `&`) use `unary_whole` and `binop_whole` and the
//! functions in `vector.rs` and `matrix.rs`. `V M` makes those go element by
//! element too, and `V R` folds a binary operation over the top vector.

use crate::bits;
use crate::comb;
use crate::error::CalcError;
use crate::float::{MAX_PRECISION, MIN_PRECISION};
use crate::matrix;
use crate::radix::{self, MAX_RADIX, MAX_WORD_SIZE, MIN_RADIX, MIN_WORD_SIZE};
use crate::random;
use crate::value::{self, AngleMode, Mode, NOT_FOR_MOD, Rounding, Value};
use crate::vector;
use num_bigint::BigInt;
use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{BTreeMap, VecDeque};

/// The largest `n` of `n d f`, as the largest precision.
const MAX_FIX_DIGITS: i32 = 1000;

/// What the prompt's message slot is showing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Empty,
    Note(String),
    Error(CalcError),
    UnknownKey,
}

/// `V M` and `V R`: how the next operation treats a vector. The key map
/// sets it before the command and clears it after.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VectorMode {
    /// Element by element, even for `*`, `/`, `^`, `A`, `I Q`, `f A`, `&`.
    Map,
    /// Fold a binary operation over the elements of the top vector.
    Reduce,
    /// `V U`: as `Reduce`, keeping every partial result.
    Accumulate,
}

const REDUCE_NEEDS_BINARY: CalcError = CalcError::Domain("V R needs a binary operation");
const REDUCE_NEEDS_VECTOR: CalcError = CalcError::Domain("V R needs a vector");
const REDUCE_EMPTY: CalcError = CalcError::Domain("V R of an empty vector");
const ACCUM_NEEDS_BINARY: CalcError = CalcError::Domain("V U needs a binary operation");
const ACCUM_NEEDS_VECTOR: CalcError = CalcError::Domain("V U needs a vector");
const ACCUM_EMPTY: CalcError = CalcError::Domain("V U of an empty vector");

const UNDO_CAP: usize = 100;
pub(crate) const MAX_VAR_LEN: usize = 32;
/// Trail entries kept. The oldest is dropped first.
pub(crate) const TRAIL_CAP: usize = 1000;
/// Digits the trail may hold, in bytes. A run of million-digit results
/// drops the oldest entries before the count cap would.
pub(crate) const TRAIL_BYTES: usize = 64 << 20;

/// One value on the trail. `label` is the command that made it, such as
/// `*` or `k f`, and is empty for a typed number.
#[derive(Clone, Debug)]
pub struct TrailEntry {
    pub label: String,
    pub value: Value,
}

#[derive(Clone, Debug)]
struct Snapshot {
    stack: Vec<Value>,
    vars: BTreeMap<String, Value>,
}

/// What `@` does with the level it pops.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StackAt {
    Roll,
    RollDown,
    Pick,
}

#[derive(Clone, Debug)]
pub struct Engine {
    stack: Vec<Value>,
    vars: BTreeMap<String, Value>,
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
    mode: Mode,
    status: Status,
    trail: VecDeque<TrailEntry>,
    /// Sum of `held_bytes` over the trail.
    trail_bytes: usize,
    /// Label for the next trail entries. The key map sets it per command.
    label: String,
    /// `V M` or `V R` for the command now running.
    vector_mode: Option<VectorMode>,
    /// The last limit `k r` or `k h` used. `k a` draws from it again.
    random_limit: Option<Value>,
    /// What `V R` of an empty vector gives for the operation now running:
    /// `0` for `+` and `-`, `1` for `*`, as in Calc. Other operations have none.
    reduce_identity: Option<i64>,
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

impl Engine {
    pub fn new() -> Self {
        Self {
            stack: Vec::new(),
            vars: BTreeMap::new(),
            undo: Vec::new(),
            redo: Vec::new(),
            mode: Mode::default(),
            status: Status::Empty,
            trail: VecDeque::new(),
            trail_bytes: 0,
            label: String::new(),
            vector_mode: None,
            random_limit: None,
            reduce_identity: None,
        }
    }

    pub fn mode(&self) -> &Mode {
        &self.mode
    }

    pub fn status(&self) -> &Status {
        &self.status
    }

    /// Text for the prompt. An error uses [`CalcError`]'s display.
    pub fn message(&self) -> Cow<'_, str> {
        match &self.status {
            Status::Empty => Cow::Borrowed(""),
            Status::Note(text) => Cow::Borrowed(text.as_str()),
            Status::Error(err) => Cow::Owned(err.to_string()),
            Status::UnknownKey => Cow::Borrowed("unknown key"),
        }
    }

    pub fn is_error(&self) -> bool {
        matches!(self.status, Status::Error(_))
    }

    pub fn stack(&self) -> &[Value] {
        &self.stack
    }

    pub fn top(&self) -> Option<&Value> {
        self.stack.last()
    }

    /// Oldest first. The last line is the top of the stack.
    pub fn stack_lines(&self) -> Vec<String> {
        self.stack
            .iter()
            .map(|value| radix::format_value(value, &self.mode))
            .collect()
    }

    pub fn clear_message(&mut self) {
        self.status = Status::Empty;
    }

    pub fn show(&mut self, msg: impl Into<String>) {
        self.note(msg);
    }

    pub fn unknown_key(&mut self) {
        self.status = Status::UnknownKey;
    }

    pub fn fail(&mut self, err: CalcError) {
        self.status = Status::Error(err);
    }

    fn note(&mut self, msg: impl Into<String>) {
        self.status = Status::Note(msg.into());
    }

    pub fn push(&mut self, value: Value) {
        self.checkpoint();
        self.record(&value);
        self.stack.push(value);
        self.clear_message();
    }

    /// Label the trail entries of the next command. An empty label is a
    /// typed number.
    pub fn set_label(&mut self, label: impl Into<String>) {
        self.label = label.into();
    }

    /// `V M` or `V R` for the next command. The key map clears it after.
    pub fn set_vector_mode(&mut self, mode: Option<VectorMode>) {
        self.vector_mode = mode;
    }

    fn mapping(&self) -> bool {
        self.vector_mode == Some(VectorMode::Map)
    }

    /// Oldest first.
    pub fn trail(&self) -> &VecDeque<TrailEntry> {
        &self.trail
    }

    /// Push a trail value again. It is not recorded a second time.
    pub fn yank(&mut self, index: usize) {
        let Some(value) = self.trail.get(index).map(|entry| entry.value.clone()) else {
            self.fail(CalcError::Domain("no trail entry"));
            return;
        };
        self.checkpoint();
        self.stack.push(value);
        self.clear_message();
    }

    fn record(&mut self, value: &Value) {
        let bytes = value.held_bytes();
        while !self.trail.is_empty()
            && (self.trail.len() >= TRAIL_CAP
                || self.trail_bytes.saturating_add(bytes) > TRAIL_BYTES)
        {
            if let Some(old) = self.trail.pop_front() {
                self.trail_bytes = self.trail_bytes.saturating_sub(old.value.held_bytes());
            }
        }
        self.trail_bytes = self.trail_bytes.saturating_add(bytes);
        self.trail.push_back(TrailEntry {
            label: self.label.clone(),
            value: value.clone(),
        });
    }

    pub fn dup(&mut self) {
        let Some(top) = self.stack.last().cloned() else {
            self.fail(CalcError::StackUnderflow);
            return;
        };
        self.checkpoint();
        self.stack.push(top);
        self.clear_message();
    }

    pub fn pop(&mut self) {
        if self.stack.is_empty() {
            self.fail(CalcError::StackUnderflow);
            return;
        }
        self.checkpoint();
        self.stack.pop();
        self.succeed();
    }

    /// `C-l`: drop the whole stack, as Calc's `C-u 0 DEL`. One undo brings
    /// it back. The variables stay.
    pub fn clear_stack(&mut self) {
        if self.stack.is_empty() {
            self.show("the stack is empty");
            return;
        }
        self.checkpoint();
        self.stack.clear();
        self.succeed();
    }

    pub fn swap(&mut self) {
        let n = self.stack.len();
        if n < 2 {
            self.fail(CalcError::StackUnderflow);
            return;
        }
        self.checkpoint();
        self.stack.swap(n - 1, n - 2);
        self.succeed();
    }

    /// Rotate the top three upward: level 3 becomes the top, and the old top
    /// two each drop one level. This is Calc's `M-TAB` (`calc-roll-up`).
    pub fn roll_up(&mut self) {
        let n = self.stack.len();
        if n < 3 {
            self.fail(CalcError::StackUnderflow);
            return;
        }
        self.checkpoint();
        let buried = self.stack.remove(n - 3);
        self.stack.push(buried);
        self.succeed();
    }

    pub fn undo(&mut self) {
        let Some(prev) = self.undo.pop() else {
            self.show("nothing to undo");
            return;
        };
        self.redo.push(self.snapshot());
        self.restore(prev);
        if self.redo.len() > UNDO_CAP {
            self.redo.remove(0);
        }
        self.clear_message();
    }

    pub fn redo(&mut self) {
        let Some(next) = self.redo.pop() else {
            self.show("nothing to redo");
            return;
        };
        self.undo.push(self.snapshot());
        self.restore(next);
        if self.undo.len() > UNDO_CAP {
            self.undo.remove(0);
        }
        self.clear_message();
    }

    /// Copy the top of the stack into `name`. `pop` removes it afterwards.
    /// A digit variable is stored under `q0`–`q9` by the key map.
    pub fn store(&mut self, name: &str, pop: bool) {
        if !valid_var(name) {
            self.fail(CalcError::Domain("bad variable name"));
            return;
        }
        let Some(value) = self.stack.last().cloned() else {
            self.fail(CalcError::StackUnderflow);
            return;
        };
        self.checkpoint();
        if pop {
            self.stack.pop();
        }
        self.vars.insert(name.to_string(), value);
        self.show(format!("stored {name}"));
    }

    /// Push the stored value. A missing variable is an error.
    pub fn recall(&mut self, name: &str) {
        if !valid_var(name) {
            self.fail(CalcError::Domain("bad variable name"));
            return;
        }
        let Some(value) = self.vars.get(name).cloned() else {
            self.fail(CalcError::Domain("void variable"));
            return;
        };
        self.checkpoint();
        self.label = format!("rcl {name}");
        self.record(&value);
        self.stack.push(value);
        self.show(format!("recalled {name}"));
    }

    /// Drop a stored value. Recalling it afterwards is an error.
    pub fn unstore(&mut self, name: &str) {
        if !valid_var(name) {
            self.fail(CalcError::Domain("bad variable name"));
            return;
        }
        if !self.vars.contains_key(name) {
            self.fail(CalcError::Domain("void variable"));
            return;
        }
        self.checkpoint();
        self.vars.remove(name);
        self.show(format!("unstored {name}"));
    }

    pub fn has_variable(&self, name: &str) -> bool {
        self.vars.contains_key(name)
    }

    pub fn variable_count(&self) -> usize {
        self.vars.len()
    }

    /// Stored names in alphabetical order, with values in the current radix.
    pub fn variable_lines(&self) -> Vec<(String, String)> {
        self.vars
            .iter()
            .map(|(name, value)| (name.clone(), radix::format_value(value, &self.mode)))
            .collect()
    }

    pub fn add(&mut self) {
        self.reduce_identity = Some(0);
        self.binop_mod(value::add);
        self.reduce_identity = None;
    }

    pub fn sub(&mut self) {
        self.reduce_identity = Some(0);
        self.binop_mod(value::sub);
        self.reduce_identity = None;
    }

    /// Two vectors give the dot product, and matrices the matrix product.
    /// `V M *` multiplies element by element.
    pub fn mul(&mut self) {
        self.reduce_identity = Some(1);
        self.mul_inner();
        self.reduce_identity = None;
    }

    fn mul_inner(&mut self) {
        if self.mapping() {
            self.binop_mod(value::mul);
        } else {
            self.binop_whole(vector::mul);
        }
    }

    pub fn div(&mut self) {
        if self.mapping() {
            self.binop_mod(value::div);
        } else {
            self.binop_whole(vector::div);
        }
    }

    pub fn div_fraction(&mut self) {
        self.binop(value::div_fraction);
    }

    pub fn idiv(&mut self) {
        self.binop(value::idiv);
    }

    pub fn modulo(&mut self) {
        self.binop(value::modulo);
    }

    /// `H \`: `[a \ b, a % b]`, as PARI/GP's `divrem`.
    pub fn divrem(&mut self) {
        self.binop(|a, b, mode| {
            Ok(Value::Vector(vec![
                value::idiv(a, b, mode)?,
                value::modulo(a, b, mode)?,
            ]))
        });
    }

    /// `b a`, `b o`, `b x`, `b d`: bitwise logic, clipped to the word size.
    pub(crate) fn bit_logic(&mut self, op: bits::Logic) {
        self.binop(|a, b, mode| bits::logic(op, a, b, mode.word_size));
    }

    /// `b n`: the bits of the word flipped.
    pub(crate) fn bit_not(&mut self) {
        self.unary(|a, mode| bits::not(a, mode.word_size));
    }

    /// `b c`: the top clipped to the word size.
    pub(crate) fn bit_clip(&mut self) {
        self.unary(|a, mode| bits::clip_value(a, mode.word_size));
    }

    /// `b l`, `b r`, `b L`, `b R`, `b t` by one place, or with `H` by the
    /// count on top.
    pub(crate) fn bit_shift(&mut self, op: bits::Shift, counted: bool) {
        if counted {
            self.binop(|a, n, mode| bits::shift(op, a, n, mode.word_size));
        } else {
            let one = Value::from_int(1);
            self.unary(|a, mode| bits::shift(op, a, &one, mode.word_size));
        }
    }

    pub fn gcd(&mut self) {
        self.binop(comb::gcd);
    }

    pub fn lcm(&mut self) {
        self.binop(comb::lcm);
    }

    /// Inverse of the second value modulo the top. `3 7 k i` leaves `5`.
    pub fn mod_inverse(&mut self) {
        self.binop(comb::mod_inverse);
    }

    /// `k R`. Two modulo forms become one: `1M5 2M7 k R` is `16 mod 35`.
    pub fn chinese(&mut self) {
        self.binop_mod(comb::chinese);
    }

    /// `k c`. The count is on top.
    pub fn choose(&mut self) {
        self.binop(comb::choose);
    }

    /// `H k c`. The count is on top.
    pub fn perm(&mut self) {
        self.binop(comb::perm);
    }

    /// `k s`. Stirling number of the first kind. `m` is on top.
    pub fn stirling_first(&mut self) {
        self.binop(comb::stirling_first);
    }

    /// `H k s`. Stirling number of the second kind. `m` is on top.
    pub fn stirling_second(&mut self) {
        self.binop(comb::stirling_second);
    }

    /// `k E`. `y` is on top and `x` is under it. The result is `[g, a, b]`
    /// with `a*x + b*y = g`, as Calc's `egcd`: `35 15 k E` is `[5, 1, -2]`.
    pub fn egcd(&mut self) {
        self.binop(|x, y, _| {
            let (a, b, g) = comb::extended_gcd(x, y)?;
            Ok(Value::Vector([g, a, b].map(Value::from_int).to_vec()))
        });
    }

    /// `k r`. A random number below the limit on top, as Calc's `random`:
    /// an integer of `[0, m)`, a float of `[0, x)`, a normal sample for `0`,
    /// or an element of a vector.
    pub fn random(&mut self) {
        let limit = self.top().cloned();
        self.unary_whole(random::random);
        if !self.is_error() {
            self.random_limit = limit;
        }
    }

    /// `k a`. Another random number from the last limit, pushed. Before any
    /// `k r` the limit is `1.`, as in Calc.
    pub fn random_again(&mut self) {
        let limit = self.random_limit.clone().unwrap_or_else(|| {
            Value::real(crate::value::Real::Float(crate::float::DecFloat::one(
                self.mode.prec,
            )))
        });
        match random::random(&limit, &self.mode) {
            Ok(value) => {
                self.checkpoint();
                self.record(&value);
                self.stack.push(value);
                self.succeed();
            }
            Err(err) => self.fail(err),
        }
    }

    /// `k h`. The count on top, the limit under it: that many values of
    /// the limit without repeats, in random order, as Calc's `shuffle`.
    /// `10 10 k h` is a random order of `0` to `9`.
    pub fn shuffle(&mut self) {
        let n = self.stack.len();
        let limit = (n >= 2).then(|| self.stack[n - 2].clone());
        self.binop_whole(random::shuffle);
        if !self.is_error() {
            self.random_limit = limit;
        }
    }

    pub fn factorial(&mut self) {
        self.unary(comb::factorial);
    }

    /// `k p`. Replace the top integer with `1` if it is prime and `0` if not,
    /// as Calc's `prime` function. The message says `prime`, `not prime`, or
    /// `probably prime`. A vector is tested element by element.
    pub fn prime_test(&mut self) {
        let unproven = Cell::new(false);
        let vector = matches!(self.top(), Some(Value::Vector(_)));
        let verdict = Cell::new("");
        self.unary(|v, _| {
            let (prime, proven) = comb::prime_test(v)?;
            if prime && !proven {
                unproven.set(true);
            }
            verdict.set(match (prime, proven) {
                (false, _) => "not prime",
                (true, true) => "prime",
                (true, false) => "probably prime",
            });
            Ok(Value::from_int(u8::from(prime)))
        });
        if self.is_error() {
            return;
        }
        if !vector {
            self.show(verdict.get());
        } else if unproven.get() {
            self.show("some are only probably prime");
        }
    }

    /// `k t`. Euler's totient of the top integer.
    pub fn totient(&mut self) {
        self.unary(|v, _| comb::totient(v));
    }

    /// `k n`. The next prime above the top.
    pub fn next_prime(&mut self) {
        self.prime_search(comb::next_prime);
    }

    /// `I k n`. The previous prime below the top.
    pub fn prev_prime(&mut self) {
        self.prime_search(comb::prev_prime);
    }

    /// `H k n`. The nth prime.
    pub fn nth_prime(&mut self) {
        self.unary(|v, _| comb::nth_prime(v));
    }

    /// Replace the top with a prime found from it. An unproven prime still
    /// replaces the top, with the message `probably prime`.
    fn prime_search(&mut self, op: fn(&Value) -> Result<(BigInt, bool), CalcError>) {
        let unproven = Cell::new(false);
        self.unary(|v, _| {
            let (prime, proven) = op(v)?;
            if !proven {
                unproven.set(true);
            }
            Ok(Value::from_int(prime))
        });
        if !self.is_error() && unproven.get() {
            self.show("probably prime");
        }
    }

    /// `k f`. Replace the top integer with the vector of its prime factors,
    /// smallest first, as Calc's `prfac`: `2023` becomes `[7, 17, 17]`. A
    /// vector of integers gives a vector of factor lists.
    pub fn prime_factors(&mut self) {
        let incomplete = Cell::new(false);
        self.unary(|v, _| {
            let (factors, complete) = comb::prime_factors(v)?;
            if !complete {
                incomplete.set(true);
            }
            Ok(Value::Vector(
                factors.into_iter().map(Value::from_int).collect(),
            ))
        });
        if !self.is_error() && incomplete.get() {
            self.show("may not be fully factored");
        }
    }

    /// `n @`: level `n` to the top, the levels above it shifting down
    /// (RPL `ROLL`, Calc's `C-u n M-TAB`). `0 @` reverses the stack, as
    /// Calc's prefix 0.
    pub fn roll_from(&mut self) {
        self.stack_at(StackAt::Roll);
    }

    /// `n I @`: the top down to level `n` (RPL `ROLLD`, Calc's `C-u n TAB`).
    /// It undoes `n @`.
    pub fn roll_to(&mut self) {
        self.stack_at(StackAt::RollDown);
    }

    /// `n H @`: a copy of level `n` to the top (RPL `PICK`, Calc's
    /// `C-u n C-j`).
    pub fn pick(&mut self) {
        self.stack_at(StackAt::Pick);
    }

    /// Pop the level `n` on top, as `v p` pops its count, then act on the
    /// stack under it. A level past the bottom, however large, is too few
    /// arguments, and the stack stays, count included.
    fn stack_at(&mut self, how: StackAt) {
        let Some(top) = self.stack.last() else {
            self.fail(CalcError::StackUnderflow);
            return;
        };
        let Some(level) = value::exact_int(top).filter(|n| n.sign() != num_bigint::Sign::Minus)
        else {
            self.fail(CalcError::Domain("@ needs a level"));
            return;
        };
        let len = self.stack.len() - 1;
        // A level too large for `usize` is past the bottom too.
        let n = usize::try_from(level).unwrap_or(usize::MAX);
        if n == 0 && how == StackAt::Pick {
            self.fail(CalcError::Domain("@ needs a level"));
            return;
        }
        if n > len {
            self.fail(CalcError::StackUnderflow);
            return;
        }
        self.checkpoint();
        self.stack.pop();
        if n == 0 {
            self.stack.reverse();
        } else {
            let at = len - n;
            match how {
                StackAt::Roll => {
                    let value = self.stack.remove(at);
                    self.stack.push(value);
                }
                StackAt::RollDown => {
                    let value = self.stack.pop().expect("level 1");
                    self.stack.insert(at, value);
                }
                StackAt::Pick => self.stack.push(self.stack[at].clone()),
            }
        }
        self.succeed();
    }

    /// `v p`. Pop a count, then pack that many values into one vector, the
    /// deepest first. `1 2 3 3 v p` is `[1, 2, 3]`.
    /// `V S`, as Calc's `sort`.
    pub fn sort(&mut self) {
        self.unary_whole(vector::sort);
    }

    /// `I V S`, as Calc's `rsort`.
    pub fn rsort(&mut self) {
        self.unary_whole(vector::rsort);
    }

    /// `V +`, as Calc's `rdup`: sorted, each value once.
    pub fn rdup(&mut self) {
        self.unary_whole(vector::rdup);
    }

    /// `V G` and `I V G`, as Calc's `grade` and `rgrade`.
    pub fn grade(&mut self, reverse: bool) {
        self.unary_whole(|v, _| vector::grade(v, reverse));
    }

    /// `V H`: vector under the count, as Calc's `histogram` with a count.
    pub fn histogram(&mut self) {
        self.vector_mode = None;
        self.binop_whole(vector::histogram);
    }

    /// `v b`: value under the count, as Calc's `cvec`.
    pub fn build(&mut self) {
        self.vector_mode = None;
        self.binop_whole(vector::build);
    }

    /// `v r`: vector under the position, as Calc's `mrow`.
    pub fn element(&mut self) {
        self.vector_mode = None;
        self.binop_whole(vector::element);
    }

    /// `v f`: vector under the value, as Calc's `find`. `V M` and `V R` are
    /// ignored, as for `v p`.
    pub fn find(&mut self) {
        self.vector_mode = None;
        self.binop_whole(vector::find);
    }

    /// `H v f`: the positions of every match, as a vector.
    pub fn find_all(&mut self) {
        self.vector_mode = None;
        self.binop_whole(vector::find_all);
    }

    pub fn pack(&mut self) {
        let Some(top) = self.stack.last() else {
            self.fail(CalcError::StackUnderflow);
            return;
        };
        let Some(n) = value::exact_int(top).and_then(|n| usize::try_from(n).ok()) else {
            self.fail(CalcError::Domain("pack needs a count"));
            return;
        };
        let len = self.stack.len();
        if n > len - 1 {
            self.fail(CalcError::StackUnderflow);
            return;
        }
        let deepest = self.stack[len - 1 - n..len - 1]
            .iter()
            .map(Value::depth)
            .max()
            .unwrap_or(0);
        if deepest >= vector::MAX_DEPTH {
            self.fail(vector::TOO_DEEP);
            return;
        }
        self.checkpoint();
        self.stack.pop();
        let items = self.stack.split_off(len - 1 - n);
        let packed = Value::Vector(items);
        self.record(&packed);
        self.stack.push(packed);
        self.succeed();
    }

    /// `v u`. Replace the top vector with its elements, the last on top.
    pub fn unpack(&mut self) {
        let Some(top) = self.stack.last() else {
            self.fail(CalcError::StackUnderflow);
            return;
        };
        let Value::Vector(items) = top.clone() else {
            self.fail(CalcError::Domain("unpack needs a vector"));
            return;
        };
        self.checkpoint();
        self.stack.pop();
        self.stack.extend(items);
        self.succeed();
    }

    /// `v x`. Replace a count `n` with `[1, 2, ..., n]`, as Calc's `index`.
    /// It does not map over a vector: `[n, m] v x` would build up to
    /// `MAX_INDEX` elements per element and get round the cap.
    pub fn index(&mut self) {
        self.unary_whole(|v, _| {
            let n = value::exact_int(v)
                .and_then(|n| usize::try_from(n).ok())
                .ok_or(CalcError::Domain("index needs a nonnegative integer"))?;
            if n > vector::MAX_INDEX {
                return Err(CalcError::Overflow);
            }
            Ok(Value::Vector((1..=n).map(Value::from_int).collect()))
        });
    }

    /// `v t`. Transpose the matrix on top. A flat vector becomes a column.
    pub fn transpose(&mut self) {
        self.unary_whole(|v, _| matrix::transpose(v));
    }

    /// `V J`. Transpose and conjugate every element.
    pub fn conj_transpose(&mut self) {
        self.unary_whole(|v, _| {
            vector::map1(&matrix::transpose(v)?, &|x| {
                if x.is_mod() {
                    Err(NOT_FOR_MOD)
                } else {
                    Ok(value::conj(x))
                }
            })
        });
    }

    /// `V D`. Replace the square matrix on top with its determinant.
    pub fn determinant(&mut self) {
        self.unary_whole(matrix::det);
    }

    /// `V T`. Replace the square matrix on top with the sum of its diagonal.
    pub fn trace(&mut self) {
        self.unary_whole(matrix::trace);
    }

    /// `v i`. Replace a count `n` with the identity matrix of that order.
    pub fn identity(&mut self) {
        self.unary_whole(|v, _| matrix::identity(v));
    }

    /// `V C`. The cross product of two vectors of three numbers.
    pub fn cross(&mut self) {
        self.binop_whole(matrix::cross);
    }

    /// `v l`. Replace the top vector with its number of elements.
    pub fn length(&mut self) {
        self.unary_whole(|v, _| match v {
            Value::Vector(items) => Ok(Value::from_int(items.len())),
            _ => Err(CalcError::Domain("length needs a vector")),
        });
    }

    pub fn power(&mut self) {
        if self.mapping() {
            self.binop_mod(value::pow);
        } else {
            self.binop_whole(vector::pow);
        }
    }

    /// Degree on top. An integer degree uses an exact root when there is one.
    pub fn nth_root(&mut self) {
        self.binop(|base, degree, mode| match value::exact_int(degree) {
            Some(n) => value::nth_root(base, &n, mode),
            None => {
                let inv = value::recip(degree, mode)?;
                value::pow(base, &inv, mode)
            }
        });
    }

    pub fn sqrt(&mut self) {
        self.unary(value::sqrt);
    }

    pub fn square(&mut self) {
        if self.mapping() {
            self.unary_mod(value::square);
        } else {
            self.unary_whole(vector::square);
        }
    }

    pub fn negate(&mut self) {
        self.unary_mod(|v, _| Ok(value::neg(v)));
    }

    pub fn reciprocal(&mut self) {
        if self.mapping() {
            self.unary_mod(value::recip);
        } else {
            self.unary_whole(vector::recip);
        }
    }

    /// A vector gives its length, as Calc's `abs`: `[3, 4]` is `5`.
    pub fn abs(&mut self) {
        if self.mapping() {
            self.unary(value::abs);
        } else {
            self.unary_whole(vector::abs);
        }
    }

    pub fn floor(&mut self) {
        self.rounding(Rounding::Floor, false);
    }

    pub fn ceil(&mut self) {
        self.rounding(Rounding::Ceil, false);
    }

    pub fn round(&mut self) {
        self.rounding(Rounding::Round, false);
    }

    pub fn trunc(&mut self) {
        self.rounding(Rounding::Trunc, false);
    }

    pub fn ffloor(&mut self) {
        self.rounding(Rounding::Floor, true);
    }

    pub fn fceil(&mut self) {
        self.rounding(Rounding::Ceil, true);
    }

    pub fn fround(&mut self) {
        self.rounding(Rounding::Round, true);
    }

    pub fn ftrunc(&mut self) {
        self.rounding(Rounding::Trunc, true);
    }

    /// `F`, `R`, and their `I` and `H` forms.
    fn rounding(&mut self, how: Rounding, float: bool) {
        self.unary(move |v: &Value, mode: &Mode| value::round_to_integer(v, how, float, mode));
    }

    pub fn sin(&mut self) {
        self.unary(value::sin);
    }

    pub fn asin(&mut self) {
        self.unary(value::asin);
    }

    pub fn sinh(&mut self) {
        self.unary(value::sinh);
    }

    pub fn asinh(&mut self) {
        self.unary(value::asinh);
    }

    pub fn cos(&mut self) {
        self.unary(value::cos);
    }

    pub fn acos(&mut self) {
        self.unary(value::acos);
    }

    pub fn cosh(&mut self) {
        self.unary(value::cosh);
    }

    pub fn acosh(&mut self) {
        self.unary(value::acosh);
    }

    pub fn tan(&mut self) {
        self.unary(value::tan);
    }

    pub fn atan(&mut self) {
        self.unary(value::atan);
    }

    pub fn tanh(&mut self) {
        self.unary(value::tanh);
    }

    pub fn atanh(&mut self) {
        self.unary(value::atanh);
    }

    pub fn exp(&mut self) {
        self.unary(value::exp_value);
    }

    pub fn ln(&mut self) {
        self.unary(value::ln);
    }

    pub fn exp10(&mut self) {
        self.unary(value::exp10);
    }

    pub fn log10(&mut self) {
        self.unary(value::log10);
    }

    /// Base on top.
    pub fn log(&mut self) {
        self.binop(value::log);
    }

    /// Base on top, raised to the buried power.
    pub fn antilog(&mut self) {
        self.binop(|exponent, base, mode| value::pow(base, exponent, mode));
    }

    pub fn atan2(&mut self) {
        self.binop(value::atan2);
    }

    pub fn hypot(&mut self) {
        self.binop(value::hypot);
    }

    pub fn isqrt(&mut self) {
        self.unary(value::isqrt);
    }

    pub fn abssqr(&mut self) {
        if self.mapping() {
            self.unary(value::abssqr);
        } else {
            self.unary_whole(vector::abssqr);
        }
    }

    pub fn sign(&mut self) {
        self.unary(value::sign);
    }

    pub fn ilog(&mut self) {
        self.binop(value::ilog);
    }

    pub fn expm1(&mut self) {
        self.unary(value::expm1);
    }

    pub fn lnp1(&mut self) {
        self.unary(value::lnp1);
    }

    pub fn conj(&mut self) {
        self.unary(|v, _| Ok(value::conj(v)));
    }

    pub fn arg(&mut self) {
        self.unary(value::arg);
    }

    pub fn push_pi(&mut self) {
        let value = value::pi(&self.mode);
        self.push(value);
    }

    pub fn push_e(&mut self) {
        let value = value::e_const(&self.mode);
        self.push(value);
    }

    pub fn to_float(&mut self) {
        self.unary(value::to_float);
    }

    pub fn to_fraction(&mut self) {
        self.unary(value::to_fraction);
    }

    /// Pop the integer on top for a mode setting, as `p`, `d r`, and `b w`
    /// do. A value that is not an integer, or that `ok` rejects, stays on
    /// the stack with an error. Undo puts the number back and leaves the
    /// mode, because a mode change is not saved.
    fn take_mode_int<T>(
        &mut self,
        needs: &'static str,
        bad: CalcError,
        ok: impl Fn(&T) -> bool,
    ) -> Option<T>
    where
        T: for<'a> TryFrom<&'a BigInt>,
    {
        let Some(top) = self.stack.last() else {
            self.fail(CalcError::StackUnderflow);
            return None;
        };
        let Some(n) = value::exact_int(top) else {
            self.fail(CalcError::Domain(needs));
            return None;
        };
        match T::try_from(&n) {
            Ok(v) if ok(&v) => {
                self.checkpoint();
                self.stack.pop();
                Some(v)
            }
            _ => {
                self.fail(bad);
                None
            }
        }
    }

    /// `p`: pop the working precision.
    pub fn take_precision(&mut self) {
        let range = MIN_PRECISION..=MAX_PRECISION;
        if let Some(prec) =
            self.take_mode_int("precision needs an integer", CalcError::BadPrecision, |p| {
                range.contains(p)
            })
        {
            self.set_precision(prec);
        }
    }

    pub fn set_precision(&mut self, prec: u32) {
        if !(MIN_PRECISION..=MAX_PRECISION).contains(&prec) {
            self.fail(CalcError::BadPrecision);
            return;
        }
        self.mode.prec = prec;
        self.note(format!("precision {prec}"));
    }

    pub fn set_degrees(&mut self) {
        self.mode.angle = AngleMode::Degrees;
        self.note("degrees");
    }

    pub fn set_radians(&mut self) {
        self.mode.angle = AngleMode::Radians;
        self.note("radians");
    }

    pub fn toggle_fraction(&mut self) {
        self.mode.fraction = !self.mode.fraction;
        self.note(if self.mode.fraction {
            "fraction mode"
        } else {
            "float mode"
        });
    }

    /// `d r`: pop the radix, as `p` pops the precision. `twos` is `O d r`.
    pub fn take_radix(&mut self, twos: bool) {
        let range = MIN_RADIX..=MAX_RADIX;
        if let Some(radix) =
            self.take_mode_int("radix needs an integer", CalcError::BadRadix, |r| {
                range.contains(r)
            })
        {
            self.set_radix(radix, twos);
        }
    }

    /// `twos` is Calc's `O` prefix: two's complement for the radix being set.
    pub fn set_radix(&mut self, radix: u32, twos: bool) {
        if !(MIN_RADIX..=MAX_RADIX).contains(&radix) {
            self.fail(CalcError::BadRadix);
            return;
        }
        self.mode.radix = radix;
        self.mode.twos_complement = twos;
        let name = match radix {
            2 => "binary",
            8 => "octal",
            10 => "decimal",
            16 => "hexadecimal",
            other => {
                self.note_mode(format!("radix {other}"), twos);
                return;
            }
        };
        self.note_mode(name.to_string(), twos);
    }

    pub fn toggle_leading_zeros(&mut self) {
        self.mode.leading_zeros = !self.mode.leading_zeros;
        self.note(if self.mode.leading_zeros {
            "leading zeros"
        } else {
            "no leading zeros"
        });
    }

    /// `d f`: pop the digits after the point, as `p` pops the precision.
    /// A negative count always writes that many places, as in Calc.
    pub fn take_fix(&mut self) {
        let range = -MAX_FIX_DIGITS..=MAX_FIX_DIGITS;
        if let Some(figs) = self.take_mode_int(
            "fix needs an integer",
            CalcError::Domain("fix digits must be from -1000 to 1000"),
            |n| range.contains(n),
        ) {
            self.mode.fix = Some(figs);
            self.note(format!("fix {figs}"));
        }
    }

    /// `d n`: Calc's normal float format again.
    pub fn set_normal(&mut self) {
        self.mode.fix = None;
        self.note("normal notation");
    }

    /// `d g`. Integer digits are clumped; the fractional part stays plain.
    pub fn toggle_group_digits(&mut self) {
        self.mode.group_digits = !self.mode.group_digits;
        self.note(if self.mode.group_digits {
            "grouping"
        } else {
            "no grouping"
        });
    }

    /// `b w`: pop the word size, as `p` pops the precision.
    pub fn take_word_size(&mut self) {
        let range = MIN_WORD_SIZE..=MAX_WORD_SIZE;
        if let Some(size) =
            self.take_mode_int("word size needs an integer", CalcError::BadWordSize, |w| {
                range.contains(w)
            })
        {
            self.set_word_size(size);
        }
    }

    fn set_word_size(&mut self, size: i64) {
        if !(MIN_WORD_SIZE..=MAX_WORD_SIZE).contains(&size) {
            self.fail(CalcError::BadWordSize);
            return;
        }
        self.mode.word_size = size;
        self.note(format!("word size {size}"));
    }

    fn note_mode(&mut self, name: String, twos: bool) {
        self.note(if twos {
            format!("{name}, two's complement")
        } else {
            name
        });
    }

    fn succeed(&mut self) {
        self.clear_message();
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            stack: self.stack.clone(),
            vars: self.vars.clone(),
        }
    }

    fn restore(&mut self, snap: Snapshot) {
        self.stack = snap.stack;
        self.vars = snap.vars;
    }

    fn checkpoint(&mut self) {
        self.undo.push(self.snapshot());
        if self.undo.len() > UNDO_CAP {
            self.undo.remove(0);
        }
        self.redo.clear();
    }

    /// A one-argument operation on each element. A modulo form is an error.
    fn unary(&mut self, op: impl Fn(&Value, &Mode) -> Result<Value, CalcError>) {
        self.unary_leaf(false, op);
    }

    /// [`Self::unary`] for an operation that takes a modulo form.
    fn unary_mod(&mut self, op: impl Fn(&Value, &Mode) -> Result<Value, CalcError>) {
        self.unary_leaf(true, op);
    }

    fn unary_leaf(
        &mut self,
        allow_mod: bool,
        op: impl Fn(&Value, &Mode) -> Result<Value, CalcError>,
    ) {
        self.unary_whole(|v, mode| {
            vector::map1(v, &|x| {
                if !allow_mod && x.is_mod() {
                    Err(NOT_FOR_MOD)
                } else {
                    op(x, mode)
                }
            })
        });
    }

    /// Replace the top with `op` of it. `op` sees a vector whole.
    fn unary_whole(&mut self, op: impl Fn(&Value, &Mode) -> Result<Value, CalcError>) {
        match self.vector_mode {
            Some(VectorMode::Reduce) => return self.fail(REDUCE_NEEDS_BINARY),
            Some(VectorMode::Accumulate) => return self.fail(ACCUM_NEEDS_BINARY),
            _ => {}
        }
        let result = if let Some(top) = self.stack.last() {
            op(top, &self.mode).and_then(value::in_range)
        } else {
            self.fail(CalcError::StackUnderflow);
            return;
        };
        match result {
            Ok(value) => {
                self.checkpoint();
                self.stack.pop();
                self.record(&value);
                self.stack.push(value);
                self.succeed();
            }
            Err(err) => self.fail(err),
        }
    }

    /// A two-argument operation, element by element through vectors. A
    /// modulo form is an error.
    fn binop(&mut self, op: impl Fn(&Value, &Value, &Mode) -> Result<Value, CalcError>) {
        self.binop_leaf(false, op);
    }

    /// [`Self::binop`] for an operation that takes a modulo form.
    fn binop_mod(&mut self, op: impl Fn(&Value, &Value, &Mode) -> Result<Value, CalcError>) {
        self.binop_leaf(true, op);
    }

    fn binop_leaf(
        &mut self,
        allow_mod: bool,
        op: impl Fn(&Value, &Value, &Mode) -> Result<Value, CalcError>,
    ) {
        self.binop_whole(|a, b, mode| {
            vector::map2(a, b, &|x, y| {
                if !allow_mod && (x.is_mod() || y.is_mod()) {
                    Err(NOT_FOR_MOD)
                } else {
                    op(x, y, mode)
                }
            })
        });
    }

    /// Replace the top two with `op` of them, the deeper one first. `op`
    /// sees a vector whole. Under `V R` it folds over the top vector instead.
    fn binop_whole(&mut self, op: impl Fn(&Value, &Value, &Mode) -> Result<Value, CalcError>) {
        match self.vector_mode {
            Some(VectorMode::Reduce) => return self.reduce(op),
            Some(VectorMode::Accumulate) => return self.accumulate(op),
            _ => {}
        }
        let result = if self.stack.len() >= 2 {
            let n = self.stack.len();
            op(&self.stack[n - 2], &self.stack[n - 1], &self.mode).and_then(value::in_range)
        } else {
            self.fail(CalcError::StackUnderflow);
            return;
        };
        match result {
            Ok(value) => {
                self.checkpoint();
                self.stack.pop();
                self.stack.pop();
                self.record(&value);
                self.stack.push(value);
                self.succeed();
            }
            Err(err) => self.fail(err),
        }
    }

    /// `V R`. `[a, b, c]` becomes `op(op(a, b), c)`. A matrix, a vector of
    /// vectors of one length, folds over all its elements, as in Calc:
    /// `[[1, 2], [3, 4]] V R +` is `10`. An empty vector gives the identity
    /// of `+`, `-`, or `*`.
    /// `V U`. `[a, b, c]` becomes `[a, op(a, b), op(op(a, b), c)]`, as
    /// Calc's `accum`. A matrix goes row by row, as in Calc, and an empty
    /// vector is an error.
    fn accumulate(&mut self, op: impl Fn(&Value, &Value, &Mode) -> Result<Value, CalcError>) {
        let Some(top) = self.stack.last() else {
            self.fail(CalcError::StackUnderflow);
            return;
        };
        let Value::Vector(items) = top else {
            self.fail(ACCUM_NEEDS_VECTOR);
            return;
        };
        let Some((first, rest)) = items.split_first() else {
            self.fail(ACCUM_EMPTY);
            return;
        };
        let mut acc = first.clone();
        let mut out = vec![acc.clone()];
        let mut held = 0;
        for item in rest {
            let next = op(&acc, item, &self.mode).and_then(value::in_range);
            // Every step is kept, so the sizes add up.
            match next.and_then(|next| vector::hold(&mut held, &next).map(|()| next)) {
                Ok(next) => {
                    out.push(next.clone());
                    acc = next;
                }
                Err(err) => {
                    self.fail(err);
                    return;
                }
            }
        }
        // One level deeper than the steps, which may be too deep.
        let value = match value::in_range(Value::Vector(out)) {
            Ok(value) => value,
            Err(err) => {
                self.fail(err);
                return;
            }
        };
        self.checkpoint();
        self.stack.pop();
        self.record(&value);
        self.stack.push(value);
        self.succeed();
    }

    fn reduce(&mut self, op: impl Fn(&Value, &Value, &Mode) -> Result<Value, CalcError>) {
        let Some(top) = self.stack.last() else {
            self.fail(CalcError::StackUnderflow);
            return;
        };
        let Value::Vector(items) = top else {
            self.fail(REDUCE_NEEDS_VECTOR);
            return;
        };
        let cells: Vec<&Value> = match matrix_cells(items) {
            Some(cells) => cells,
            None => items.iter().collect(),
        };
        let Some((first, rest)) = cells.split_first() else {
            match self.reduce_identity {
                Some(identity) => {
                    let value = Value::from_int(identity);
                    self.checkpoint();
                    self.stack.pop();
                    self.record(&value);
                    self.stack.push(value);
                    self.succeed();
                }
                None => self.fail(REDUCE_EMPTY),
            }
            return;
        };
        let mut acc = (*first).clone();
        for item in rest {
            let next = op(&acc, item, &self.mode).and_then(value::in_range);
            // `V R H \` doubles the result at every step.
            match next.and_then(|next| vector::hold(&mut 0, &next).map(|()| next)) {
                Ok(next) => acc = next,
                Err(err) => {
                    self.fail(err);
                    return;
                }
            }
        }
        self.checkpoint();
        self.stack.pop();
        self.record(&acc);
        self.stack.push(acc);
        self.succeed();
    }
}

/// The elements of a matrix row by row: every element a vector of numbers,
/// all of one length. `None` for anything else.
fn matrix_cells(rows: &[Value]) -> Option<Vec<&Value>> {
    let mut width = None;
    let mut cells = Vec::new();
    for row in rows {
        let Value::Vector(row) = row else {
            return None;
        };
        if row.iter().any(|cell| matches!(cell, Value::Vector(_))) {
            return None;
        }
        if *width.get_or_insert(row.len()) != row.len() {
            return None;
        }
        cells.extend(row);
    }
    width.map(|_| cells)
}

pub(crate) fn valid_var(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    name.len() <= MAX_VAR_LEN
        && first.is_ascii_alphabetic()
        && chars.all(|c| c.is_ascii_alphanumeric())
}

/// Whether appending `c` still yields a variable name.
pub(crate) fn extends_var(name: &str, c: char) -> bool {
    let mut next = String::with_capacity(name.len() + c.len_utf8());
    next.push_str(name);
    next.push(c);
    valid_var(&next)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trail_drops_the_oldest_past_its_byte_budget() {
        let mut engine = Engine::new();
        // About 1 MB of digits each.
        let big = Value::from_int(BigInt::from(1) << 8_000_000u32);
        let each = big.held_bytes();
        for _ in 0..100 {
            engine.push(big.clone());
            engine.pop();
        }
        assert_eq!(engine.trail().len(), TRAIL_BYTES / each);
        assert!(engine.trail_bytes <= TRAIL_BYTES);

        for n in 0..TRAIL_CAP + 5 {
            engine.push(Value::from_int(n));
        }
        assert_eq!(engine.trail().len(), TRAIL_CAP);
        let first = &engine.trail()[0].value;
        assert_eq!(radix::format_value(first, engine.mode()), "5");
    }
}
