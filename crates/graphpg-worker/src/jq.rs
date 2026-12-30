//! jq expressions of workflows, run in this process by `jaq`.
//!
//! They come from the configuration, but work on data from anywhere. So there is no access to the
//! environment (secrets), to standard error or to `halt`, and JSON inside a text may only be nested
//! as deep as `serde_json` allows: `jaq` reads it recursively and would overflow the stack.
//!
//! An overflow ends the whole process, and an expression without an end holds its thread for ever.
//! So whatever can repeat (functions, `reduce`, `foreach`, and loops such as `until`) calls [`guard`]
//! each time, which ends the expression with an error instead.
//!
//! The same goes for memory: too much of it stops the whole computer, not only this process. Wherever
//! something can grow, [`check`] looks at the size of the value and at what the expression uses in
//! total (see [`crate::memory`]). A single function must not get past that either: those that make
//! many values of one text, such as `gsub`, are only called if the result will fit.

use jaq_core::load::lex::{StrPart, Tok, Token};
use jaq_core::load::parse::{BinaryOp, Def, Pattern, Term};
use jaq_core::load::{Arena, File, Lexer, Loader};
use jaq_core::ops::Math;
use jaq_core::path::{Part, Path};
use jaq_core::{data, native, Bind, Compiler, Ctx, Error as JqError, Vars};
use jaq_json::{read, Num, Val};
use serde_json::Value;
use std::cell::Cell;

use crate::memory;

type Data = data::JustLut<Val>;

const MAX_DEPTH: usize = 128;

/// `jaq` calls itself for each part of an expression, up to 11 KB of stack for each in a debug
/// build. A stack that is too small ends the whole process, so an expression gets one of its size.
const STACK_OF_TOKEN: usize = 16 << 10;
const STACK: usize = 256 << 10;
/// Names, operators, numbers, texts, and the escapes such as `\n` inside them.
const MAX_TOKENS: usize = 20_000;
/// More stack for expressions that repeat something: enough for functions that call themselves some
/// thousand times. Memory is only taken when it is used.
const STACK_OF_LOOPS: usize = if cfg!(debug_assertions) { 128 } else { 64 } << 20;
// In tests, limits are so small that no test needs much memory, also if a limit does not work
const MAX_STEPS: usize = if cfg!(test) { 100_000 } else { 1_000_000 };
/// Of lists and objects that the expression goes through.
const MAX_ITEMS: usize = if cfg!(test) { 200_000 } else { 10_000_000 };
/// For expressions with functions that take arguments. Each call can wrap the arguments of the one
/// before, and `jaq` frees them by calling itself.
const MAX_CALLS: usize = if cfg!(test) { 20_000 } else { 200_000 };
/// How deep a value may be nested while an expression works on it.
const MAX_WORKING_DEPTH: usize = 1_000;
/// Of one text or list, in bytes.
const MAX_SIZE: usize = if cfg!(test) { 1 } else { 64 } << 20;
/// Of all that the expression holds at a time, in bytes.
const MAX_MEMORY: usize = if cfg!(test) { 8 } else { 256 } << 20;
/// Of a regular expression, each with its groups. One takes about 2.4 KB.
const MAX_MATCHES: usize = if cfg!(test) { 1_000 } else { 100_000 };
const TOO_BIG: &str = "a value is too big: more than 64 MB";
const TOO_MUCH: &str = "it needs too much memory: more than 256 MB";
/// Of a number, in bits: multiplying long ones is slow.
const MAX_BITS: u64 = if cfg!(test) { 1 << 12 } else { 1 << 20 };
/// Functions of `jaq` that make a lot of a little: renamed, and called by [`CHECKED`].
const GROWING: [(&str, &str); 6] = [
    ("matches", "_matches"),
    ("split_matches", "_split_matches"),
    ("split_", "_split_"),
    ("explode", "_explode"),
    ("indices", "_indices"),
    ("tojson", "_tojson"),
];
const CHECKED: &str = r"def _step: if _guard then . else . end;
def _item: if _guard_item then . else . end;
def _recurse: _step | ., (.[]? | _recurse);
def matches($re; $flags): _fits_matches($re; $flags) | _matches($re; $flags);
def split_matches($re; $flags): _fits_matches($re; $flags) | _split_matches($re; $flags);
def split_($re; $flags): _fits_matches($re; $flags) | _split_($re; $flags);
def explode: _fits_letters | _explode;
def indices($x): _fits_letters | _indices($x);
def tojson: _fits_printed | _tojson;
";
/// The loops of `jaq`, with a guard.
const LOOPS: &str = r"def _range($a; $b; $c): range($a; $b; $c);
def range($a; $b; $c): _range($a; $b; $c) | _step;
def range($a; $b): range($a; $b; 1);
def range($b): range(0; $b; 1);
def repeat(f): def rec: _step | f, rec; rec;
def recurse(f): def rec: _step | ., (f | rec); rec;
def recurse: recurse(.[]?);
def recurse(f; cond): recurse(f | select(cond));
def while(cond; update): def rec: _step | if cond then ., (update | rec) else empty end; rec;
def until(cond; update): def rec: _step | if cond then . else update | rec end; rec;
def combinations: .[][] |= [.] | reduce .[] as $a ([]; _step | . + $a[]);
def combinations($n): [limit($n; repeat(.))] | combinations;
";

