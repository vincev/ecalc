# ecalc

Terminal RPN calculator in the shape of GNU Emacs Calc. Vectors and
matrices are in, as in Calc. Algebra and calculus are out of scope (use a
CAS for those).

Keys and their help are in `src/docs.rs` (`BINDINGS` and `HELP`). How each
key behaves in detail is in [docs/design.md](docs/design.md): read the
section for a key or a file before changing it, and update it after.

## Run and test

```sh
cargo test
cargo run
```

`cargo test` does not open a terminal. `cargo run` is the full-screen UI.
The binary is `ec`. Quit with `q`.

`ec --version` prints the version. `ec -e` (`--eval`) evaluates one RPN
string and prints the top of the stack. No arguments still opens the screen.

## Emacs Calc

To check an exact result against GNU Emacs Calc, ask Calc in batch mode.
This is a reference. `cargo test` does not need Emacs. `calc-eval` reads
algebraic syntax, not these RPN keys. A fraction is `n:d`. Fraction mode
is off, so `/` produces a float.

```sh
emacs -Q --batch -l calc -eval '(progn (princ (calc-eval "10 \\ 3")) (terpri) (princ (calc-eval "10 % 3")) (terpri))' 2>&1
```

That prints `3`, then `1`. `12 \ 12:7` is `7`. `12 \ (12/7)` is `6`, because
Calc divides the float and then floors. A large power prints `Working...`
lines on stderr. The value is on stdout. Do not match transcendentals
digit for digit.

The Calc source ships with Emacs, gzipped (`calc-comb.el.gz`,
`calc-arith.el.gz`, `calc-mtx.el.gz`, `calc-vec.el.gz`, key bindings in
`calc-ext.el.gz`). Read it with `zcat`
or `zgrep`. The path changes with each Emacs upgrade, so look it up:

```sh
emacs -Q --batch -eval '(princ (locate-library "calc-comb.el"))'
```

## PARI/GP

PARI/GP is the reference for the digits of a float result. Emacs Calc is
the reference for what a key does and for exact results. At 12 digits Calc
is itself off in the last digits of a large power (`1.0000001^2000000`,
`2.^10000000`) and of an inverse hyperbolic, so do not copy a float from
Calc into a test. Ask PARI at 30 digits and round to 12.

```sh
command gp -q <<'EOF'
default(realprecision, 30);
print(1.000001^1000000);
print(acos(0.999999999999) * 180 / Pi);
EOF
```

