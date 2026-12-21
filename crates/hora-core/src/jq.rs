//! jq expressions for the `jq` body assertion: compiled once at load with
//! jaq, shared by every monitor that spells the same expression, and run
//! without environment, filesystem or module access.
//!
//! The expression is configuration, trusted like an exec monitor's command;
//! the body it runs on is not. What the body controls directly is bounded: its
//! size (`max_body_kb`), its nesting (`serde_json` stops at 128 levels, here
//! and in `fromjson`), the outputs pulled (two at most), and the one operator
//! that turns a small number into a large string (`*`, see [`times`]). What an
//! evaluation allocates is not capped in general: an expression written to
//! grow its input (`reduce .[] as $x (.; . + .)`) still does.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};

use jaq_core::load::lex::{StrPart, Tok, Token};
use jaq_core::load::parse::{BinaryOp, Def, Pattern, Term};
use jaq_core::load::{Arena, File, Lexer, Loader};
use jaq_core::ops::Math;
use jaq_core::path::{Part, Path};
use jaq_core::{Ctx, Cv, ValXs, Vars, data, native};
use jaq_json::Val;

use crate::config::ParseField;

type Data = data::JustLut<Val>;
type Filter = jaq_core::Filter<Data>;

// Monitors spelling the same expression share one compiled filter, across
// hot reloads too. The entries are weak, so a filter no monitor uses any more
// is freed; dead keys are pruned on a miss.
static PROGRAMS: LazyLock<Mutex<HashMap<String, Weak<Filter>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The definitions from jaq's standard library an expression may use: pure
/// functions on the input. Everything that reads the environment, the clock
/// or stdin, logs, halts or loads modules stays out.
const STD_DEFS: &[&str] = &[
    "null",
    "isboolean",
    "isnumber",
    "isstring",
    "isarray",
    "isobject",
    "nan",
    "infinite",
    "isnan",
    "isinfinite",
    "isfinite",
    "isnormal",
    "abs",
    "type",
    "values",
    "nulls",
    "booleans",
    "numbers",
    "finites",
    "normals",
    "strings",
    "arrays",
    "objects",
    "iterables",
    "scalars",
    "add",
    "min_by",
    "max_by",
    "min",
    "max",
    "unique_by",
    "unique",
    "pick",
    "keys",
    "flatten",
];

/// Native functions left out: `halt` would exit the process, and jaq's
/// `fromjson` (which `tonumber` calls) parses without a depth limit, so a
/// deeply nested string in the body would overflow the stack. It is
/// replaced by [`fromjson`].
const NATIVE_OUT: &[&str] = &["halt", "fromjson"];