struct Guard {
    steps_left: Cell<usize>,
    items_left: Cell<usize>,
    /// What the thread used at the start.
    memory: Cell<isize>,
    /// What the expression needs between two steps.
    stack: Cell<usize>,
    /// How often to look at the depth of the value: a long expression can nest it a lot in a step.
    every: Cell<usize>,
}

thread_local! {
    static GUARD: Guard = const {
        Guard { steps_left: Cell::new(0), items_left: Cell::new(0), memory: Cell::new(0), stack: Cell::new(0), every: Cell::new(1) }
    };
}

const EXCLUDED: [&str; 7] = [
    "env",
    "halt",
    "halt_error",
    "stderr",
    "stderr_empty",
    "debug",
    "debug_empty",
];

pub struct Program {
    filter: jaq_core::Filter<Data>,
    tokens: usize,
    max_steps: usize,
}

impl Program {
    pub fn compile(code: &str) -> Result<Self, String> {
        if code.trim().is_empty() {
            return Err("it is empty".to_string());
        }
        let too_long =
            || format!("it is too long: more than {MAX_TOKENS} names, signs and escapes");
        // Only brackets nest, and those in texts count too: too much stack does no harm
        let brackets = code.bytes().filter(|b| b"([{".contains(b)).count();
        if brackets > MAX_TOKENS * 4 {
            return Err(too_long());
        }
        let tokens = with_stack(STACK + brackets * STACK_OF_TOKEN / 4, || {
            let tokens = Lexer::new(code).lex().ok()?;
            let mut places = Vec::new();
            let functions = names(&tokens);
            steps(&tokens, code, &functions, &mut places);
            let max_steps = if functions.is_empty() {
                MAX_STEPS
            } else {
                MAX_CALLS
            };
            Some((count(&tokens), max_steps, places))
        });
        let (tokens, max_steps, mut places) = tokens.ok_or("it is not a valid jq expression")?;
        if tokens > MAX_TOKENS {
            return Err(too_long());
        }
        let stack = STACK + (tokens + places.len() * 2) * STACK_OF_TOKEN;
        places.sort_unstable();
        let mut guarded = LOOPS.to_string();
        let mut from = 0;
        for place in places {
            guarded += &code[from..place];
            guarded += " _step | ";
            from = place;
        }
        guarded += &code[from..];
        let filter = with_stack(stack + STACK_OF_LOOPS, || Self::filter(&guarded))?;
        Ok(Self {
            filter,
            tokens,
            max_steps,
        })
    }