That prints `2.71828046931937688381979970845`, then
`8.10284684541462986323391069816 E-5`. PARI works in radians. Run it as
`command gp`, which skips aliases: some shells alias `gp` to `git push`.
Where the two disagree on meaning, the key follows Calc: `_8 3 I ^` is
`-2` (Calc's `nroot`), where PARI's `sqrtn(-8, 3)` is complex.

## Reference tests

`tests/reference.rs` compares random cases with PARI/GP and Emacs Calc. It
needs `gp` and `emacs` on the `PATH`, so both tests are ignored and plain
`cargo test` (and CI) skips them. Run them after touching anything numeric:

```sh
cargo test --release --test reference -- --ignored --nocapture
```

They cover most numeric keys: exact results must match, and a float result
may be 0.75 of a unit in the last place from PARI/GP. `EC_REF_SEED=7` picks
another sequence and `EC_REF_SCALE=10` runs ten times the cases. A failure
prints the RPN program for `ec -e`. Differences that are deliberate are
skipped in the code, with the reason.

## Releasing

The crate is `ecalc` on crates.io. The user publishes; do not run
`cargo publish` without `--dry-run`.

1. Bump the patch version in `Cargo.toml` with the first change after a
   release, not on every commit. A lock-file update alone does not need one.
2. Now and then, and before a release, run `cargo update`. It stays inside
   the ranges in `Cargo.toml` (`num-bigint` stays at 0.4.8) and picks
   versions that build on `rust-version` (1.89). Then run `cargo test`, the
   reference tests above, and `cargo clippy --all-targets`, and commit
   `Cargo.lock` on its own.
3. Run `cargo publish --dry-run` on a clean tree. It packages and builds the
   crate without uploading, warns about a yanked package in `Cargo.lock`
   (fix it with `cargo update -p <name>`), and says when the version is
   already on crates.io.

## Layout

- `src/float.rs` — decimal floats (`BigInt` mantissa, base-10 exponent). Precision is significant digits, default 12. `+ - * /`, sqrt, exp, ln, sin/cos/tan, inverse trig.
- `src/value.rs` — `Int` / `Rat` / `Float` / rectangular complex / integer modulo forms / vectors. Promotion, powers, roots, trig in degrees or radians.
- `src/vector.rs` — element-by-element mapping (`map1`, `map2`), what Calc means by `*`, `/`, `^`, `A`, `I Q`, `f A`, `&` on a whole vector, and the vector commands: sort, find, grade, histogram, build, element.
- `src/matrix.rs` — matrices: product, exact determinant, inverse, and `/` (fraction-free elimination on integers), integer powers, transpose, trace, identity, cross product, and the work budget.
- `src/cplx.rs` — complex kernels on decimal floats: `ln`, `ln1p`, `expm1`, `tan`, `tanh`, and the six inverse functions, with `refine`, which widens the working precision until both parts settle.
- `src/bits.rs` — the bitwise `b` keys: and, or, xor, diff, not, clip, shifts, and rotation, clipped to the word size, as Calc's `calc-bin.el`.
- `src/comb.rs` — gcd, factorial, choose, Stirling numbers, primes, factoring, modular inverse, Chinese remainder.
- `src/random.rs` — random numbers and shuffles. Every draw goes through `random::fill`, which is seeded in tests.
- `src/consts.rs` — physics constants (HP 35s / CODATA 1998), plus Earth, the Sun, the Moon, and the astronomical unit. `K` lists them.
- `src/parse.rs` — entry syntax.
- `src/radix.rs` — printing values: radix, grouping, two's complement, vectors.
- `src/engine.rs` — stack, undo, modes, operations.
- `src/app.rs` — key mapping. Test this without a tty.
- `src/docs.rs` — the help text of every key (`BINDINGS`) and the shortcut list (`HELP`).
- `src/error.rs` — error messages.
- `src/ui.rs`, `src/main.rs` — arguments (`clap`) and the ratatui screen.
- `tests/reference.rs` — random comparison with PARI/GP and Emacs Calc, ignored by default.
- `tests/readme.rs` — runs every `$ ec -e '...'` line of the README (the Shell section and the Examples) and compares the line after it. An example that changes output fails `cargo test`, so add new examples in that form.
- `docs/design.md` — how each key behaves and why. Read its section before changing one.

## Adding a key

1. Look the key up in Calc's source and follow it: same key, same meaning,
   same argument order. Write a deliberate difference into `docs/design.md`.
2. A key that needs a number takes it from the stack (`12 p`, `8 b w`,
   `3 v p`, `2 @`), never from a prompt, so it works the same in `ec -e`.
   ec has no `C-u`. Only variable names are prompts.
3. Add an `Engine` method through one of these:
   - `unary` / `binop`: element by element through vectors. A modulo form
     is an error, so a new operation cannot take one by accident.
   - `unary_mod` / `binop_mod`: the same, for an operation that takes them.
   - `unary_whole` / `binop_whole`: the operation sees a vector whole.
   - `unary_mapped` / `binop_mapped`: whole, or each element under `V M`.
   - `binop_unmapped`: whole, and `V M`, `V R`, and `V U` are ignored.

   They check the result, commit it as one undo step, log it in the trail,
   and leave the stack as it was on an error.
4. Add the key to `dispatch` or `press_prefix` in `src/app.rs`, with
   `either` or `by_flags` for its `I` and `H` forms.
5. Add its page to `BINDINGS` and its place to `HELP` in `src/docs.rs`. Run
   the examples you put in the text.
6. Test it in `src/app.rs`, with values checked against Calc, and add it to
   `tests/reference.rs` (`UNARY`, `BINARY`, `MATRIX`, or `exact_case`).
7. Add a README example when it is worth showing. `cargo test` runs them.

## Rules that prevent mistakes

- Keep `num-bigint` at 0.4.8 (`num-rational` 0.4 needs that major).
- Do not polish add, sub, mul, or div. `(1/3)*3` can display as `0.999…`, and `sqrt(2)^2` as `1.999…`.
- Integers and fractions stay exact, and floats are decimal (`0.1 + 0.2` is
  `0.3`). The default precision is 12 digits.
- Round once, at the end. Do not multiply floats at the display precision in
  a loop: `DecFloat::powi` and `cplx::refine` carry guard digits.
- Complex functions go through `src/cplx.rs`, not through `ln`, `sqrt`, and
  `*` at the display precision.
- `+ - * /` of a fraction and a float round the fraction to the display
  precision first, as Calc does. PARI/GP keeps it exact.
- Determinants, inverses, and matrix `/` are exact until one final rounding,
  and stop with `overflow` past a work budget. Do not eliminate in floats.
- Nothing can be interrupted, and undo keeps up to 100 stacks. Give anything
  that can grow or run long a limit that ends in `overflow`
  (`vector::MAX_INDEX`, `MAX_HELD_BYTES`, `MAX_DEPTH`, `matrix::Budget`).
- Do not print a mantissa to count its digits: that is quadratic.
- Check transcendentals against PARI/GP, never against Calc's digits. Values
  that once came out wrong are in `numeric_results_match_pari` in
  `src/app.rs`; keep it green.
- The screen test in `src/ui.rs` uses ratatui's `TestBackend`. The UI is not
  tested in a live terminal.

## Not in this version

Algebraic entry (`'`), formulas, Calc's other `v` and `V` commands (the LU decomposition `V L`, the norms `v n` and `V N`, `v d`, `v c`, the Kronecker product, the set operations other than `V +`), Calc's other `b` commands (`b u` and `b p` to unpack and pack bits, and the financial keys `b F`, `b P`, `b M` and the rest), modulo forms as bitwise arguments, a matrix shown on several rows, a real power or a function of a matrix as a matrix (`Q` and `E` go element by element), real moduli, units, dates, HMS, the trail window and its other `t` commands, numeric prefixes (`C-u`), polar display, infinities.