/// `fromjson` with `serde_json`'s nesting limit.
fn fromjson(cv: Cv<'_, Data>) -> ValXs<'_, Val> {
    native::bome(match cv.1 {
        Val::TStr(text) => {
            serde_json::from_slice(&text).map_err(|_| jaq_core::Error::str("cannot parse as JSON"))
        }
        other => Err(jaq_core::Error::typ(other, "string")),
    })
}

/// The name [`times`] is called by. No expression can call or redefine it: `!`
/// is not part of a jq word.
const TIMES: &str = "!times";

/// The variable that holds the right side of a `*=`, out of an expression's
/// reach for the same reason.
const FACTOR: &str = "$!factor";

/// The definition that holds the rewritten expression, which is what the
/// compiled program calls. [`refused`] keeps expressions from calling it.
const ENTRY: &str = "hora__expression";

/// `*`, without the string repetition: `"ab" * 3` is `"ababab"` in jq, so on
/// a body's string and a body's number the server would choose how much
/// memory Hora allocates, and a failed allocation ends the process. Numbers
/// multiply and objects merge as they do in jq.
fn times(mut cv: Cv<'_, Data>) -> ValXs<'_, Val> {
    let right = cv.0.pop_var();
    let left = cv.0.pop_var();
    let text = |value: &Val| matches!(value, Val::TStr(_) | Val::BStr(_));
    native::bome(if text(&left) || text(&right) {
        Err(jaq_core::Error::str("a string cannot be repeated"))
    } else {
        left * right
    })
}

/// The expression with every `*` and `*=` turned into a call to [`times`].
/// The operators are part of the language, not functions that could be left
/// out like [`NATIVE_OUT`]. The match names every kind of term, so a jaq
/// upgrade that adds one does not compile until it is handled here.
fn guard<'s>(term: Term<&'s str>) -> Term<&'s str> {
    let boxed = |term: Box<Term<&'s str>>| Box::new(guard(*term));
    let all = |terms: Vec<Term<&'s str>>| terms.into_iter().map(guard).collect();
    match term {
        Term::Id
        | Term::Recurse
        | Term::Num(_)
        | Term::Break(_)
        | Term::Var(_)
        | Term::Arr(None) => term,
        Term::Str(format, parts) => Term::Str(
            format,
            parts
                .into_iter()
                .map(|part| match part {
                    StrPart::Term(term) => StrPart::Term(guard(term)),
                    StrPart::Str(_) | StrPart::Char(_) => part,
                })
                .collect(),
        ),
        Term::Arr(Some(items)) => Term::Arr(Some(boxed(items))),
        Term::Obj(entries) => Term::Obj(
            entries
                .into_iter()
                .map(|(key, value)| (guard(key), value.map(guard)))
                .collect(),
        ),
        Term::Neg(term) => Term::Neg(boxed(term)),
        Term::BinOp(left, op, right) => {
            let (left, right) = (boxed(left), boxed(right));
            match op {
                BinaryOp::Math(Math::Mul) => Term::Call(TIMES, vec![*left, *right]),
                // `l *= r` is `r as $x | l |= . * $x`.
                BinaryOp::UpdateMath(Math::Mul) => Term::BinOp(
                    right,
                    BinaryOp::Pipe(Some(Pattern::Var(FACTOR))),
                    Box::new(Term::BinOp(
                        left,
                        BinaryOp::Update,
                        Box::new(Term::Call(TIMES, vec![Term::Id, Term::Var(FACTOR)])),
                    )),
                ),
                BinaryOp::Pipe(Some(pattern)) => {
                    Term::BinOp(left, BinaryOp::Pipe(Some(guard_pattern(pattern))), right)
                }
                BinaryOp::Pipe(None)
                | BinaryOp::Comma
                | BinaryOp::Alt
                | BinaryOp::Or
                | BinaryOp::And
                | BinaryOp::Math(Math::Add | Math::Sub | Math::Div | Math::Rem)
                | BinaryOp::Cmp(_)
                | BinaryOp::Assign
                | BinaryOp::Update
                | BinaryOp::UpdateMath(Math::Add | Math::Sub | Math::Div | Math::Rem)
                | BinaryOp::UpdateAlt => Term::BinOp(left, op, right),
            }
        }
        Term::Label(name, term) => Term::Label(name, boxed(term)),
        Term::Fold(name, source, pattern, args) => {
            Term::Fold(name, boxed(source), guard_pattern(pattern), all(args))
        }
        Term::TryCatch(term, catch) => Term::TryCatch(boxed(term), catch.map(boxed)),
        Term::IfThenElse(branches, otherwise) => Term::IfThenElse(
            branches
                .into_iter()
                .map(|(when, then)| (guard(when), guard(then)))
                .collect(),
            otherwise.map(boxed),
        ),
        Term::Def(defs, rest) => Term::Def(
            defs.into_iter()
                .map(|Def { name, args, body }| Def {
                    name,
                    args,
                    body: guard(body),
                })
                .collect(),
            boxed(rest),
        ),
        Term::Call(name, args) => Term::Call(name, all(args)),
        Term::Path(term, Path(parts)) => Term::Path(
            boxed(term),
            Path(
                parts
                    .into_iter()
                    .map(|(part, opt)| {
                        let part = match part {
                            Part::Index(index) => Part::Index(guard(index)),
                            Part::Range(from, to) => Part::Range(from.map(guard), to.map(guard)),
                        };
                        (part, opt)
                    })
                    .collect(),
            ),
        ),
    }
}