    fn filter<'c>(code: &'c str) -> Result<jaq_core::Filter<Data>, String> {
        let checks = jaq_core::load::parse(CHECKED, |parser| parser.defs())
            .ok_or("the checks are not valid")?;
        let defs = checks
            .into_iter()
            .chain(jaq_core::defs())
            .chain(jaq_std::defs())
            .chain(jaq_json::defs())
            .filter(|def| !EXCLUDED.contains(&def.name))
            .map(|def| -> Def<&'c str> { limited_def(def) });
        let fromjson: native::Filter<jaq_core::RunPtr<Data>> =
            ("fromjson", Box::new([]) as Box<[Bind]>, |cv| {
                let text = match cv.1.try_as_utf8_bytes_owned() {
                    Ok(text) => text,
                    Err(err) => return Box::new(std::iter::once(Err(err.into()))),
                };
                // `{"a":0},` takes 25 times its length
                if let Err(err) = check(text.len().saturating_mul(8)) {
                    return native::bome(Err(JqError::str(err)));
                }
                if depth(&text) > MAX_DEPTH {
                    let err = JqError::str("cannot parse JSON: it is nested too deep");
                    return Box::new(std::iter::once(Err(err.into())));
                }
                let mut values = Vec::new();
                for value in read::parse_many(&text) {
                    match value {
                        Ok(value) => values.push(Ok(value)),
                        // The reader would repeat the error forever
                        Err(err) => {
                            let err = JqError::str(format!("cannot parse JSON: {err}"));
                            values.push(Err(err.into()));
                            break;
                        }
                    }
                }
                Box::new(values.into_iter())
            });
        let funs = jaq_core::funs()
            .chain(jaq_std::funs())
            .chain(jaq_json::funs())
            .filter(|(name, ..)| !EXCLUDED.contains(name) && *name != "fromjson")
            .map(|(name, args, run)| {
                let growing = GROWING.iter().find(|(growing, _)| *growing == name);
                (growing.map_or(name, |(_, renamed)| renamed), args, run)
            })
            .chain([
                native::run::<Data>(fromjson),
                native::run::<Data>(("_guard", native::v(0), |cv| {
                    checked(guard(&cv.1), || Ok(Val::Bool(true)))
                })),
                native::run::<Data>(("_guard_item", native::v(0), |_| {
                    checked(guard_item(), || Ok(Val::Bool(true)))
                })),
                native::run::<Data>((PLUS, native::v(2), |mut cv| {
                    let right = cv.0.pop_var();
                    let left = cv.0.pop_var();
                    // Nothing else may hold the value: then `+` can add to it and does not copy it
                    drop(cv);
                    let bytes = size(&left).saturating_add(size(&right));
                    checked(check(bytes), || left + right)
                })),
                native::run::<Data>((TIMES, native::v(2), |mut cv| {
                    let right = cv.0.pop_var();
                    let left = cv.0.pop_var();
                    checked(check(size_of_product(&left, &right)), || left * right)
                })),
                native::run::<Data>((DIVIDED, native::v(2), |mut cv| {
                    let right = cv.0.pop_var();
                    let left = cv.0.pop_var();
                    checked(check(size_of_parts(&left, &right)), || left / right)
                })),
                native::run::<Data>((FITS, native::v(0), |cv| {
                    checked(check(size(&cv.1)), || Ok(cv.1))
                })),
                native::run::<Data>((PRINTS, native::v(0), |cv| {
                    checked(check(printed(&cv.1)), || Ok(cv.1))
                })),
                native::run::<Data>(("_fits_letters", native::v(0), |cv| {
                    let bytes = match &cv.1 {
                        Val::TStr(text) | Val::BStr(text) => text.len() * size_of::<Val>(),
                        _ => 0,
                    };
                    checked(check(bytes), || Ok(cv.1))
                })),
                native::run::<Data>(("_fits_matches", native::v(2), |mut cv| {
                    let flags = cv.0.pop_var();
                    let regex = cv.0.pop_var();
                    let fits = match too_many_matches(&cv.1, &regex, &flags) {
                        true => Err("a regular expression matches too often"),
                        false => check(0),
                    };
                    checked(fits, || Ok(cv.1))
                })),
            ]);
        let term = jaq_core::load::parse(code, |parser| parser.term())
            .ok_or("it is not a valid jq expression")?;
        let main = Def {
            name: MAIN,
            args: Vec::new(),
            body: limited(term),
        };
        let arena = Arena::default();
        let modules = Loader::new(defs.chain([main]))
            .load(
                &arena,
                File {
                    code: MAIN,
                    path: (),
                },
            )
            .map_err(|_| "it is not a valid jq expression".to_string())?;
        Compiler::default()
            .with_funs(funs)
            .compile(modules)
            .map_err(|errors| {
                let unknown: Vec<String> = errors
                    .iter()
                    .flat_map(|(_, errors)| errors)
                    .map(|(name, kind)| format!("unknown {} `{name}`", kind.as_str()))
                    .collect();
                unknown.join(", ")
            })
    }

    /// The one value the expression makes of `input`.
    pub fn run(&self, input: &Value) -> Result<Value, String> {
        let stack = STACK + self.tokens * STACK_OF_TOKEN;
        GUARD.with(|guard| {
            guard.steps_left.set(self.max_steps);
            guard.items_left.set(MAX_ITEMS);
            guard.memory.set(memory::used());
            guard.stack.set(stack);
            guard.every.set((4096 / self.tokens).clamp(1, 256));
        });
        with_stack(stack + STACK_OF_LOOPS, || self.evaluate(input))
    }

    fn evaluate(&self, input: &Value) -> Result<Value, String> {
        let input =
            read::parse_single(input.to_string().as_bytes()).map_err(|err| err.to_string())?;
        let ctx = Ctx::<Data>::new(&self.filter.lut, Vars::new([]));
        let mut outputs = self.filter.id.run((ctx, input));
        let first = outputs
            .next()
            .ok_or("the expression has no result; use `null` or `[...]` for none")?;
        let value = first.map_err(|exn| {
            exn.get_err()
                .map_or_else(|_| "the expression was aborted".into(), |e| e.to_string())
        })?;
        if outputs.next().is_some() {
            return Err("the expression has several results; put it in `[...]` for a list".into());
        }
        if deeper_than(&value, MAX_DEPTH - 1) {
            return Err("the result is nested too deep".into());
        }
        check(printed(&value))?;
        serde_json::from_str(&value.to_string())
            .map_err(|err| format!("the result is not valid JSON: {err}"))
    }
}

/// Runs `f` with at least `bytes` of stack, on a new one if there is less left on this one.
fn with_stack<T>(bytes: usize, f: impl FnOnce() -> T) -> T {
    stacker::maybe_grow(bytes, bytes, f)
}

/// Called whenever an expression repeats something.
fn guard(value: &Val) -> Result<(), &'static str> {
    GUARD.with(|guard| {
        let Some(steps) = guard.steps_left.get().checked_sub(1) else {
            return Err("it takes too many steps, or does not end");
        };
        guard.steps_left.set(steps);
        if stacker::remaining_stack().is_some_and(|left| left < guard.stack.get()) {
            return Err("a function calls itself too often");
        }
        check(size(value))?;
        if steps % guard.every.get() == 0 && deeper_than(value, MAX_WORKING_DEPTH) {
            return Err("a value is nested too deep");
        }
        Ok(())
    })
}

