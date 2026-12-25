//! Random comparison with PARI/GP and GNU Emacs Calc.
//!
//! These tests need `gp` and `emacs` on the `PATH`, so they are ignored by
//! default and `cargo test` stays self-contained. Run them with
//!
//! ```sh
//! cargo test --release --test reference -- --ignored --nocapture
//! ```
//!
//! `EC_REF_SEED` picks another random sequence and `EC_REF_SCALE` multiplies
//! the number of cases (`EC_REF_SCALE=10` for a long hunt). A failure prints
//! the RPN program, so it can be replayed with `ec -e`.
//!
//! PARI/GP is the reference for digits. Emacs Calc is checked on exact
//! results only. The differences that are deliberate are written down
//! where they are skipped, not hidden in a tolerance.

use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use std::fmt::Write as _;
use std::io::Write as _;
use std::process::{Command, Stdio};

/// Largest error of a float result, in units of its last digit. A correctly
/// rounded result is within 0.5.
const MAX_ULP: f64 = 0.75;

// ---------------------------------------------------------------------
// Random numbers.

/// A seeded generator, so a run can be repeated. The sequence for a seed
/// belongs to the `rand` version in `Cargo.lock`.
struct Rng(StdRng);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(StdRng::seed_from_u64(seed))
    }

    /// Uniform in `lo..=hi`.
    fn range(&mut self, lo: i128, hi: i128) -> i128 {
        self.0.random_range(lo..=hi)
    }

    fn chance(&mut self, p: f64) -> bool {
        self.0.random_bool(p)
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.0.random_range(0..items.len())]
    }

    /// `count` decimal digits with no leading zero.
    fn digits(&mut self, count: u32) -> String {
        let mut out = String::new();
        out.push(char::from(b'0' + self.range(1, 9) as u8));
        for _ in 1..count {
            out.push(char::from(b'0' + self.range(0, 9) as u8));
        }
        out
    }
}

fn seed() -> u64 {
    env_number("EC_REF_SEED").unwrap_or(1)
}

fn scaled(cases: usize) -> usize {
    cases * env_number("EC_REF_SCALE").unwrap_or(1).max(1) as usize
}

fn env_number(name: &str) -> Option<u64> {
    let text = std::env::var(name).ok()?;
    Some(
        text.parse()
            .unwrap_or_else(|_| panic!("{name} must be a whole number, not {text:?}")),
    )
}

// ---------------------------------------------------------------------
// The three calculators.