/// [`guard`] for the keys computed inside a pattern (`. as {("a" * 2): $x}`).
fn guard_pattern(pattern: Pattern<&str>) -> Pattern<&str> {
    match pattern {
        Pattern::Var(_) => pattern,
        Pattern::Arr(items) => Pattern::Arr(items.into_iter().map(guard_pattern).collect()),
        Pattern::Obj(entries) => Pattern::Obj(
            entries
                .into_iter()
                .map(|(key, value)| (guard(key), guard_pattern(value)))
                .collect(),
        ),
    }
}

/// The filters that go on for as long as they are told to, whatever the
/// body holds: with one of them an expression may never end, and nothing
/// stops an evaluation - it would hold its monitor's task, and a core, for
/// good. `recurse` alone and `..` walk the body and end with it.
const LOOPS: &[&str] = &["repeat", "until", "while", "range", "recurse"];

/// Why the tokens are refused, if they are: a function definition (a
/// recursive one can overflow the stack, which aborts the process rather
/// than failing the check), the name of the definition the expression itself
/// becomes ([`ENTRY`], the same recursion), or a call to one of [`LOOPS`]. A
/// call is the word followed by its arguments: `{range: 1}` and `.range` name a field.
fn refused(tokens: &[Token<&str>]) -> Option<&'static str> {
    let mut next = tokens.iter().skip(1);
    tokens.iter().find_map(|Token(text, tok)| {
        let called = matches!(next.next(), Some(Token(_, Tok::Block(_))));
        match tok {
            Tok::Word if *text == "def" => Some("function definitions (def) are not available"),
            Tok::Word if *text == ENTRY => Some("this name is reserved"),
            Tok::Word if called && LOOPS.contains(text) => Some(
                "repeat, until, while, range and recurse(f) are not available \
                 (an expression must end)",
            ),
            Tok::Block(inner) => refused(inner),
            Tok::Str(parts) => parts.iter().find_map(|part| match part {
                StrPart::Term(term) => refused(std::slice::from_ref(term)),
                StrPart::Str(_) | StrPart::Char(_) => None,
            }),
            _ => None,
        }
    })
}

/// A compiled jq filter (`jq`).
#[derive(Clone)]
pub struct JqProgram(Arc<Filter>);

impl ParseField for JqProgram {
    fn parse_field(raw: &str) -> Result<Self, String> {
        let mut programs = PROGRAMS.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(program) = programs.get(raw).and_then(Weak::upgrade) {
            return Ok(Self(program));
        }
        programs.retain(|_, program| program.strong_count() > 0);
        if let Some(reason) = Lexer::new(raw)
            .lex()
            .ok()
            .and_then(|tokens| refused(&tokens))
        {
            return Err(reason.to_owned());
        }
        let invalid = || "invalid jq syntax (modules are not available)".to_owned();
        let term = jaq_core::load::parse(raw, |parser| parser.term()).ok_or_else(invalid)?;
        let mut defs: Vec<Def<&str>> = jaq_core::defs()
            .chain(jaq_std::defs().filter(|def| STD_DEFS.contains(&def.name)))
            .chain(jaq_json::defs())
            .collect();
        defs.push(Def {
            name: ENTRY,
            args: Vec::new(),
            body: guard(term),
        });
        let funs = jaq_core::funs()
            .chain(jaq_std::base_funs())
            .chain(jaq_json::funs())
            .filter(|(name, ..)| !NATIVE_OUT.contains(name))
            .chain(
                [
                    ("fromjson", native::v(0), fromjson as jaq_core::RunPtr<Data>),
                    (TIMES, native::v(2), times),
                ]
                .map(native::run::<Data>),
            );
        let arena = Arena::default();
        let modules = Loader::new(defs)
            .load(
                &arena,
                File {
                    code: ENTRY,
                    path: (),
                },
            )
            .map_err(|_| invalid())?;
        let filter = jaq_core::Compiler::default()
            .with_funs(funs)
            .compile(modules)
            .map_err(|_| "invalid jq expression or unavailable function".to_owned())?;
        let filter = Arc::new(filter);
        programs.insert(raw.to_owned(), Arc::downgrade(&filter));
        Ok(Self(filter))
    }
}