/// Called for each item of a list or object that an expression goes through.
fn guard_item() -> Result<(), &'static str> {
    GUARD.with(|guard| {
        let left = guard.items_left.get().checked_sub(1);
        guard
            .items_left
            .set(left.ok_or("it goes through too many items")?);
        check(0)
    })
}

/// Whether there is room for a value of this size.
fn check(bytes: usize) -> Result<(), &'static str> {
    if bytes > MAX_SIZE {
        return Err(TOO_BIG);
    }
    let used = memory::used().wrapping_sub(GUARD.with(|guard| guard.memory.get()));
    if used.max(0) as usize + bytes > MAX_MEMORY {
        return Err(TOO_MUCH);
    }
    Ok(())
}

fn checked<'a>(
    check: Result<(), &'static str>,
    run: impl FnOnce() -> Result<Val, JqError<Val>>,
) -> jaq_core::ValXs<'a, Val> {
    native::bome(check.map_err(JqError::str).and_then(|()| run()))
}

fn deeper_than(value: &Val, limit: usize) -> bool {
    let mut left = vec![(value, 1)];
    let mut seen = 0;
    while let Some((value, depth)) = left.pop() {
        // Lists that hold the same list many times: as good as endless
        seen += 1;
        if seen > MAX_SIZE / size_of::<Val>() {
            return true;
        }
        let nested = |value: &&Val| matches!(value, Val::Arr(_) | Val::Obj(_));
        if depth > limit && nested(&value) {
            return true;
        }
        match value {
            Val::Arr(items) => {
                left.extend(items.iter().filter(nested).map(|item| (item, depth + 1)));
            }
            Val::Obj(items) => {
                let items = items.iter().flat_map(|(key, value)| [key, value]);
                left.extend(items.filter(nested).map(|item| (item, depth + 1)));
            }
            _ => {}
        }
    }
    false
}

// The checks inside an expression. Those with `!` cannot be written.
const MAIN: &str = "_main";
const PLUS: &str = "!plus";
const TIMES: &str = "!times";
const DIVIDED: &str = "!divided";
const FITS: &str = "!fits";
const PRINTS: &str = "_fits_printed";

/// About the bytes of a value, without what is inside its items.
fn size(value: &Val) -> usize {
    match value {
        Val::TStr(text) | Val::BStr(text) => text.len(),
        Val::Arr(items) => items.len() * size_of::<Val>(),
        Val::Obj(items) => items.len() * 2 * size_of::<Val>(),
        _ => 0,
    }
}

/// About the bytes of a value as JSON. Stops counting when it is too big.
fn printed(value: &Val) -> usize {
    let mut left = vec![value];
    let mut bytes = 0;
    while let Some(value) = left.pop() {
        bytes += match value {
            Val::TStr(text) | Val::BStr(text) => text.len(),
            Val::Num(Num::BigInt(number)) => number.bits() as usize / 3,
            _ => 1,
        };
        if bytes > MAX_SIZE {
            break;
        }
        match value {
            Val::Arr(items) => left.extend(items.iter()),
            Val::Obj(items) => left.extend(items.iter().flat_map(|(key, value)| [key, value])),
            _ => {}
        }
    }
    bytes
}

/// 0 where the product is not bigger than its parts.
fn size_of_product(left: &Val, right: &Val) -> usize {
    match (left, right) {
        (Val::Num(Num::BigInt(left)), Val::Num(Num::BigInt(right)))
            if left.bits() + right.bits() > MAX_BITS =>
        {
            usize::MAX
        }
        (Val::TStr(text) | Val::BStr(text), Val::Num(number))
        | (Val::Num(number), Val::TStr(text) | Val::BStr(text)) => match number {
            Num::Int(times) => text.len().saturating_mul((*times).max(0) as usize),
            Num::BigInt(_) if number > &Num::Int(0) => text.len().saturating_mul(usize::MAX),
            _ => 0,
        },
        _ => 0,
    }
}

/// Of the texts that `left / right` makes: each takes about 64 bytes, however short it is.
fn size_of_parts(left: &Val, right: &Val) -> usize {
    let (Val::TStr(text) | Val::BStr(text), Val::TStr(by) | Val::BStr(by)) = (left, right) else {
        return 0;
    };
    let parts = match by.len() {
        0 => text.len(),
        _ if text.len() * 64 <= MAX_SIZE => 0,
        length => text.windows(length).filter(|part| part == &&by[..]).count(),
    };
    parts * 64
}

fn too_many_matches(text: &Val, regex: &Val, flags: &Val) -> bool {
    let (Val::TStr(text) | Val::BStr(text), Val::TStr(regex), Val::TStr(flags)) =
        (text, regex, flags)
    else {
        return false;
    };
    // Not more matches than letters, nor more groups than letters in the regular expression
    if !flags.contains(&b'g') || (text.len() + 1) * regex.len().max(1) <= MAX_MATCHES {
        return false;
    }
    let Ok(regex) = std::str::from_utf8(regex) else {
        return false;
    };
    let has = |flag| flags.contains(&flag);
    let regex = regex_bites::bytes::RegexBuilder::new(regex)
        .case_insensitive(has(b'i'))
        .multi_line(has(b'm') || has(b'p'))
        .dot_matches_new_line(has(b's') || has(b'p'))
        .swap_greed(has(b'l'))
        .ignore_whitespace(has(b'x'))
        .build();
    // `jaq` has a message for what is not valid
    regex.is_ok_and(|regex| {
        let most = MAX_MATCHES / regex.captures_len().max(1);
        regex.find_iter(text).nth(most).is_some()
    })
}