/// Evaluate every program, in parallel. An error becomes `Err(message)`.
fn run_ec(programs: &[String]) -> Vec<Result<String, String>> {
    let workers = std::thread::available_parallelism().map_or(4, |n| n.get());
    let chunk = programs.len().div_ceil(workers).max(1);
    std::thread::scope(|scope| {
        let handles: Vec<_> = programs
            .chunks(chunk)
            .map(|part| {
                scope.spawn(move || {
                    part.iter()
                        .map(|program| ecalc::eval(program).map_err(|err| err.to_string()))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| handle.join().expect("an evaluation panicked"))
            .collect()
    })
}

/// Run a PARI/GP script and return what it printed.
fn run_gp(script: &str) -> String {
    let mut child = Command::new("gp")
        .arg("-q")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap_or_else(|err| {
            panic!("PARI/GP is needed: could not run `gp` from the PATH ({err})")
        });
    let mut stdin = child.stdin.take().expect("gp stdin");
    let script = script.to_owned();
    // Feed the script from another thread: gp prints while it reads.
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(script.as_bytes());
    });
    let output = child.wait_with_output().expect("gp did not finish");
    writer.join().expect("the gp script was not written");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Evaluate algebraic expressions in Emacs Calc, one result per expression.
fn run_calc(expressions: &[String]) -> Vec<String> {
    let mut lisp = String::from("(require 'calc)\n(require 'calc-ext)\n(require 'calc-comb)\n");
    lisp.push_str("(dolist (e (list");
    for expression in expressions {
        let quoted = expression.replace('\\', "\\\\").replace('"', "\\\"");
        write!(lisp, " \"{quoted}\"").unwrap();
    }
    lisp.push_str(")) (princ (format \"%s\\n\" (calc-eval e))))\n");
    let path = std::env::temp_dir().join(format!("ecalc-reference-{}.el", std::process::id()));
    std::fs::write(&path, lisp).expect("could not write the Emacs script");
    let output = Command::new("emacs")
        .args(["-Q", "--batch", "-l"])
        .arg(&path)
        .stderr(Stdio::null())
        .output();
    let _ = std::fs::remove_file(&path);
    let output = output.unwrap_or_else(|err| {
        panic!("Emacs is needed: could not run `emacs` from the PATH ({err})")
    });
    let lines: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        lines.len(),
        expressions.len(),
        "Emacs Calc answered {} of {} expressions",
        lines.len(),
        expressions.len()
    );
    lines
}

/// An integer as the entry keys type it: `_` is the minus sign.
fn keys(n: i128) -> String {
    if n < 0 {
        format!("_{}", n.unsigned_abs())
    } else {
        n.to_string()
    }
}

fn report(what: &str, failures: &[String]) {
    assert!(
        failures.is_empty(),
        "{} {what} (seed {}):\n{}",
        failures.len(),
        seed(),
        failures.join("\n")
    );
}

// ---------------------------------------------------------------------
// Exact results.

struct ExactCase {
    name: &'static str,
    program: String,
    /// PARI/GP expression, when PARI has the operation.
    pari: Option<String>,
    /// Calc expression, when Calc evaluates it in batch mode.
    calc: Option<String>,
}

/// A fraction in lowest terms with a small denominator.
fn fraction(rng: &mut Rng) -> (i128, i128) {
    loop {
        let n = rng.range(-400, 400);
        let d = rng.range(2, 60);
        if n != 0 && gcd(n.abs(), d) == 1 {
            return (n, d);
        }
    }
}

fn gcd(a: i128, b: i128) -> i128 {
    if b == 0 { a } else { gcd(b, a % b) }
}

fn any_integer(rng: &mut Rng) -> i128 {
    match rng.range(0, 2) {
        0 => rng.range(-60, 60),
        1 => rng.range(-1_000_000, 1_000_000),
        _ => rng.range(-10i128.pow(25), 10i128.pow(25)),
    }
}

fn positive(rng: &mut Rng) -> i128 {
    match rng.range(0, 2) {
        0 => rng.range(1, 100),
        1 => rng.range(1, 1_000_000),
        _ => rng.range(1, 10i128.pow(14)),
    }
}

fn exact_case(rng: &mut Rng) -> ExactCase {
    const OPS: &[&str] = &[
        "choose",
        "perm",
        "fact",
        "gcd",
        "lcm",
        "totient",
        "next",
        "prev",
        "nth",
        "factor",
        "prime",
        "dot",
        "stirling1",
        "stirling2",
        "idiv",
        "mod",
        "ridiv",
        "rmod",
        "fidiv",
        "fmod",
        "divrem",
        "rdivrem",
        "chinese",
        "vsort",
        "bits",
        "inverse",
        "modpow",
        "floor",
        "ceil",
        "round",
        "trunc",
        "isqrt",
        "ilog",
        "fractions",
        "ipow",
        "rpow",
        "egcd",
        "matmul",
        "matvec",
        "matdet",
        "matinv",
        "matinvc",
        "matsolve",
        "matpow",
        "mattrace",
        "mattrn",
        "matident",
        "matabssqr",
        "matctrn",
        "matmod",
        "cross",
    ];
    let name = rng.pick(OPS);
    let case = |program: String, pari: Option<String>, calc: Option<String>| ExactCase {
        name,
        program,
        pari,
        calc,
    };
    match name {
        "choose" => {
            let n = if rng.chance(0.5) {
                rng.range(-80, 200)
            } else {
                rng.range(-10i128.pow(12), 10i128.pow(12))
            };
            // Both negative is rare by chance and has its own rule.
            let m = if n < 0 && rng.chance(0.2) {
                n - rng.range(-3, 40)
            } else {
                rng.range(-3, 90)
            };
            case(
                format!("{} {} k c", keys(n), keys(m)),
                Some(format!("binomial({n},{m})")),
                Some(format!("choose({n},{m})")),
            )
        }
        "perm" => {
            let n = if rng.chance(0.5) {
                rng.range(0, 200)
            } else {
                rng.range(0, 10i128.pow(12))
            };
            let m = rng.range(0, 60);
            case(
                format!("{n} {m} H k c"),
                Some(format!("prod(i=0,{m}-1,{n}-i)")),
                Some(format!("perm({n},{m})")),
            )
        }
        "fact" => {
            let n = rng.range(0, 400);
            case(
                format!("{n} !"),
                Some(format!("{n}!")),
                Some(format!("fact({n})")),
            )
        }
        "gcd" | "lcm" => {
            let (a, b) = (any_integer(rng), any_integer(rng));
            let key = if name == "gcd" { "k g" } else { "k l" };
            case(
                format!("{} {} {key}", keys(a), keys(b)),
                Some(format!("{name}({a},{b})")),
                Some(format!("{name}({a},{b})")),
            )
        }
        "totient" => {
            let n = positive(rng);
            // Calc factors by trial division and gives up on a large prime.
            let calc = (n < 10_000_000).then(|| format!("totient({n})"));
            case(format!("{n} k t"), Some(format!("eulerphi({n})")), calc)
        }
        "next" => {
            let n = if rng.chance(0.5) {
                rng.range(-5, 200)
            } else {
                positive(rng)
            };
            case(
                format!("{} k n", keys(n)),
                Some(format!("nextprime({n}+1)")),
                Some(format!("nextprime({n})")),
            )
        }
        "prev" => {
            let n = if rng.chance(0.5) {
                rng.range(4, 200)
            } else {
                positive(rng) + 4
            };
            case(
                format!("{n} I k n"),
                Some(format!("precprime({n}-1)")),
                Some(format!("prevprime({n})")),
            )
        }
        "nth" => {
            let n = rng.range(1, 200_000);
            case(format!("{n} H k n"), Some(format!("prime({n})")), None)
        }
        "factor" => {
            let top = rng.pick(&[6u32, 14, 22]);
            let n = rng.range(-10i128.pow(top), 10i128.pow(top));
            // Each prime as often as it divides, as Calc's `prfac` lists them.
            let pari = format!(
                "if({n}==0 || {n}==1, [{n}], my(f=factor({n})); concat(vector(#f~, i, vector(f[i,2], j, f[i,1]))))"
            );
            // Calc factors by trial division and gives up on a large prime.
            let calc = (n.abs() < 10_000_000).then(|| format!("prfac({n})"));
            case(format!("{} k f", keys(n)), Some(pari), calc)
        }
        "prime" => {
            let n = if rng.chance(0.3) {
                rng.range(-10, 200)
            } else {
                positive(rng)
            };
            case(
                format!("{} k p", keys(n)),
                Some(format!("isprime({n})")),
                Some(format!("prime({n})")),
            )
        }
        "dot" => {
            let len = rng.range(0, 6) as usize;
            let x: Vec<i128> = (0..len).map(|_| any_integer(rng)).collect();
            let y: Vec<i128> = (0..len).map(|_| any_integer(rng)).collect();
            let list = |v: &[i128]| {
                v.iter()
                    .map(|n| n.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let (x, y) = (list(&x), list(&y));
            let program = format!("[{}] [{}] *", typed_vec(&x), typed_vec(&y));
            case(
                program,
                Some(format!("[{x}] * [{y}]~")),
                (len > 0).then(|| format!("[{x}] * [{y}]")),
            )
        }
        "stirling1" | "stirling2" => {
            let (n, m) = (rng.range(0, 60), rng.range(0, 65));
            let (key, kind) = if name == "stirling1" {
                ("k s", 1)
            } else {
                ("H k s", 2)
            };
            case(
                format!("{n} {m} {key}"),
                Some(format!("stirling({n},{m},{kind})")),
                None,
            )
        }
        "idiv" | "mod" => {
            let a = any_integer(rng);
            let b = match any_integer(rng) {
                0 => 7,
                b => b,
            };
            if name == "idiv" {
                case(
                    format!("{} {} \\", keys(a), keys(b)),
                    Some(format!("floor(({a})/({b}))")),
                    Some(format!("({a}) \\ ({b})")),
                )
            } else {
                // Emacs Calc is wrong here for a negative operand past 15
                // digits: `-6738377342024848068638086 % 715162` is
                // `-5152668638086` there, and `625390` in PARI/GP.
                let small = a.abs() < 10i128.pow(15) && b.abs() < 10i128.pow(15);
                case(
                    format!("{} {} %", keys(a), keys(b)),
                    Some(format!("({a})-({b})*floor(({a})/({b}))")),
                    small.then(|| format!("({a}) % ({b})")),
                )
            }
        }
        // `H \\` is `[a \\ b, a % b]`. PARI/GP's own divrem rounds the
        // quotient another way for a negative divisor, so build it from floor.
        "divrem" => {
            let a = any_integer(rng);
            let b = match any_integer(rng) {
                0 => 7,
                b => b,
            };
            let small = a.abs() < 10i128.pow(15) && b.abs() < 10i128.pow(15);
            case(
                format!("{} {} H \\", keys(a), keys(b)),
                Some(format!(
                    "[floor(({a})/({b})), ({a})-({b})*floor(({a})/({b}))]"
                )),
                small.then(|| format!("[({a}) \\ ({b}), ({a}) % ({b})]")),
            )
        }
        "rdivrem" => {
            let ((a, b), (c, d)) = (fraction(rng), fraction(rng));
            let (x, y) = (format!("({a}/{b})"), format!("({c}/{d})"));
            let (cx, cy) = (format!("({a}:{b})"), format!("({c}:{d})"));
            case(
                format!("{}:{b} {}:{d} H \\", keys(a), keys(c)),
                Some(format!("[floor({x}/{y}), {x}-{y}*floor({x}/{y})]")),
                Some(format!("[{cx} \\ {cy}, {cx} % {cy}]")),
            )
        }
        // `k R` against PARI/GP's `chinese`, folded over two to four
        // congruences with `V R`. Moduli that share a factor are common, so
        // `no solution` turns up too. The reference keeps the modulus.
        "chinese" => {
            let count = rng.range(2, 5) as usize;
            let forms: Vec<(i128, i128)> = (0..count)
                .map(|_| {
                    let m = if rng.chance(0.5) {
                        rng.range(1, 60)
                    } else {
                        rng.range(1, 1_000_000_000)
                    };
                    (rng.range(-1_000_000_000, 1_000_000_000), m)
                })
                .collect();
            let ec: Vec<String> = forms
                .iter()
                .map(|(a, m)| format!("{}M{m}", keys(*a)))
                .collect();
            let pari: Vec<String> = forms.iter().map(|(a, m)| format!("Mod({a},{m})")).collect();
            let program = if count == 2 {
                format!("{} {} k R", ec[0], ec[1])
            } else {
                format!("[{}] V R k R", ec.join(", "))
            };
            case(
                program,
                Some(format!(
                    "iferr(my(c=chinese([{}])); Str(lift(c), \" mod \", c.mod), E, \"none\")",
                    pari.join(",")
                )),
                None,
            )
        }
        // `V S`, `I V S`, `V +`, `v f`, `V G`, `I V G`, `V H`, `V U`, and
        // `v r` against Calc's `sort`, `rsort`, `rdup`, `find`, `grade`,
        // `rgrade`, `histogram`, `accum`, and `mrow`, on reals drawn from a small pool so that equal values meet
        // as integers, fractions, and floats.
        "vsort" => {
            let count = rng.range(0, 9) as usize;
            let pool = |rng: &mut Rng| -> (String, String) {
                let n = rng.range(-4, 5);
                match rng.range(0, 3) {
                    0 => (keys(n), n.to_string()),
                    1 => {
                        let d = rng.range(1, 4);
                        (format!("{}:{d}", keys(n)), format!("{n}:{d}"))
                    }
                    _ => {
                        let tenths = rng.range(-40, 41);
                        let text = format!(
                            "{}{}.{}",
                            if tenths < 0 { "-" } else { "" },
                            tenths.abs() / 10,
                            tenths.abs() % 10
                        );
                        (text.replace('-', "_"), text)
                    }
                }
            };
            let (ec, calc): (Vec<String>, Vec<String>) = (0..count).map(|_| pool(rng)).unzip();
            // `v f` looks for one more value from the pool, so it is often
            // there in another kind (`2.` for `2`) and sometimes absent.
            if rng.chance(0.25) {
                let (x_ec, x_calc) = pool(rng);
                // `H v f` against Calc's mask of the equal elements.
                if count > 0 && rng.chance(0.5) {
                    let v = calc.join(", ");
                    return case(
                        format!("[{}] {x_ec} H v f", ec.join(", ")),
                        None,
                        Some(format!("vmask(map(eq, [{v}], {x_calc}), index({count}))")),
                    );
                }
                return case(
                    format!("[{}] {x_ec} v f", ec.join(", ")),
                    None,
                    Some(format!("find([{}], {x_calc})", calc.join(", "))),
                );
            }
            // `V H` with a count; the pool has negatives and values past it.
            if rng.chance(0.15) {
                let n = rng.range(0, 6);
                return case(
                    format!("[{}] {n} V H", ec.join(", ")),
                    None,
                    Some(format!("histogram([{}], {n})", calc.join(", "))),
                );
            }
            // `v r` with a position or a vector of positions, all in range;
            // Calc leaves one out of range unevaluated.
            if count > 0 && rng.chance(0.15) {
                let at = |rng: &mut Rng| rng.range(1, count as i128 + 1).to_string();
                let n = if rng.chance(0.3) {
                    format!("[{}, {}]", at(rng), at(rng))
                } else {
                    at(rng)
                };
                return case(
                    format!("[{}] {n} v r", ec.join(", ")),
                    None,
                    Some(format!("mrow([{}], {n})", calc.join(", "))),
                );
            }
            // `V U +` and `V U *`; Calc leaves `accum` of `[]`.
            if count > 0 && rng.chance(0.15) {
                let (key, function) = rng.pick(&[("+", "add"), ("*", "mul")]);
                return case(
                    format!("[{}] V U {key}", ec.join(", ")),
                    None,
                    Some(format!("accum({function}, [{}])", calc.join(", "))),
                );
            }
            let (key, function) = match rng.range(0, 5) {
                0 => ("V S", "sort"),
                1 => ("I V S", "rsort"),
                2 => ("V G", "grade"),
                3 => ("I V G", "rgrade"),
                _ => ("V +", "rdup"),
            };
            case(
                format!("[{}] {key}", ec.join(", ")),
                None,
                Some(format!("{function}([{}])", calc.join(", "))),
            )
        }
        // The `b` keys against Calc's `and`, `or`, `xor`, `diff`, `not`,
        // `clip`, `lsh`, `rsh`, `ash`, `rash`, and `rot`, with the word size
        // passed to Calc as the last argument. Negative sizes and `0` are in.
        "bits" => {
            let w = rng.pick(&[8i128, 16, 32, 64, 100, -8, -16, -32, -64, 0]);
            let a = any_integer(rng);
            let b = any_integer(rng);
            // Counts at the edge of the word, `±w` and one either side, have
            // their own rules, so they come up often.
            let n = if rng.chance(0.5) {
                rng.range(-70, 70)
            } else {
                w.abs() * rng.pick(&[-1, 1]) + rng.range(-1, 1)
            };
            const OPS: &[(&str, &str)] = &[
                ("b a", "and"),
                ("b o", "or"),
                ("b x", "xor"),
                ("b d", "diff"),
            ];
            const SHIFTS: &[(&str, &str)] = &[
                ("b l", "lsh"),
                ("b r", "rsh"),
                ("b L", "ash"),
                ("b R", "rash"),
                ("b t", "rot"),
            ];
            let (ops, shifts) = (OPS, SHIFTS);
            let size = format!("{} b w", keys(w));
            // A decimal with one digit after the point, as the keys type it
            // and as Calc reads it.
            let decimal = |n: i128, tenth: i128| {
                let sign = if n < 0 { "-" } else { "" };
                let text = format!("{}.{tenth}", n.abs());
                (
                    format!("{}{text}", sign.replace('-', "_")),
                    format!("{sign}{text}"),
                )
            };
            // The shifts and `b t` truncate a fraction or a float first, as
            // Calc's `math-trunc`, the value and the count both.
            let shifted = |rng: &mut Rng| match rng.range(0, 4) {
                0 => {
                    let d = rng.range(2, 9);
                    (format!("{}:{d}", keys(a)), format!("{a}:{d}"))
                }
                1 => decimal(rng.range(-1_000_000_000, 1_000_000_000), rng.range(1, 9)),
                _ => (keys(a), a.to_string()),
            };
            let counted = |rng: &mut Rng, n: i128| match rng.range(0, 7) {
                0 => decimal(n, rng.range(1, 9)),
                1 => {
                    let d = rng.range(2, 4);
                    (
                        format!("{}:{d}", keys(n * d + 1)),
                        format!("{}:{d}", n * d + 1),
                    )
                }
                _ => (keys(n), n.to_string()),
            };
            let (program, calc) = match rng.range(0, 4) {
                0 => {
                    let (key, f) = rng.pick(ops);
                    (
                        format!("{size} {} {} {key}", keys(a), keys(b)),
                        format!("{f}({a},{b},{w})"),
                    )
                }
                1 => {
                    let (key, f) = rng.pick(&[("b n", "not"), ("b c", "clip")]);
                    (format!("{size} {} {key}", keys(a)), format!("{f}({a},{w})"))
                }
                2 if w != 0 => {
                    let (key, f) = rng.pick(shifts);
                    let (x, cx) = shifted(rng);
                    // `I b t` rotates the other way: Calc's `rot` by `-1`.
                    if key == "b t" && rng.chance(0.5) {
                        (format!("{size} {x} I b t"), format!("rot({cx},-1,{w})"))
                    } else {
                        (format!("{size} {x} {key}"), format!("{f}({cx},1,{w})"))
                    }
                }
                _ => {
                    let (key, f) = rng.pick(if w == 0 { &shifts[..4] } else { shifts });
                    let n = if w == 0 { n.min(40) } else { n };
                    let (x, cx) = shifted(rng);
                    let (m, cm) = counted(rng, n);
                    if key == "b t" && rng.chance(0.5) {
                        (
                            format!("{size} {x} {m} H I b t"),
                            format!("rot({cx},-({cm}),{w})"),
                        )
                    } else {
                        (
                            format!("{size} {x} {m} H {key}"),
                            format!("{f}({cx},{cm},{w})"),
                        )
                    }
                }
            };
            case(program, None, Some(calc))
        }
        "ridiv" | "rmod" => {
            let ((a, b), (c, d)) = (fraction(rng), fraction(rng));
            let program = format!("{}:{b} {}:{d}", keys(a), keys(c));
            let (x, y) = (format!("({a}/{b})"), format!("({c}/{d})"));
            let (cx, cy) = (format!("({a}:{b})"), format!("({c}:{d})"));
            if name == "ridiv" {
                case(
                    format!("{program} \\"),
                    Some(format!("floor({x}/{y})")),
                    Some(format!("{cx} \\ {cy}")),
                )
            } else {
                case(
                    format!("{program} %"),
                    Some(format!("{x}-{y}*floor({x}/{y})")),
                    Some(format!("{cx} % {cy}")),
                )
            }
        }
        // Floats follow Calc: it divides the floats and then floors.
        "fidiv" | "fmod" => {
            let a = rng.range(-1_000_000, 1_000_000);
            let b = match rng.range(-5000, 5000) {
                0 => 37,
                b => b,
            };
            let decimal = |n: i128, places: u32| {
                let scale = 10i128.pow(places);
                let sign = if n < 0 { "-" } else { "" };
                let frac = format!("{:0width$}", n.abs() % scale, width = places as usize);
                format!("{sign}{}.{frac}", n.abs() / scale)
            };
            let (x, y) = (decimal(a, 3), decimal(b, 2));
            let op = if name == "fidiv" { "\\" } else { "%" };
            case(
                format!("{} {} {op}", x.replace('-', "_"), y.replace('-', "_")),
                None,
                Some(format!("({x}) {op} ({y})")),
            )
        }
        "inverse" => {
            let m = rng.range(2, 1_000_000_000);
            let a = rng.range(-1_000_000_000, 1_000_000_000);
            case(
                format!("{} {m} k i", keys(a)),
                Some(format!("iferr(lift(Mod({a},{m})^-1), E, \"none\")")),
                None,
            )
        }
        "modpow" => {
            let m = rng.range(2, 1_000_000_000);
            let a = rng.range(0, 1_000_000_000);
            let e = rng.range(0, 10i128.pow(30));
            case(
                format!("{a}M{m} {e} ^"),
                Some(format!("lift(Mod({a},{m})^{e})")),
                None,
            )
        }
        "floor" | "ceil" | "round" | "trunc" => {
            let (keys_of, pari_of, calc_of): (&str, fn(&str) -> String, &str) = match name {
                "floor" => ("F", |x| format!("floor({x})"), "floor"),
                "ceil" => ("I F", |x| format!("ceil({x})"), "ceil"),
                // Calc rounds a half away from zero; PARI's `round` takes
                // it up, so `round(-5/2)` is -2 there.
                "round" => ("R", |x| format!("sign({x})*floor(abs({x})+1/2)"), "round"),
                _ => ("I R", |x| format!("truncate({x})"), "trunc"),
            };
            if rng.chance(0.5) {
                // Halves often, so a tie is tested on both sides of zero.
                let (a, b) = if rng.chance(0.3) {
                    (2 * rng.range(-200, 200) + 1, 2)
                } else {
                    fraction(rng)
                };
                case(
                    format!("{}:{b} {keys_of}", keys(a)),
                    Some(pari_of(&format!("({a}/{b})"))),
                    Some(format!("{calc_of}({a}:{b})")),
                )
            } else {
                let mut a = rng.range(-1_000_000_000, 1_000_000_000);
                if rng.chance(0.3) {
                    // A fraction of exactly .5 after the point.
                    a = a / 10_000 * 10_000 + if a < 0 { -5000 } else { 5000 };
                }
                case(
                    format!("{}e-4 {keys_of}", keys(a)),
                    Some(pari_of(&format!("({a}/10^4)"))),
                    Some(format!("{calc_of}({a}e-4)")),
                )
            }
        }
        "isqrt" => {
            let count = rng.range(1, 40) as u32;
            let n = rng.digits(count);
            case(
                format!("{n} f Q"),
                Some(format!("sqrtint({n})")),
                Some(format!("isqrt({n})")),
            )
        }
        "ilog" => {
            let base = rng.range(2, 20);
            let n = if rng.chance(0.3) {
                // An exact power, where an off-by-one would show.
                base.pow(rng.range(0, 28) as u32).to_string()
            } else {
                let count = rng.range(1, 40) as u32;
                rng.digits(count)
            };
            case(
                format!("{n} {base} f I"),
                Some(format!("logint({n},{base})")),
                Some(format!("ilog({n},{base})")),
            )
        }
        "fractions" => {
            let ((a, b), (c, d)) = (fraction(rng), fraction(rng));
            let op = rng.pick(&['+', '-', '*', ':']);
            let pari_op = if op == ':' { '/' } else { op };
            // Calc reads `:` between two fractions as one long fraction.
            let calc = (op != ':').then(|| format!("({a}:{b}){op}({c}:{d})"));
            case(
                format!("{}:{b} {}:{d} {op}", keys(a), keys(c)),
                Some(format!("({a}/{b}){pari_op}({c}/{d})")),
                calc,
            )
        }
        "ipow" => {
            let (a, e) = (rng.range(-99, 99), rng.range(0, 120));
            case(
                format!("{} {e} ^", keys(a)),
                Some(format!("({a})^{e}")),
                Some(format!("({a})^{e}")),
            )
        }
        "rpow" => {
            let (a, b) = fraction(rng);
            let e = rng.range(0, 40);
            case(
                format!("{}:{b} {e} ^", keys(a)),
                Some(format!("({a}/{b})^{e}")),
                Some(format!("({a}:{b})^{e}")),
            )
        }
        "egcd" => {
            let (a, b) = (positive(rng), positive(rng));
            // `[g, a, b]`, as Calc's `egcd`. PARI's `gcdext` may pick other
            // coefficients, so Calc is the reference.
            case(format!("{a} {b} k E"), None, Some(format!("egcd({a},{b})")))
        }
        "matmul" => {
            let (r, k, c) = (size(rng, 4), size(rng, 4), size(rng, 4));
            let fractions = rng.chance(0.3);
            let (a, b) = (
                exact_matrix(rng, r, k, fractions),
                exact_matrix(rng, k, c, fractions),
            );
            case(
                format!("{} {} *", a.keys, b.keys),
                Some(format!("rows({}*{})", a.pari, b.pari)),
                Some(format!("{} * {}", a.calc(), b.calc())),
            )
        }
        // A flat vector is a column on the right and a row on the left. A
        // one-column matrix is left out: with a flat vector Calc takes the
        // outer product.
        "matvec" => {
            let (r, k) = (size(rng, 4), size(rng, 3) + 1);
            let fractions = rng.chance(0.3);
            let a = exact_matrix(rng, r, k, fractions);
            if rng.chance(0.5) {
                let v = exact_vector(rng, k, fractions);
                case(
                    format!("{} {} *", a.keys, v.keys),
                    Some(format!("Vec({}*{}~)", a.pari, v.pari)),
                    Some(format!("{} * {}", a.calc(), v.calc())),
                )
            } else {
                let v = exact_vector(rng, r, fractions);
                case(
                    format!("{} {} *", v.keys, a.keys),
                    Some(format!("Vec({}*{})", v.pari, a.pari)),
                    Some(format!("{} * {}", v.calc(), a.calc())),
                )
            }
        }
        "matdet" => {
            let n = size(rng, 5);
            let fractions = rng.chance(0.3);
            let a = exact_matrix(rng, n, n, fractions);
            // Past 3 by 3 Calc eliminates in floats.
            let calc = (n <= 3).then(|| format!("det({})", a.calc()));
            case(
                format!("{} V D", a.keys),
                Some(format!("matdet({})", a.pari)),
                calc,
            )
        }
        // Fraction mode keeps the inverse exact, as PARI/GP has it.
        "matinv" => {
            let n = size(rng, 4);
            let fractions = rng.chance(0.3);
            let a = exact_matrix(rng, n, n, fractions);
            case(
                format!("m f {} &", a.keys),
                Some(format!(
                    "if(matdet({0})==0, \"none\", rows({0}^-1))",
                    a.pari
                )),
                None,
            )
        }
        // With fraction mode off a fraction is a float, as in Calc, which
        // divides the adjugate by the determinant up to 3 by 3. Its 1 by 1
        // inverse is a plain number.
        "matinvc" => {
            let n = size(rng, 2) + 1;
            let a = exact_matrix(rng, n, n, false);
            case(
                format!("{} &", a.keys),
                None,
                Some(format!("inv({})", a.calc())),
            )
        }
        "matsolve" => {
            let n = size(rng, 4);
            let fractions = rng.chance(0.3);
            let a = exact_matrix(rng, n, n, fractions);
            let solved = |x: String| format!("if(matdet({})==0, \"none\", {x})", a.pari);
            match rng.range(0, 2) {
                0 => {
                    let b = exact_vector(rng, n, fractions);
                    case(
                        format!("m f {} {} /", b.keys, a.keys),
                        Some(solved(format!("Vec(matsolve({},{}~))", a.pari, b.pari))),
                        None,
                    )
                }
                1 => {
                    let cols = size(rng, 4);
                    let b = exact_matrix(rng, n, cols, fractions);
                    case(
                        format!("m f {} {} /", b.keys, a.keys),
                        Some(solved(format!("rows({}^-1*{})", a.pari, b.pari))),
                        None,
                    )
                }
                // Rows that do not fit and columns that do: `B A^-1`.
                _ => {
                    let rows = match size(rng, 4) {
                        r if r == n => n + 1,
                        r => r,
                    };
                    let b = exact_matrix(rng, rows, n, fractions);
                    case(
                        format!("m f {} {} /", b.keys, a.keys),
                        Some(solved(format!("rows({}*{}^-1)", b.pari, a.pari))),
                        None,
                    )
                }
            }
        }
        "matpow" => {
            let n = size(rng, 4);
            let fractions = rng.chance(0.3);
            let a = exact_matrix(rng, n, n, fractions);
            if rng.chance(0.7) {
                let k = rng.range(0, 8);
                case(
                    format!("{} {k} ^", a.keys),
                    Some(format!("rows({}^{k})", a.pari)),
                    Some(format!("{}^{k}", a.calc())),
                )
            } else {
                let k = rng.range(1, 4);
                case(
                    format!("m f {} _{k} ^", a.keys),
                    Some(format!(
                        "if(matdet({0})==0, \"none\", rows({0}^(-{k})))",
                        a.pari
                    )),
                    None,
                )
            }
        }
        "mattrace" => {
            let n = size(rng, 5);
            let fractions = rng.chance(0.3);
            let a = exact_matrix(rng, n, n, fractions);
            case(
                format!("{} V T", a.keys),
                Some(format!("trace({})", a.pari)),
                Some(format!("tr({})", a.calc())),
            )
        }
        "mattrn" => {
            let (rows, cols) = (size(rng, 4), size(rng, 4));
            let fractions = rng.chance(0.3);
            let a = exact_matrix(rng, rows, cols, fractions);
            case(
                format!("{} v t", a.keys),
                Some(format!("rows({}~)", a.pari)),
                Some(format!("trn({})", a.calc())),
            )
        }
        "matident" => {
            let n = size(rng, 6);
            case(
                format!("{n} v i"),
                Some(format!("rows(matid({n}))")),
                Some(format!("idn(1,{n})")),
            )
        }
        // `f A` is the sum of the squared elements, PARI's `norml2`.
        "matabssqr" => {
            let (rows, cols) = (size(rng, 4), size(rng, 4));
            let fractions = rng.chance(0.3);
            let a = exact_matrix(rng, rows, cols, fractions);
            case(
                format!("{} f A", a.keys),
                Some(format!("norml2({})", a.pari)),
                Some(format!("abssqr({})", a.calc())),
            )
        }
        // Gaussian integers. PARI writes `1 - 2*I` where the calculator and
        // Calc write `(1, -2)`, so Calc is the reference here; the float
        // cases check `V J` against PARI.
        "matctrn" => {
            let (rows, cols) = (size(rng, 4), size(rng, 4));
            let cells: Vec<Vec<Cell>> = (0..rows)
                .map(|_| {
                    (0..cols)
                        .map(|_| {
                            let (re, im) = (rng.range(-9, 9), rng.range(-9, 9));
                            (
                                format!("({},{})", keys(re), keys(im)),
                                format!("({re}+{im}*I)"),
                            )
                        })
                        .collect()
                })
                .collect();
            let a = Matrix::new(&cells);
            case(
                format!("{} V J", a.keys),
                None,
                Some(format!("ctrn({})", a.calc())),
            )
        }
        // A composite modulus too: the inverse exists when the determinant
        // is a unit.
        "matmod" => {
            let m = rng.range(2, 60);
            let n = size(rng, 4);
            let cells: Vec<Vec<Cell>> = (0..n)
                .map(|_| {
                    (0..n)
                        .map(|_| {
                            let a = rng.range(0, m - 1);
                            (format!("{a}M{m}"), a.to_string())
                        })
                        .collect()
                })
                .collect();
            let a = Matrix::new(&cells);
            match rng.range(0, 2) {
                0 => case(
                    format!("{} V D", a.keys),
                    Some(format!("lift(Mod(matdet({}),{m}))", a.pari)),
                    None,
                ),
                1 => case(
                    format!("{} &", a.keys),
                    Some(format!("minv({},{m})", a.pari)),
                    None,
                ),
                _ => {
                    let k = rng.range(0, 10i128.pow(20));
                    case(
                        format!("{} {k} ^", a.keys),
                        Some(format!("rows(lift(Mod({},{m})^{k}))", a.pari)),
                        None,
                    )
                }
            }
        }
        "cross" => {
            let (a, b) = (exact_vector(rng, 3, false), exact_vector(rng, 3, false));
            case(
                format!("{} {} V C", a.keys, b.keys),
                Some(format!("crs({},{})", a.pari, b.pari)),
                Some(format!("cross({}, {})", a.calc(), b.calc())),
            )
        }
        other => unreachable!("no generator for {other}"),
    }
}

/// A number as `ec -e` types it and as PARI/GP reads it.
type Cell = (String, String);

/// A matrix or a flat vector, written for each program.
struct Matrix {
    /// `[[1,_2],[3:4,5]]`
    keys: String,
    /// `[(1),(-2);(3/4),(5)]`, or `Mat([...])` for a single row.
    pari: String,
}

impl Matrix {
    fn new(rows: &[Vec<Cell>]) -> Self {
        let list = |row: &[Cell], pick: fn(&Cell) -> &String| {
            row.iter()
                .map(|cell| pick(cell).as_str())
                .collect::<Vec<_>>()
                .join(",")
        };
        let keys: Vec<String> = rows
            .iter()
            .map(|row| format!("[{}]", list(row, |cell| &cell.0)))
            .collect();
        let pari: Vec<String> = rows.iter().map(|row| list(row, |cell| &cell.1)).collect();
        Self {
            keys: format!("[{}]", keys.join(",")),
            // `[1,2]` is a row vector to PARI/GP, so one row is spelled out.
            pari: match pari.as_slice() {
                [row] => format!("Mat([{row}])"),
                rows => format!("[{}]", rows.join(";")),
            },
        }
    }

    fn flat(cells: &[Cell]) -> Self {
        let list = |pick: fn(&Cell) -> &String| {
            cells
                .iter()
                .map(|cell| pick(cell).as_str())
                .collect::<Vec<_>>()
                .join(",")
        };
        Self {
            keys: format!("[{}]", list(|cell| &cell.0)),
            pari: format!("[{}]", list(|cell| &cell.1)),
        }
    }

    /// Calc reads the keys, with its own minus sign. Exact entries only.
    fn calc(&self) -> String {
        self.keys.replace('_', "-")
    }
}

/// From 1 through `most`.
fn size(rng: &mut Rng, most: i128) -> usize {
    rng.range(1, most) as usize
}

/// A small integer or, when asked, a small fraction some of the time.
/// Small numbers make a singular matrix turn up now and then.
fn exact_cell(rng: &mut Rng, fractions: bool) -> Cell {
    if fractions && rng.chance(0.5) {
        loop {
            let (n, d) = (rng.range(-20, 20), rng.range(2, 9));
            if n != 0 && gcd(n.abs(), d) == 1 {
                return (format!("{}:{d}", keys(n)), format!("({n}/{d})"));
            }
        }
    }
    let n = rng.range(-9, 9);
    (keys(n), format!("({n})"))
}

fn exact_matrix(rng: &mut Rng, rows: usize, cols: usize, fractions: bool) -> Matrix {
    let cells: Vec<Vec<Cell>> = (0..rows)
        .map(|_| (0..cols).map(|_| exact_cell(rng, fractions)).collect())
        .collect();
    Matrix::new(&cells)
}

fn exact_vector(rng: &mut Rng, len: usize, fractions: bool) -> Matrix {
    let cells: Vec<Cell> = (0..len).map(|_| exact_cell(rng, fractions)).collect();
    Matrix::flat(&cells)
}

/// PARI/GP helpers for vectors and matrices. `rows` writes a matrix as a
/// vector of rows, which is how the calculator shows one. `minv` is the
/// inverse modulo `m`, by the adjugate, so a composite modulus works.
/// `chkm` is `chk` for every element of a vector or matrix: each part is
/// judged on its own, and an exact `0` has to be `0`.
const MATRIX_PRELUDE: &str = "\
rows(M) = vector(matsize(M)[1], i, M[i,]);
minv(A,m) = { my(d=Mod(matdet(A),m)); if(gcd(lift(d),m)!=1, \"none\", rows(lift(matadjoint(A)*d^-1))) };
crs(a,b) = [a[2]*b[3]-a[3]*b[2], a[3]*b[1]-a[1]*b[3], a[1]*b[2]-a[2]*b[1]];
flat(x) = { my(t=type(x)); if(t==\"t_MAT\", x=rows(x); t=\"t_VEC\"); if(t==\"t_VEC\"||t==\"t_COL\", if(#x==0, [], concat(apply(flat, Vec(x)))), [x]) };
outer(x) = { my(t=type(x)); if(t==\"t_MAT\", matsize(x)[1], if(t==\"t_VEC\"||t==\"t_COL\", #x, -1)) };
nest(x) = { my(t=type(x)); if(t==\"t_MAT\", 2, if(t==\"t_VEC\"||t==\"t_COL\", 1 + if(#x, nest(x[1]), 0), 0)) };
p1(v,r,p) = if(r==0, if(v==0, 0, 10^6), abs(v-r)/10.^(floor(log(abs(r))/log(10)) - p + 1));
chkm(id,V,R,p) = { my(a=flat(V), b=flat(R), w=0); if(#a!=#b || outer(V)!=outer(R) || nest(V)!=nest(R), print(id, \" shape\"); return);
  for(i=1,#a, w=max(w, max(p1(real(a[i]),real(b[i]),p), p1(imag(a[i]),imag(b[i]),p)))); print(id, \" ulp \", round(1000*w)); };
";

/// A vector typed for `ec -e`: `_` for a minus sign.
fn typed_vec(list: &str) -> String {
    list.replace('-', "_")
}

/// `[5 mod 7, 6 mod 7]` as `[5, 6]`, which is how PARI/GP's `lift` has it.
fn without_moduli(shown: &str) -> String {
    let mut out = String::new();
    let mut rest = shown;
    while let Some(at) = rest.find(" mod ") {
        out.push_str(&rest[..at]);
        rest = rest[at + 5..].trim_start_matches(|c: char| c.is_ascii_digit());
    }
    out.push_str(rest);
    out
}

/// Brackets, commas, and the numbers between them.
fn pieces(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    for (at, c) in text.char_indices() {
        if matches!(c, '[' | ']' | ',' | '(' | ')') {
            if start < at {
                out.push(&text[start..at]);
            }
            out.push(&text[at..at + 1]);
            start = at + 1;
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// Two vectors, element by element. An exact element has to be written the
/// same way. A float may differ past the ninth digit: Emacs Calc inverts a
/// small matrix by multiplying with a rounded `1 / det`, so
/// `inv([[4, -9], [-9, -7]])` has `0.0825688073395` where `9 / 109` is
/// `0.0825688073394`.
fn same_elements(ec: &str, reference: &str) -> bool {
    // The brackets and commas must match too, so a flat vector is not taken
    // for a one-column matrix with the same numbers.
    let skeleton =
        |text: &str| -> String { text.chars().filter(|c| "[],;".contains(*c)).collect() };
    if skeleton(ec) != skeleton(reference) {
        return false;
    }
    let (ec, reference) = (pieces(ec), pieces(reference));
    let float = |text: &str| text.contains(['.', 'e']);
    ec.len() == reference.len()
        && ec.iter().zip(&reference).all(|(a, b)| {
            a == b
                || (float(a)
                    && float(b)
                    && matches!(
                        (a.parse::<f64>(), b.parse::<f64>()),
                        (Ok(x), Ok(y)) if (x - y).abs() <= 1e-9 * y.abs().max(1e-300)
                    ))
        })
}

/// Same number, allowing for how each program writes it. A vector or a
/// matrix compares without its spaces and moduli, with `/` for a fraction.
fn same_exact(ec: &str, reference: &str) -> bool {
    // A reference that names its modulus, as `k R` has, must match whole.
    if reference.contains(" mod ") {
        return ec == reference;
    }
    if ec.starts_with('[') {
        let plain = |text: &str| text.replace(' ', "").replace(':', "/");
        let (ec, reference) = (plain(&without_moduli(ec)), plain(reference));
        return ec == reference || same_elements(&ec, &reference);
    }
    // A modulo form prints as `a mod m`. PARI's `lift` gives `a`.
    let ec = ec.split(" mod ").next().unwrap_or(ec);
    let reference = reference.replace('/', ":").replace(' ', "");
    if ec == reference {
        return true;
    }
    // `12.5` and `12.50`, or `1e-3` and `0.001`.
    match (ec.parse::<f64>(), reference.parse::<f64>()) {
        (Ok(a), Ok(b)) => (a - b).abs() <= 1e-9 * b.abs().max(1.0),
        _ => false,
    }
}

#[test]
#[ignore = "needs PARI/GP and Emacs on the PATH"]
fn exact_results_match_pari_and_calc() {
    let mut rng = Rng::new(seed());
    let cases: Vec<ExactCase> = (0..scaled(6000)).map(|_| exact_case(&mut rng)).collect();
    let programs: Vec<String> = cases.iter().map(|case| case.program.clone()).collect();
    let results = run_ec(&programs);

    let mut script = String::from("default(parisizemax, \"1G\");\n");
    script.push_str(MATRIX_PRELUDE);
    for (index, case) in cases.iter().enumerate() {
        if let Some(pari) = &case.pari {
            writeln!(
                script,
                "iferr(print({index}, \" \", {pari}), E, print({index}, \" error\"));"
            )
            .unwrap();
        }
    }
    let mut pari = vec![None; cases.len()];
    for line in run_gp(&script).lines() {
        if let Some((index, value)) = line.split_once(' ')
            && let Ok(index) = index.parse::<usize>()
        {
            pari[index] = Some(value.to_owned());
        }
    }

    let asked: Vec<usize> = (0..cases.len())
        .filter(|&index| cases[index].calc.is_some())
        .collect();
    let expressions: Vec<String> = asked
        .iter()
        .map(|&index| cases[index].calc.clone().unwrap())
        .collect();
    let mut calc = vec![None; cases.len()];
    for (index, answer) in asked.iter().zip(run_calc(&expressions)) {
        calc[*index] = Some(answer);
    }

    let mut failures = Vec::new();
    let (mut pari_checked, mut calc_checked) = (0, 0);
    for (index, case) in cases.iter().enumerate() {
        let shown = match &results[index] {
            Ok(value) => value.clone(),
            Err(message) => format!("error: {message}"),
        };
        if let Some(reference) = &pari[index] {
            pari_checked += 1;
            let agree = match &results[index] {
                Ok(value) => same_exact(value, reference),
                // No inverse exists, and both say so.
                Err(_) => reference == "none",
            };
            if !agree {
                failures.push(format!(
                    "{}: `{}` is {shown}, PARI/GP has {reference}",
                    case.name, case.program
                ));
            }
        }
        if let Some(reference) = &calc[index] {
            // Calc hands back what it cannot evaluate, such as
            // `perm(15, 17)`.
            let unevaluated = reference.contains('(') && reference.ends_with(')');
            if unevaluated && reference.starts_with(|c: char| c.is_ascii_lowercase()) {
                continue;
            }
            calc_checked += 1;
            if !matches!(&results[index], Ok(value) if same_exact(value, reference)) {
                failures.push(format!(
                    "{}: `{}` is {shown}, Emacs Calc has {reference}",
                    case.name, case.program
                ));
            }
        }
    }
    println!(
        "exact: {} cases, {pari_checked} checked against PARI/GP, {calc_checked} against Emacs Calc",
        cases.len()
    );
    assert!(
        pari_checked > cases.len() / 2,
        "PARI/GP answered too little"
    );
    assert!(
        calc_checked > cases.len() / 3,
        "Emacs Calc answered too little"
    );
    report("exact results differ", &failures);
}

// ---------------------------------------------------------------------
// Float results.

/// A real number, as typed and as PARI/GP reads it exactly.
struct Number {
    keys: String,
    pari: String,
    negative: bool,
}

fn decimal(negative: bool, digits: &str, exponent: i64) -> Number {
    let zero = digits.bytes().all(|b| b == b'0');
    let negative = negative && !zero;
    let sign = if negative { "_" } else { "" };
    let minus = if negative { "-" } else { "" };
    if exponent == 0 {
        Number {
            keys: format!("{sign}{digits}"),
            pari: format!("({minus}{digits})"),
            negative,
        }
    } else {
        Number {
            keys: format!("{sign}{digits}e{exponent}"),
            pari: format!("({minus}{digits}*10^({exponent}))"),
            negative,
        }
    }
}

struct Numbers<'a> {
    rng: &'a mut Rng,
    prec: u32,
    complex: f64,
}

impl Numbers<'_> {
    /// Up to `max_digits` digits, with the order between `low` and `high`.
    fn spread(&mut self, max_digits: u32, low: i64, high: i64) -> Number {
        let count = self.rng.range(1, i128::from(max_digits)) as u32;
        let digits = self.rng.digits(count);
        let exponent =
            self.rng.range(i128::from(low), i128::from(high)) as i64 - i64::from(count) + 1;
        let negative = self.rng.chance(0.3);
        decimal(negative, &digits, exponent)
    }

    fn of_kind(&mut self, kind: &str) -> Number {
        let prec = self.prec;
        match kind {
            "int" => {
                let n = self.rng.range(-50, 50);
                decimal(n < 0, &n.abs().to_string(), 0)
            }
            "dec" => self.spread(prec, -6, 6),
            "tiny" => self.spread(prec, -40, -7),
            "big" => self.spread(prec, 7, 40),
            // 1 plus or minus a digit in the last place typed.
            "near1" => {
                let places = self.rng.range(1, i128::from(prec) - 1) as usize;
                let last = self.rng.range(1, 9);
                let digits = if self.rng.chance(0.5) {
                    format!("1{}{last}", "0".repeat(places - 1))
                } else {
                    format!("{}{}", "9".repeat(places - 1), 10 - last)
                };
                let negative = self.rng.chance(0.5);
                decimal(negative, &digits, -(places as i64))
            }
            // Inside (-1, 1), zero included.
            "unit" => {
                let places = self.rng.range(1, i128::from(prec)) as u32;
                let digits = if self.rng.chance(0.03) {
                    "0".to_owned()
                } else {
                    self.rng.digits(places)
                };
                let negative = self.rng.chance(0.5);
                decimal(negative, &digits, -i64::from(places))
            }
            "fraction" => {
                let d = self.rng.range(2, 999);
                let mut n = self.rng.range(-5000, 5000);
                if n == 0 || gcd(n.abs(), d) != 1 {
                    n = d + 1;
                }
                Number {
                    keys: format!("{}:{d}", keys(n)),
                    pari: format!("({n}/{d})"),
                    negative: n < 0,
                }
            }
            other => unreachable!("no number of kind {other}"),
        }
    }

    fn real(&mut self) -> Number {
        let kind = self.rng.pick(&[
            "int", "dec", "dec", "dec", "near1", "tiny", "big", "unit", "unit", "fraction",
        ]);
        self.of_kind(kind)
    }

    /// A real that is not a fraction. `+ - * /` convert a fraction at the
    /// display precision before they meet a float, as Emacs Calc does, and
    /// PARI/GP keeps it exact: `439:438 0.9991 -` is `3.18310502e-3` here
    /// and `3.18310502283e-3` there.
    fn real_for_arithmetic(&mut self) -> Number {
        let kind = self
            .rng
            .pick(&["int", "dec", "dec", "near1", "tiny", "big", "unit"]);
        self.of_kind(kind)
    }

    /// `(keys, pari)` for a real or, some of the time, a complex number.
    fn argument(&mut self, allow_complex: bool, arithmetic: bool) -> (String, String) {
        if allow_complex && self.rng.chance(self.complex) {
            let re_kind = self.rng.pick(&["int", "dec", "unit", "near1"]);
            let im_kind = self.rng.pick(&["int", "dec", "unit", "tiny"]);
            let (re, im) = (self.of_kind(re_kind), self.of_kind(im_kind));
            return (
                format!("({},{})", re.keys, im.keys),
                format!("({}+{}*I)", re.pari, im.pari),
            );
        }
        let number = if arithmetic {
            self.real_for_arithmetic()
        } else {
            self.real()
        };
        (number.keys, number.pari)
    }
}

struct FloatCase {
    name: &'static str,
    program: String,
    pari: String,
    /// A vector or matrix result, judged element by element by `chkm`.
    matrix: bool,
}

/// `(name, keys, PARI template, angle goes in, angle comes out)`.
const UNARY: &[(&str, &str, &str, bool, bool)] = &[
    ("sqrt", "Q", "sqrt(X)", false, false),
    ("exp", "E", "exp(X)", false, false),
    ("ln", "L", "log(X)", false, false),
    ("log10", "H L", "log(X)/log(10)", false, false),
    ("exp10", "H E", "exp(X*log(10))", false, false),
    ("sin", "S", "sin(X)", true, false),
    ("cos", "C", "cos(X)", true, false),
    ("tan", "T", "tan(X)", true, false),
    ("asin", "I S", "asin(X)", false, true),
    ("acos", "I C", "acos(X)", false, true),
    ("atan", "I T", "atan(X)", false, true),
    ("sinh", "H S", "sinh(X)", false, false),
    ("cosh", "H C", "cosh(X)", false, false),
    ("tanh", "H T", "tanh(X)", false, false),
    ("asinh", "H I S", "asinh(X)", false, false),
    ("acosh", "H I C", "acosh(X)", false, false),
    ("atanh", "H I T", "atnh(X)", false, false),
    ("expm1", "f E", "expm1(X)", false, false),
    ("lnp1", "f L", "log1p(X)", false, false),
    ("fact", "!", "gamma(X+1)", false, false),
    ("recip", "&", "1/(X)", false, false),
    ("square", "I Q", "(X)^2", false, false),
    ("abs", "A", "abs(X)", false, false),
    ("arg", "G", "arg(X)", false, true),
];

/// `(name, keys, PARI template)`.
const BINARY: &[(&str, &str, &str)] = &[
    ("add", "+", "(X)+(Y)"),
    ("sub", "-", "(X)-(Y)"),
    ("mul", "*", "(X)*(Y)"),
    ("div", "/", "(X)/(Y)"),
    ("pow", "^", "((X)*1.)^(Y)"),
    ("log", "B", "log(X)/log(Y)"),
    ("atan2", "f T", "atan2r(X,Y)"),
    ("hypot", "f h", "sqrt((X)^2+(Y)^2)"),
    ("root", "I ^", "nrt(X,Y)"),
];

/// Matrix operations on floats. The determinant, the inverse, and `/` are
/// exact before the one rounding, so an ill-conditioned matrix is held to
/// the same 0.75 ulp as everything else. PARI/GP gets the entries as exact
/// rationals, so its answer is exact too.
const MATRIX: &[&str] = &[
    "matmul",
    "matvec",
    "matdet",
    "matinv",
    "matsolve",
    "matpow",
    "mattrace",
    "cross",
    "matctrn",
    "matnorm",
    "matabssqr",
    "matbig",
];

fn float_matrix(numbers: &mut Numbers, rows: usize, cols: usize) -> Matrix {
    let cells: Vec<Vec<Cell>> = (0..rows)
        .map(|_| (0..cols).map(|_| numbers.argument(true, false)).collect())
        .collect();
    Matrix::new(&cells)
}

fn float_vector(numbers: &mut Numbers, len: usize) -> Matrix {
    let cells: Vec<Cell> = (0..len).map(|_| numbers.argument(true, false)).collect();
    Matrix::flat(&cells)
}

fn matrix_case(numbers: &mut Numbers, name: &'static str) -> FloatCase {
    let prec = numbers.prec;
    let (program, pari) = match name {
        "matmul" => {
            let (r, k, c) = (
                size(numbers.rng, 4),
                size(numbers.rng, 4),
                size(numbers.rng, 4),
            );
            let (a, b) = (float_matrix(numbers, r, k), float_matrix(numbers, k, c));
            (
                format!("{} {} *", a.keys, b.keys),
                format!("{}*{}", a.pari, b.pari),
            )
        }
        "matvec" => {
            let (r, k) = (size(numbers.rng, 4), size(numbers.rng, 3) + 1);
            let a = float_matrix(numbers, r, k);
            if numbers.rng.chance(0.5) {
                let v = float_vector(numbers, k);
                (
                    format!("{} {} *", a.keys, v.keys),
                    format!("{}*{}~", a.pari, v.pari),
                )
            } else {
                let v = float_vector(numbers, r);
                (
                    format!("{} {} *", v.keys, a.keys),
                    format!("{}*{}", v.pari, a.pari),
                )
            }
        }
        "matdet" => {
            let n = size(numbers.rng, 5);
            let a = float_matrix(numbers, n, n);
            (format!("{} V D", a.keys), format!("matdet({})", a.pari))
        }
        "matinv" => {
            let n = size(numbers.rng, 4);
            let a = float_matrix(numbers, n, n);
            (format!("{} &", a.keys), format!("{}^(-1)", a.pari))
        }
        "matsolve" => {
            let n = size(numbers.rng, 4);
            let a = float_matrix(numbers, n, n);
            if numbers.rng.chance(0.5) {
                let b = float_vector(numbers, n);
                (
                    format!("{} {} /", b.keys, a.keys),
                    format!("matsolve({},{}~)", a.pari, b.pari),
                )
            } else {
                let cols = size(numbers.rng, 3);
                let b = float_matrix(numbers, n, cols);
                (
                    format!("{} {} /", b.keys, a.keys),
                    format!("{}^(-1)*{}", a.pari, b.pari),
                )
            }
        }
        "matpow" => {
            let n = size(numbers.rng, 3);
            let k = numbers.rng.range(-4, 9);
            let a = float_matrix(numbers, n, n);
            (
                format!("{} {} ^", a.keys, keys(k)),
                format!("{}^({k})", a.pari),
            )
        }
        "mattrace" => {
            let n = size(numbers.rng, 5);
            let a = float_matrix(numbers, n, n);
            (format!("{} V T", a.keys), format!("trace({})", a.pari))
        }
        "cross" => {
            let (a, b) = (float_vector(numbers, 3), float_vector(numbers, 3));
            (
                format!("{} {} V C", a.keys, b.keys),
                format!("crs({},{})", a.pari, b.pari),
            )
        }
        "matctrn" => {
            let (rows, cols) = (size(numbers.rng, 4), size(numbers.rng, 4));
            let a = float_matrix(numbers, rows, cols);
            (format!("{} V J", a.keys), format!("conj({}~)", a.pari))
        }
        "matnorm" => {
            let (rows, cols) = (size(numbers.rng, 4), size(numbers.rng, 4));
            let a = float_matrix(numbers, rows, cols);
            (format!("{} A", a.keys), format!("sqrt(norml2({}))", a.pari))
        }
        "matabssqr" => {
            let (rows, cols) = (size(numbers.rng, 4), size(numbers.rng, 4));
            let a = float_matrix(numbers, rows, cols);
            (format!("{} f A", a.keys), format!("norml2({})", a.pari))
        }
        // 6 by 6 to 9 by 9, past the 5 by 5 of the other cases, so the
        // minors grow and a scaling slip would show. PARI/GP inverts these
        // exactly, as rationals; 12 by 12 made the run take 25 s.
        "matbig" => {
            let n = numbers.rng.range(6, 9) as usize;
            let a = float_matrix(numbers, n, n);
            match numbers.rng.range(0, 2) {
                0 => (format!("{} V D", a.keys), format!("matdet({})", a.pari)),
                1 => (format!("{} &", a.keys), format!("{}^(-1)", a.pari)),
                _ => {
                    let b = float_vector(numbers, n);
                    (
                        format!("{} {} /", b.keys, a.keys),
                        format!("matsolve({},{}~)", a.pari, b.pari),
                    )
                }
            }
        }
        other => unreachable!("no matrix case for {other}"),
    };
    FloatCase {
        name,
        program: format!("{prec} p {program}"),
        pari,
        matrix: true,
    }
}

fn float_case(numbers: &mut Numbers) -> FloatCase {
    let prec = numbers.prec;
    let degrees = numbers.rng.chance(0.4);
    let mode = if degrees { "" } else { "m r " };
    let total = UNARY.len() + BINARY.len() + MATRIX.len();
    let choice = numbers.rng.range(0, total as i128 - 1) as usize;
    if let Some(name) = choice
        .checked_sub(UNARY.len() + BINARY.len())
        .and_then(|index| MATRIX.get(index))
    {
        return matrix_case(numbers, name);
    }

    if let Some(&(name, key, template, angle_in, angle_out)) = UNARY.get(choice) {
        let (mut typed, mut pari) = numbers.argument(name != "fact", false);
        if matches!(name, "exp" | "sinh" | "cosh" | "exp10" | "expm1") && numbers.rng.chance(0.7) {
            // Keep most of these in a range that does not overflow.
            let number = numbers.spread(prec, -3, 3);
            (typed, pari) = (number.keys, number.pari);
        }
        if name == "fact" {
            let number = numbers.spread(prec.min(6), -2, 2);
            (typed, pari) = (number.keys, number.pari);
        }
        if angle_in && degrees {
            pari = format!("({pari}*Pi/180)");
        }
        let mut expected = template.replace('X', &pari);
        if angle_out && degrees {
            expected = format!("({expected})*180/Pi");
        }
        return FloatCase {
            name,
            program: format!("{prec} p {mode}{typed} {key}"),
            pari: expected,
            matrix: false,
        };
    }

    let (name, key, template) = BINARY[choice - UNARY.len()];
    let ((x_keys, x_pari), (y_keys, y_pari)) = match name {
        "atan2" | "hypot" => {
            let (a, b) = (numbers.real(), numbers.real());
            ((a.keys, a.pari), (b.keys, b.pari))
        }
        "root" => {
            let kind = numbers.rng.pick(&["dec", "int", "big", "tiny", "unit"]);
            let mut radicand = numbers.of_kind(kind);
            let degree = numbers.rng.range(2, 60);
            if radicand.negative && degree % 2 == 0 {
                // An even root of a negative number is complex; `I ^` of an
                // odd one is the real root, which is what `nrt` computes.
                radicand.keys = radicand.keys.replacen('_', "", 1);
                radicand.pari = radicand.pari.replacen('-', "", 1);
            }
            (
                (radicand.keys, radicand.pari),
                (degree.to_string(), degree.to_string()),
            )
        }
        "pow" => {
            let base = numbers.argument(true, false);
            let exponent = match numbers.rng.range(0, 99) {
                0..35 => {
                    let n = numbers.rng.range(-300, 300);
                    (keys(n), format!("({n})"))
                }
                35..50 => {
                    let n = numbers.rng.range(1000, 10_000_000);
                    (n.to_string(), n.to_string())
                }
                _ => {
                    let number = numbers.spread(prec, -3, 2);
                    (number.keys, number.pari)
                }
            };
            (base, exponent)
        }
        "add" | "sub" | "mul" | "div" => {
            (numbers.argument(true, true), numbers.argument(true, true))
        }
        _ => (numbers.argument(true, false), numbers.argument(true, false)),
    };
    let mut expected = template.replace('X', &x_pari).replace('Y', &y_pari);
    if name == "atan2" && degrees {
        expected = format!("({expected})*180/Pi");
    }
    FloatCase {
        name,
        program: format!("{prec} p {mode}{x_keys} {y_keys} {key}"),
        pari: expected,
        matrix: false,
    }
}

/// What the screen shows, as a PARI/GP literal. A matrix stays a vector of
/// rows, and every `(re, im)` becomes `re + im*I`.
fn as_pari(shown: &str) -> String {
    let shown = shown.replace(':', "/");
    let mut out = String::new();
    let mut rest = shown.as_str();
    while let Some(open) = rest.find('(') {
        let close = open + rest[open..].find(')').expect("a complex number is closed");
        let (re, im) = rest[open + 1..close]
            .split_once(", ")
            .expect("a complex number has two parts");
        write!(out, "{}(({re})+({im})*I)", &rest[..open]).unwrap();
        rest = &rest[close + 1..];
    }
    format!("({out}{rest})")
}

/// PARI/GP helpers. `chk` prints the error of a result in thousandths of a
/// unit in the last place.
///
/// It prints `dropped` when a part that is about the precision below the
/// other was left out: the calculator drops such a part from a
/// transcendental result, as Emacs Calc does, and PARI/GP keeps it. A part
/// left out that is larger than that counts as a full error.
///
/// It prints `ok` for an exact `0` where PARI/GP has only round-off, which
/// is far below anything these arguments can produce: `sin(180)` in degrees
/// is `0` here and about `1e-150` there.
fn pari_prelude(prec: u32) -> String {
    format!(
        "default(realprecision, {digits}); default(parisizemax, \"2G\");\n\
         atan2r(y,x) = if(x==0&&y==0, 0, arg(x+y*I));\n\
         nrt(x,k) = if(x<0, -sqrtn(-x,k), sqrtn(x,k));\n\
         atnh(x) = if(imag(x)==0&&abs(x)>1, log1p(2/(abs(x)-1))/2*sign(x)-sign(x)*I*Pi/2, log((1+x)/(1-x))/2);\n\
         ulp(r,p) = 10.^(floor(log(abs(r))/log(10)) - p + 1);\n\
         c1(v,r,p,s) = if(abs(r) < s*10.^(-p-2), if(v==0, 0, abs(v-r)/(s*10.^(-p))), if(v==0, if(abs(r) < s*10.^(1-p), -1, 10^6), abs(v-r)/ulp(r,p)));\n\
         chk(id,v,r,p) = {{ my(a,b,s); r = r*1.; s = abs(r); if(s==0, print(id, if(v==0, \" ok\", \" nonzero\")); return);\n\
           if(v==0 && s < 10.^(-3*p-100), print(id, \" ok\"); return);\n\
           a = c1(real(v),real(r),p,s); b = c1(imag(v),imag(r),p,s);\n\
           if(a<0 || b<0, print(id, \" dropped\"), print(id, \" ulp \", round(1000*max(a,b)))); }}\n",
        digits = prec * 4 + 150
    )
}

enum Verdict {
    /// Error in units of the last place.
    Ulp(f64),
    Dropped,
    /// Both programs refuse, or only PARI/GP does.
    Skipped,
    Wrong(String),
}

fn float_run(
    prec: u32,
    cases: usize,
    complex: f64,
    rng: &mut Rng,
) -> (Vec<FloatCase>, Vec<Verdict>) {
    let mut numbers = Numbers { rng, prec, complex };
    let cases: Vec<FloatCase> = (0..cases).map(|_| float_case(&mut numbers)).collect();
    let programs: Vec<String> = cases.iter().map(|case| case.program.clone()).collect();
    let results = run_ec(&programs);

    let mut script = pari_prelude(prec);
    script.push_str(MATRIX_PRELUDE);
    for (index, (case, result)) in cases.iter().zip(&results).enumerate() {
        let pari = &case.pari;
        let check = if case.matrix { "chkm" } else { "chk" };
        match result {
            Ok(shown) => writeln!(
                script,
                "iferr({check}({index},{},{pari},{prec}), E, print({index}, \" refused\"));",
                as_pari(shown)
            ),
            Err(_) => writeln!(
                script,
                "iferr(my(r=1.*({pari})); print({index}, \" value\"), E, print({index}, \" refused\"));"
            ),
        }
        .unwrap();
    }

    let mut verdicts: Vec<Verdict> = (0..cases.len())
        .map(|_| Verdict::Wrong("PARI/GP printed nothing".to_owned()))
        .collect();
    for line in run_gp(&script).lines() {
        let mut words = line.split(' ');
        let Some(index) = words.next().and_then(|word| word.parse::<usize>().ok()) else {
            continue;
        };
        if index >= cases.len() {
            continue;
        }
        verdicts[index] = match (words.next(), &results[index]) {
            (Some("ok"), _) => Verdict::Ulp(0.0),
            (Some("ulp"), _) => {
                let thousandths: f64 = words
                    .next()
                    .and_then(|w| w.parse().ok())
                    .unwrap_or(f64::MAX);
                Verdict::Ulp(thousandths / 1000.0)
            }
            (Some("dropped"), _) => Verdict::Dropped,
            (Some("shape"), _) => Verdict::Wrong("PARI/GP has another shape".to_owned()),
            // PARI/GP refuses a singular matrix, and so must the calculator.
            (Some("refused"), Ok(_)) if cases[index].matrix => {
                Verdict::Wrong("PARI/GP refuses it".to_owned())
            }
            (Some("refused"), _) => Verdict::Skipped,
            (Some("nonzero"), _) => Verdict::Wrong("PARI/GP has exactly 0".to_owned()),
            // The calculator refused and PARI/GP has a value. An exact
            // power that would not fit is an overflow by design, and an
            // exact 90 degrees has no tangent where PARI has round-off.
            // Neither excuses a matrix.
            (Some("value"), Err(message))
                if !cases[index].matrix
                    && (message.contains("overflow")
                        || message.contains("tangent is undefined")) =>
            {
                Verdict::Skipped
            }
            (Some("value"), Err(message)) => {
                Verdict::Wrong(format!("{message}, and PARI/GP has a value"))
            }
            (other, _) => Verdict::Wrong(format!("unreadable PARI/GP line {other:?}")),
        };
    }
    (cases, verdicts)
}

#[test]
#[ignore = "needs PARI/GP on the PATH"]
fn float_results_match_pari() {
    // (precision, cases, share of complex arguments)
    let runs = [
        (12, 8000, 0.3),
        (5, 1500, 0.3),
        (20, 2000, 0.3),
        (30, 2000, 0.3),
        (100, 600, 0.3),
        (200, 150, 0.3),
        (12, 4000, 1.0),
        (30, 1000, 1.0),
    ];
    let mut rng = Rng::new(seed());
    let mut failures = Vec::new();
    let (mut checked, mut dropped, mut skipped, mut worst) = (0usize, 0usize, 0usize, 0.0f64);
    let (mut matrices, mut worst_matrix) = (0usize, 0.0f64);
    for (prec, count, complex) in runs {
        let (cases, verdicts) = float_run(prec, scaled(count), complex, &mut rng);
        for (case, verdict) in cases.iter().zip(verdicts) {
            match verdict {
                Verdict::Ulp(error) => {
                    checked += 1;
                    worst = worst.max(error);
                    if case.matrix {
                        matrices += 1;
                        worst_matrix = worst_matrix.max(error);
                    }
                    if error > MAX_ULP {
                        failures.push(format!(
                            "{}: `{}` is {error:.3} ulp from PARI/GP `{}`",
                            case.name, case.program, case.pari
                        ));
                    }
                }
                Verdict::Dropped => dropped += 1,
                Verdict::Skipped => skipped += 1,
                Verdict::Wrong(why) => {
                    failures.push(format!("{}: `{}`: {why}", case.name, case.program));
                }
            }
        }
    }
    println!(
        "float: {checked} results checked, worst {worst:.3} ulp, {dropped} with a tiny part \
         dropped, {skipped} refused by PARI/GP or too large"
    );
    println!("float: {matrices} of them vectors and matrices, worst {worst_matrix:.3} ulp");
    assert!(checked > 1000, "PARI/GP answered too little");
    report("float results differ", &failures);
}