impl JqProgram {
    /// Whether both run the same compiled filter.
    #[cfg(test)]
    pub(crate) fn shares_filter_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Run the filter on a JSON body and return its one result as text: a
    /// string's content, a number or boolean as JSON writes it. Only the
    /// first two outputs are ever asked for, so a filter that streams many
    /// values is not collected.
    ///
    /// # Errors
    ///
    /// A reason that carries nothing from the body: the body is not JSON,
    /// the filter failed, or it produced no value, several values, or a
    /// `null`, array or object.
    pub fn evaluate(&self, body: &[u8]) -> Result<String, &'static str> {
        let input: Val = serde_json::from_slice(body).map_err(|_| "response is not valid JSON")?;
        let ctx = Ctx::<Data>::new(&self.0.lut, Vars::new([]));
        let mut outputs = self.0.id.run((ctx, input));
        let value = outputs
            .next()
            .ok_or("no result")?
            .map_err(|_| "evaluation failed")?;
        if outputs.next().is_some() {
            return Err("more than one result");
        }
        match value {
            Val::Bool(value) => Ok(value.to_string()),
            Val::Num(number) => Ok(number.to_string()),
            Val::TStr(text) | Val::BStr(text) => Ok(String::from_utf8_lossy(&text).into_owned()),
            Val::Null | Val::Arr(_) | Val::Obj(_) => {
                Err("result is not a string, number or boolean")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitors_spelling_the_same_expression_share_one_filter() {
        let first = JqProgram::parse_field(".shared == true").unwrap();
        let second = JqProgram::parse_field(".shared == true").unwrap();
        assert!(Arc::ptr_eq(&first.0, &second.0));
        let other = JqProgram::parse_field(".shared == false").unwrap();
        assert!(!Arc::ptr_eq(&first.0, &other.0));
    }

    #[test]
    fn results_read_as_text_and_anything_but_one_scalar_fails() {
        let run = |query: &str, body: &str| {
            JqProgram::parse_field(query)
                .unwrap()
                .evaluate(body.as_bytes())
        };
        assert_eq!(run(".a", r#"{"a":"up"}"#).as_deref(), Ok("up"));
        assert_eq!(run(".a", r#"{"a":2.5}"#).as_deref(), Ok("2.5"));
        assert_eq!(run(".a > 1", r#"{"a":2}"#).as_deref(), Ok("true"));
        for (query, body) in [
            (".missing", "{}"),
            (".[]", "[]"),
            (".[]", "[1,2]"),
            (".", "[1]"),
            (".", "{}"),
            ("tonumber", "\"bad\""),
            (".", "invalid"),
        ] {
            assert!(run(query, body).is_err(), "{query} on {body}");
        }
        // A long stream is cut after its second value.
        assert_eq!(run(".[]", "[1,2,3]"), Err("more than one result"));
        // What walks the body ends with it, and a field may bear any name.
        assert_eq!(run("[..] | length", "[[1],[2]]").as_deref(), Ok("5"));
        assert_eq!(run("[recurse] | length", "[[1]]").as_deref(), Ok("3"));
        assert_eq!(run(".range", r#"{"range":7}"#).as_deref(), Ok("7"));
        assert_eq!(
            run("{while: .until} | .while", r#"{"until":7}"#).as_deref(),
            Ok("7")
        );
        // A string nested deeper than the body may be fails, it does not
        // overflow the stack.
        let nested = format!(
            r#"{{"a":"{}1{}"}}"#,
            "[".repeat(100_000),
            "]".repeat(100_000)
        );
        assert!(run(".a | tonumber", &nested).is_err());
        assert!(run(".a | fromjson | length", &nested).is_err());
        assert_eq!(
            run(".a | fromjson | .b", r#"{"a":"{\"b\":3}"}"#).as_deref(),
            Ok("3")
        );
    }

    #[test]
    fn a_string_is_never_repeated() {
        let body = br#"{"s":"ab","n":3,"list":["ab"]}"#;
        for query in [
            ".s * .n",
            ".n * .s",
            "\"ab\" * 3",
            "(.s | tobytes) * .n | length",
            ".s *= 3 | .s",
            ".s *= .n | .s",
            ".n *= .s | .n",
            ".list[0] *= 2 | .list[0]",
            "[.list[] | . * 2] | length",
            ".list | map(. * 2) | length",
            ".list | map(select(. * 2 == \"abab\")) | length",
            "\"\\(.s * .n)\"",
            "{a: (.s * .n)} | .a",
            "{(.s * .n): 1} | length",
            ". as {(\"s\" * 1): $x} | $x",
            "reduce .list[] as $x (\"\"; $x * 2)",
            "if .s * 2 == \"abab\" then 1 else 2 end",
            "{abab: 1}[.s * 2]",
            "-(.s * 2 | length)",
            "label $out | .s * 2",
            ".s as $s | $s * 2",
            ".none // (.s * 2)",
            "try (.s * .n) catch error(.)",
        ] {
            assert_eq!(
                JqProgram::parse_field(query).unwrap().evaluate(body),
                Err("evaluation failed"),
                "{query}"
            );
        }
        // The guard is not something an expression can reach around.
        for query in [
            ENTRY,
            "\"\\(hora__expression)\"",
            "!times(1; 2)",
            "$!factor",
        ] {
            assert!(JqProgram::parse_field(query).is_err(), "{query}");
        }
    }

    #[test]
    fn numbers_still_multiply_and_objects_still_merge() {
        let body = br#"{"x":2.5,"n":4,"list":[1,2],"o":{"a":{"b":1}}}"#;
        for (query, expected) in [
            (".x * 1000", "2500.0"),
            ("1 + .n * 2 - 3", "6"),
            (".n / 2 * 3", "6.0"),
            (".n * 2 == 8", "true"),
            (".n *= 2 | .n", "8"),
            (".list[] *= 10 | .list | add", "30"),
            // The right side of `*=` reads the whole input, as in jq.
            (".list[0] *= .n | .list[0]", "4"),
            (".n *= (.list[0] *= 3 | .list[0]) | .n", "12"),
            (".list | map(. * 2) | add", "6"),
            // Every pair of outputs, in the order the other operators give.
            ("[(1,10) * (3,5)] == [(1,10) / (1/3,1/5) | round]", "true"),
            ("(.o * {a: {c: 2}}).a | length", "2"),
        ] {
            let run = JqProgram::parse_field(query).unwrap().evaluate(body);
            assert_eq!(run.as_deref(), Ok(expected), "{query}");
        }
    }

    #[test]
    fn the_environment_files_and_modules_are_out_of_reach() {
        for query in [
            "env",
            "$ENV",
            "now",
            "input",
            "debug",
            "halt",
            "halt(1)",
            "halt_error",
            "def f: 1 + f; f",
            "[.[] | def f: .; f]",
            "\"\\(def f: .; f)\"",
            // Nothing that may never end: no evaluation is ever stopped.
            "until(false; .)",
            "last(repeat(1))",
            "repeat(1) | select(false)",
            "[range(1e12)] | length",
            "recurse(.) | select(false)",
            "[.[] | while(true; .)]",
            "\"\\(repeat(1))\"",
            "import \"secret\" as x; x::read",
            "include \"secret\"; .",
            "(",
        ] {
            assert!(JqProgram::parse_field(query).is_err(), "{query}");
        }
    }
}