fn limited_def(def: Def<&str>) -> Def<&str> {
    Def {
        name: def.name,
        args: def.args,
        body: limited(def.body),
    }
}

fn growing(op: Math) -> Option<&'static str> {
    match op {
        Math::Add => Some(PLUS),
        Math::Mul => Some(TIMES),
        Math::Div => Some(DIVIDED),
        _ => None,
    }
}

/// The same expression, with a check of the size wherever a value can grow.
fn limited(term: Term<&str>) -> Term<&str> {
    let all = |terms: Vec<Term<_>>| terms.into_iter().map(limited).collect();
    let boxed = |term: Box<Term<_>>| Box::new(limited(*term));
    let then = |term, check| {
        let check = Term::Call(check, Vec::new());
        Term::BinOp(Box::new(term), BinaryOp::Pipe(None), Box::new(check))
    };
    match term {
        Term::Str(format, parts) => {
            let parts = parts.into_iter().map(|part| match part {
                StrPart::Term(term) => StrPart::Term(then(limited(term), PRINTS)),
                part => part,
            });
            then(Term::Str(format, parts.collect()), FITS)
        }
        Term::Call(name, args) => Term::Call(name, all(args)),
        Term::Arr(Some(items)) => then(Term::Arr(Some(boxed(items))), FITS),
        Term::Obj(items) => {
            let items = items.into_iter();
            Term::Obj(
                items
                    .map(|(key, value)| (limited(key), value.map(limited)))
                    .collect(),
            )
        }
        Term::Neg(term) => Term::Neg(boxed(term)),
        Term::BinOp(left, BinaryOp::Math(op), right) if growing(op).is_some() => {
            let name = growing(op).unwrap_or_default();
            Term::Call(name, vec![limited(*left), limited(*right)])
        }
        // `path += value` is `value as $x | path |= . + $x`
        Term::BinOp(path, BinaryOp::UpdateMath(op), value) if growing(op).is_some() => {
            let name = growing(op).unwrap_or_default();
            let change = Term::Call(name, vec![Term::Id, Term::Var("$!value")]);
            let update = Term::BinOp(boxed(path), BinaryOp::Update, Box::new(change));
            let named = BinaryOp::Pipe(Some(Pattern::Var("$!value")));
            Term::BinOp(boxed(value), named, Box::new(update))
        }
        Term::BinOp(left, BinaryOp::Pipe(Some(names)), right) => {
            let op = BinaryOp::Pipe(Some(limited_pattern(names)));
            Term::BinOp(boxed(left), op, boxed(right))
        }
        Term::BinOp(left, op, right) => Term::BinOp(boxed(left), op, boxed(right)),
        Term::Label(name, term) => Term::Label(name, boxed(term)),
        Term::Fold(name, term, names, args) => {
            Term::Fold(name, boxed(term), limited_pattern(names), all(args))
        }
        Term::TryCatch(term, catch) => Term::TryCatch(boxed(term), catch.map(boxed)),
        Term::IfThenElse(cases, otherwise) => {
            let cases = cases.into_iter();
            let cases = cases.map(|(test, then)| (limited(test), limited(then)));
            Term::IfThenElse(cases.collect(), otherwise.map(boxed))
        }
        Term::Def(defs, term) => {
            Term::Def(defs.into_iter().map(limited_def).collect(), boxed(term))
        }
        Term::Path(term, Path(parts)) => {
            let goes_through = |(part, _): &(Part<_>, _)| matches!(part, Part::Range(None, None));
            let goes_through = parts.iter().any(goes_through);
            let parts = parts.into_iter().map(|(part, optional)| {
                let part = match part {
                    Part::Index(index) => Part::Index(limited(index)),
                    Part::Range(from, to) => Part::Range(from.map(limited), to.map(limited)),
                };
                (part, optional)
            });
            let path = Term::Path(boxed(term), Path(parts.collect()));
            if goes_through {
                then(path, "_item")
            } else {
                path
            }
        }
        Term::Recurse => Term::Call("_recurse", Vec::new()),
        Term::Id | Term::Num(_) | Term::Arr(None) | Term::Break(_) | Term::Var(_) => term,
    }
}

fn limited_pattern(pattern: Pattern<&str>) -> Pattern<&str> {
    match pattern {
        Pattern::Var(_) => pattern,
        Pattern::Arr(items) => Pattern::Arr(items.into_iter().map(limited_pattern).collect()),
        Pattern::Obj(items) => {
            let items = items.into_iter();
            Pattern::Obj(
                items
                    .map(|(key, item)| (limited(key), limited_pattern(item)))
                    .collect(),
            )
        }
    }
}

/// Finds where the bodies of functions and the steps of `reduce` and `foreach` start.
fn steps(tokens: &[Token<&str>], code: &str, functions: &[&str], places: &mut Vec<usize>) {
    let end =
        |Token(text, _): &Token<&str>| text.as_ptr() as usize - code.as_ptr() as usize + text.len();
    for (at, Token(text, token)) in tokens.iter().enumerate() {
        match token {
            Tok::Block(tokens) => steps(tokens, code, functions, places),
            Tok::Str(parts) => {
                for part in parts {
                    if let StrPart::Term(Token(_, Tok::Block(tokens))) = part {
                        steps(tokens, code, functions, places);
                    }
                }
            }
            _ => {}
        }
        let mut rest = tokens[at + 1..].iter();
        match (*text, token) {
            // `def name(…): body;`
            ("def", Tok::Word) => {
                let named = matches!(rest.next(), Some(Token(_, Tok::Word | Tok::Fmt)));
                let colon = rest.find(|Token(_, token)| !matches!(token, Tok::Block(_)));
                if let (true, Some(colon @ Token(":", _))) = (named, colon) {
                    places.push(end(colon));
                }
            }
            // `name(argument; argument)`: arguments can wrap each other without an end
            (name, Tok::Word) if functions.contains(&name) => {
                let declared = at > 0 && tokens[at - 1].0 == "def";
                if let (false, Some(Token(text, Tok::Block(inside)))) = (declared, rest.next()) {
                    if text.starts_with('(') {
                        places.push(text.as_ptr() as usize - code.as_ptr() as usize + 1);
                        places.extend(inside.iter().filter(|token| token.0 == ";").map(end));
                    }
                }
            }
            // `reduce … as $x (start; step)`, unlike `… as $x | …`
            ("as", Tok::Word) => {
                let block = rest.find(|Token(text, token)| {
                    let pattern = matches!(token, Tok::Var) || text.starts_with(['[', '{']);
                    !pattern && *text != "?//"
                });
                if let Some(Token(text, Tok::Block(inside))) = block {
                    if text.starts_with('(') {
                        let semicolon = inside.iter().find(|Token(text, _)| *text == ";");
                        places.extend(semicolon.map(end));
                    }
                }
            }
            _ => {}
        }
    }
}

/// The functions with arguments that the expression defines.
fn names<'a>(tokens: &[Token<&'a str>]) -> Vec<&'a str> {
    let mut found = Vec::new();
    for (at, Token(text, token)) in tokens.iter().enumerate() {
        match token {
            Tok::Word if *text == "def" => {
                if let [Token(name, _), Token(_, Tok::Block(_)), ..] = tokens[at + 1..] {
                    found.push(name);
                }
            }
            Tok::Block(tokens) => found.extend(names(tokens)),
            Tok::Str(parts) => {
                for part in parts {
                    if let StrPart::Term(Token(_, Tok::Block(tokens))) = part {
                        found.extend(names(tokens));
                    }
                }
            }
            _ => {}
        }
    }
    found
}

fn count(tokens: &[Token<&str>]) -> usize {
    let inside = |Token(_, token): &Token<&str>| match token {
        Tok::Block(tokens) => count(tokens),
        Tok::Str(parts) => parts
            .iter()
            .map(|part| match part {
                StrPart::Term(Token(_, Tok::Block(tokens))) => 1 + count(tokens),
                _ => 1,
            })
            .sum(),
        _ => 0,
    };
    tokens.iter().map(|token| 1 + inside(token)).sum()
}

/// How deep the brackets of `json` are nested, at most.
fn depth(json: &[u8]) -> usize {
    let (mut depth, mut deepest) = (0usize, 0);
    let (mut in_string, mut escaped) = (false, false);
    for byte in json {
        match byte {
            _ if escaped => escaped = false,
            b'\\' if in_string => escaped = true,
            b'"' => in_string = !in_string,
            b'[' | b'{' if !in_string => {
                depth += 1;
                deepest = deepest.max(depth);
            }
            b']' | b'}' if !in_string => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    deepest
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn eval(code: &str, input: Value) -> Result<Value, String> {
        Program::compile(code)?.run(&input)
    }

    #[test]
    fn maps_json() {
        let input = json!({"payload": {"id": 7, "names": ["a", "b"], "born": "19800131", "big": 9007199254740993u64}});
        assert_eq!(
            eval(
                r#".payload | {id: "x-\(.id)", names: [.names[] | {name: ascii_upcase}], big,
                   born: (.born | "\(.[0:4])-\(.[4:6])-\(.[6:8])")}"#,
                input
            ),
            Ok(
                json!({"id": "x-7", "names": [{"name": "A"}, {"name": "B"}], "big": 9007199254740993u64, "born": "1980-01-31"})
            )
        );
        assert_eq!(eval("\"[1]\" | fromjson | .[0]", json!(null)), Ok(json!(1)));
        assert_eq!(eval("\"1.5\" | tonumber", json!(null)), Ok(json!(1.5)));
        for bad in ["many", "", "1 x", "[1", "{\"a\""] {
            assert!(eval("tonumber", json!(bad)).is_err(), "{bad}");
            assert!(
                eval("[fromjson] | length > 0", json!(bad)) != Ok(json!(true)),
                "{bad}"
            );
        }
    }

    #[test]
    fn needs_exactly_one_result() {
        assert!(eval(".[]", json!([1, 2])).unwrap_err().contains("several"));
        assert!(eval("empty", json!(1)).unwrap_err().contains("no result"));
        assert!(eval(".a", json!([1])).is_err());
    }

    #[test]
    fn cannot_reach_the_process() {
        for code in ["env", "$ENV", "halt", "halt(1)", "debug", "stderr", "input"] {
            assert!(eval(code, json!(null)).is_err(), "{code}");
        }
        assert!(Program::compile("env").is_err());
        assert!(Program::compile("nope(1)").err().unwrap().contains("nope"));
        assert!(Program::compile(". |").is_err());
    }

    #[test]
    fn deep_json_is_an_error_not_a_crash() {
        let deep = "[".repeat(1_000_000);
        assert!(eval("fromjson", json!(deep)).is_err());
        assert!(eval("tonumber", json!(deep)).is_err());
        assert_eq!(depth(br#"{"a": "[[[\"[", "b": [1]}"#), 2);
    }

    #[test]
    fn long_expressions_do_not_crash() {
        let repeat = |start: &str, middle: &str, end: &str, n: usize| {
            format!("{}{middle}{}", start.repeat(n), end.repeat(n))
        };
        // As many as are allowed, on the small stack of a test's thread
        let text = format!("\"{}\"", "\\n".repeat(19_000));
        assert_eq!(eval(&text, json!(null)), Ok(json!("\n".repeat(19_000))));
        for (code, result) in [
            (repeat("", "1", "+1", 9_000), json!(9_001)),
            (repeat("-", "1", "", 18_000), json!(1)),
            (repeat("(", "1", ")", 9_000), json!(1)),
            (repeat("", ".", "|.", 9_000), json!(null)),
            (repeat("try ", "1", "", 18_000), json!(1)),
            (repeat("\"\\(", "1", ")\"", 4_000), json!("1")),
        ] {
            assert_eq!(eval(&code, json!(null)), Ok(result), "{}", &code[..12]);
        }
        assert!(eval(&repeat("[", "1", "]", 9_000), json!(null)).is_err());
        for (start, end) in [("[", "]"), ("(", ""), ("-", ""), ("\"\\(", ")\"")] {
            for n in [20_001, 1_000_000] {
                assert!(
                    Program::compile(&repeat(start, "1", end, n)).is_err(),
                    "{start}"
                );
            }
        }
        // Plain text costs nothing
        let long = "a (b) ".repeat(12_000);
        assert_eq!(eval(&format!("\"{long}\""), json!(null)), Ok(json!(long)));
    }

    #[test]
    fn functions_and_loops_work() {
        for (code, result) in [
            (
                "def f($x): if $x == 0 then 0 else 1 + f($x - 1) end; f(1000)",
                json!(1000),
            ),
            (
                "def f: if . < 50000 then . + 1 | f else . end; 0 | f",
                json!(50_000),
            ),
            ("def f: def g: 2; def h(x): x * g; h(3); f", json!(6)),
            ("def a: .a; a |= length | .a", json!(2)),
            ("(.a[] | recurse(.b?; . != null)) |= 7 | .a", json!([7, 7])),
            ("[{def: 1} | .def, (.def as $x | $x + 1)]", json!([1, 2])),
            ("reduce (.a[] | . * 2) as $x (0; . + $x)", json!(6)),
            (
                "reduce (.a, [3, 4]) as [$x, $y] (0; . + $x | . * $y)",
                json!(20),
            ),
            ("def f: try f catch 1; f", json!(1)),
            ("def f(x; y): x + y; f(.a[0]; def g: 3; g)", json!(4)),
            (
                "def f(x): if x > 100 then x else f(x + 1) end; f(0)",
                json!(101),
            ),
            (
                "[foreach .a[] as $x (0; . + $x; [$x, .])]",
                json!([[1, 1], [2, 3]]),
            ),
            ("[limit(3; repeat(1))]", json!([1, 1, 1])),
            ("[1 | while(. < 9; . * 2)]", json!([1, 2, 4, 8])),
            ("1 | until(. > 9; . * 2)", json!(16)),
            (
                "[range(3)], [range(1; 3)], [range(6; 0; -2)] | length",
                json!(null),
            ),
            (
                "[[range(3)], [range(1; 3)], [range(6; 0; -2)]]",
                json!([[0, 1, 2], [1, 2], [6, 4, 2]]),
            ),
            ("[.a | combinations(2)] | length", json!(4)),
            ("[recurse] | length", json!(4)),
            ("[(1, 2) + (10, 20)]", json!([11, 21, 12, 22])),
            ("[(2, 3) * (10, 100)]", json!([20, 200, 30, 300])),
            ("1 + 2 * 3 - 4 + .a[0] * 2", json!(5)),
            ("\"ab\" * 2 + \"c\"", json!("ababc")),
            ("[\"ab\" * 0]", json!([null])),
            ("{a: {b: 1}} * {a: {c: 2}} | .a", json!({"b": 1, "c": 2})),
            ("[.a[] += 1 | .a[]]", json!([2, 3])),
            ("[.a[0] += (1, 2) | .a[0]]", json!([2, 3])),
            (".a[1] *= .a[1] + 1 | .a", json!([1, 6])),
            ("\"<\\(.a[0] + 1)>\" + @json \"\\(.a)\"", json!("<2>[1,2]")),
            ("[.a[] | tostring] | join(\"-\")", json!("1-2")),
            (
                "99999999999999999999 * 10 | tostring",
                json!("999999999999999999990"),
            ),
            (
                "reduce range(50000) as $i ([]; . + [$i]) | length",
                json!(50_000),
            ),
            (
                "reduce range(50000) as $i ({a: []}; .a += [$i]) | .a | length",
                json!(50_000),
            ),
            ("[range(50000)] | length", json!(50_000)),
            ("\"a-b-c\" | gsub(\"-\"; \"+\")", json!("a+b+c")),
            ("\"a-b\" | [match(\"[a-z]\"; \"g\").offset]", json!([0, 2])),
            (
                "\"a1\" | capture(\"(?<x>[a-z])(?<y>[0-9])\")",
                json!({"x": "a", "y": "1"}),
            ),
            ("[\"a, b\" | splits(\", *\")]", json!(["a", "b"])),
            ("\"a,b\" | split(\",\")", json!(["a", "b"])),
            ("[\"abc\" / \"\", 6 / 4]", json!([["a", "b", "c"], 1.5])),
            ("\"ab\" | explode | implode", json!("ab")),
            ("[\"abab\" | indices(\"b\")]", json!([[1, 3]])),
            ("[..]", json!([{"a": [1, 2]}, [1, 2], 1, 2])),
            ("[.. | numbers]", json!([1, 2])),
            ("(.. | numbers) |= . + 1", json!({"a": [2, 3]})),
            ("[paths]", json!([["a"], ["a", 0], ["a", 1]])),
            ("[path(.a[])]", json!([["a", 0], ["a", 1]])),
            ("del(.a[])", json!({"a": []})),
            ("del(.a[] | select(. == 1))", json!({"a": [2]})),
            (".a | map(. * 2) | add", json!(6)),
            ("[.a[] as $x | .a[] as $y | $x * $y]", json!([1, 2, 2, 4])),
            ("to_entries", json!([{"key": "a", "value": [1, 2]}])),
        ] {
            let value = eval(code, json!({"a": [1, 2]}));
            if result.is_null() {
                assert!(value.unwrap_err().contains("several"), "{code}");
            } else {
                assert_eq!(value, Ok(result), "{code}");
            }
        }
    }

    // Without any limit, each of these would end after some megabytes
    #[test]
    fn too_much_is_an_error() {
        for code in [
            "def f: 1 + f; f",
            "def f: [f]; f",
            "def f: \"\\(f)\"; f",
            "def f: reduce 1 as $x (0; f); f",
            "def f($x): if $x == 0 then 0 else 1 + f($x - 1) end; f(50000)",
            "def f(x): if . > 50000 then 0 else . + 1 | f(x + 1) end; 0 | f(1)",
            "0 | until(. > 150000; . + 1)",
            "[limit(150000; repeat(1))] | length",
            "[range(150000)] | length",
            "reduce range(5000) as $i (0; [.]) | 1",
            "\"x\" * 2000000",
            "2000000 * \"x\"",
            "reduce range(21) as $i (\"x\"; . + .)",
            "reduce range(21) as $i (\"x\"; \"\\(.)\\(.)\")",
            "reduce range(21) as $i ({a: \"x\"}; .a += .a)",
            "reduce range(21) as $i ({a: \"x\"}; .a *= 2)",
            "reduce range(20) as $i (\"x\"; [., .] | join(\",\"))",
            "reduce range(17) as $i ([1]; [.[], .[]])",
            "reduce range(20) as $i ([1]; [., .])",
            "reduce range(20) as $i ([1]; [., .]) | tojson",
            "reduce range(18) as $i ([1]; [., .]) | [..] | length",
            "reduce range(12) as $i (10; . * .) | 1",
            "\"x\" * 2000 | gsub(\"x\"; \"y\")",
            "\"x\" * 2000 | [match(\"\"; \"g\")] | length",
            "\"x\" * 1000 | [match(\"(x)(x)?\"; \"g\")] | length",
            "\"x\" * 100000 | explode | length",
            "\"x\" * 100000 | . / \"\" | length",
            "\"x,\" * 50000 | split(\",\") | length",
            "\"[],\" * 50000 | \"[\" + . + \"0]\" | fromjson | length",
            "[range(100)] | [.[] as $a | .[] as $b | .[] as $c | 1] | length",
            "[range(20) | \"x\" * 1000000] | length",
        ] {
            let err = eval(code, json!({"a": 1})).expect_err(code);
            let expected = [
                "does not end",
                "too often",
                "too deep",
                "too big",
                "too much",
                "too many",
            ];
            assert!(
                expected.iter().any(|text| err.contains(text)),
                "{code}: {err}"
            );
        }
    }
}
