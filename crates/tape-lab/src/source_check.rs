//! Checks model-written source before it is compiled.
//!
//! The sandbox decides what a strategy can do while it runs. This decides
//! what it can bring with it: file contents embedded by the compiler, the
//! build environment, code from elsewhere, or dates it remembers from
//! training.
//!
//! The check reads the source the way the compiler does, as tokens and then
//! as syntax, so spacing, comments, raw identifiers and string contents
//! can't hide a construct or be mistaken for one. It works from short lists
//! of what is allowed wherever it can: macros, attributes, `std` modules.
//!
//! The date checks are different in kind. Whether a number is a date is a
//! judgement, so they catch the plain ways to write one (a long literal, a
//! timestamp built from constants, the time compared with a constant) and
//! not a determined effort to hide one. What guards against remembered
//! prices is testing on data from after the model was trained.

use std::collections::HashMap;

use proc_macro2::{Delimiter, Literal, TokenStream, TokenTree};
use syn::parse::{ParseStream, Parser};
use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{BinOp, Expr, Lit, Member, Pat, UnOp, UseTree};

/// Far more than a strategy needs, and little enough that parsing it is
/// quick.
const MAX_BYTES: usize = 128 * 1024;
const MAX_DEPTH: usize = 128;
const MAX_TOKENS: usize = 20_000;
/// Parsing recurses, and the source decides how deep: `----1` is four levels
/// without a single bracket. This leaves 25 KB for every token allowed.
const PARSER_STACK: usize = 512 << 20;

/// Identifiers that have no place in a strategy, wherever they appear.
const FORBIDDEN: &[(&str, &str)] = &[
    ("include_str", "reads files at compile time"),
    ("include_bytes", "reads files at compile time"),
    ("option_env", "reads the build environment"),
    ("asm", "uses inline assembly"),
    ("global_asm", "uses inline assembly"),
    ("naked_asm", "uses inline assembly"),
    ("unsafe", "uses unsafe code"),
    ("extern", "links other code"),
    ("macro_rules", "hides what the code does; write it out"),
    ("from_ymd", "hard-codes calendar dates"),
    ("from_ymd_hms", "hard-codes calendar dates"),
];

/// Macros whose names are also ordinary words: only their use is forbidden.
const FORBIDDEN_MACROS: &[(&str, &str)] = &[
    ("include", "reads files at compile time"),
    ("env", "reads the build environment"),
];

const ALLOWED_MACROS: &[&str] = &[
    "export_strategy",
    "assert",
    "assert_eq",
    "assert_ne",
    "dbg",
    "debug_assert",
    "debug_assert_eq",
    "debug_assert_ne",
    "eprint",
    "eprintln",
    "format",
    "format_args",
    "matches",
    "panic",
    "print",
    "println",
    "todo",
    "unimplemented",
    "unreachable",
    "vec",
    "write",
    "writeln",
];

const ALLOWED_ATTRIBUTES: &[&str] = &[
    "allow", "cfg", "cold", "default", "deny", "derive", "doc", "expect", "inline", "must_use",
    "repr", "test", "warn",
];

/// Attributes allowed on the whole crate (`#![...]`).
const ALLOWED_CRATE_ATTRIBUTES: &[&str] = &["allow", "doc"];

/// Modules of `std` (and `core` and `alloc`) that only compute.
const ALLOWED_STD: &[&str] = &[
    "any",
    "array",
    "ascii",
    "borrow",
    "boxed",
    "cell",
    "char",
    "clone",
    "cmp",
    "collections",
    "convert",
    "default",
    "error",
    "f32",
    "f64",
    "fmt",
    "hash",
    "hint",
    "i128",
    "i16",
    "i32",
    "i64",
    "i8",
    "isize",
    "iter",
    "marker",
    "mem",
    "num",
    "ops",
    "option",
    "prelude",
    "primitive",
    "rc",
    "result",
    "slice",
    "str",
    "string",
    "sync",
    "u128",
    "u16",
    "u32",
    "u64",
    "u8",
    "usize",
    "vec",
];

/// Words that can come before `!(...)` without it being a macro call.
const KEYWORDS: &[&str] = &[
    "as", "break", "else", "if", "in", "let", "loop", "match", "move", "mut", "return", "while",
    "yield",
];

fn is_std(name: &str) -> bool {
    matches!(name, "std" | "core" | "alloc")
}

fn std_problem(root: &str, module: &str) -> Option<String> {
    if ALLOWED_STD.contains(&module) {
        return None;
    }
    let why = match module {
        "fs" | "path" | "io" | "os" => "the sandbox has no files",
        "net" => "the sandbox has no network",
        "process" => "the sandbox has no processes",
        "env" => "the sandbox has no environment",
        "time" => "the sandbox has no clock; use the bar timestamps",
        "thread" => "the sandbox is single-threaded",
        _ => "strategies only need collections, numbers, strings and the like",
    };
    Some(format!("`{root}::{module}` is not allowed ({why})"))
}

#[derive(Debug)]
enum Token {
    Ident(String),
    Punct(char),
    Open(Delimiter),
    Close,
    Literal(Literal),
}

impl Token {
    fn is(&self, c: char) -> bool {
        matches!(self, Token::Punct(p) if *p == c)
    }
}

/// Every token in order, with its line. Groups become an opening and a
/// closing token, so the contents of macro calls and attributes are checked
/// like everything else.
fn flatten(stream: TokenStream) -> Result<Vec<(usize, Token)>, String> {
    let mut out = Vec::new();
    let mut stack = vec![stream.into_iter()];
    while let Some(top) = stack.last_mut() {
        let Some(tree) = top.next() else {
            stack.pop();
            if !stack.is_empty() {
                out.push((0, Token::Close));
            }
            continue;
        };
        let line = tree.span().start().line;
        if out.len() >= MAX_TOKENS {
            return Err(format!("the source has more than {MAX_TOKENS} tokens"));
        }
        out.push((
            line,
            match tree {
                TokenTree::Ident(ident) => {
                    let name = ident.to_string();
                    Token::Ident(name.strip_prefix("r#").unwrap_or(&name).to_owned())
                }
                TokenTree::Punct(punct) => Token::Punct(punct.as_char()),
                TokenTree::Literal(literal) => Token::Literal(literal),
                TokenTree::Group(group) => {
                    if stack.len() >= MAX_DEPTH {
                        return Err(format!("line {line}: brackets are nested too deeply"));
                    }
                    stack.push(group.stream().into_iter());
                    Token::Open(group.delimiter())
                }
            },
        ));
    }
    Ok(out)
}

/// Absolute timestamps (seconds, milliseconds or nanoseconds since 1970) all
/// have ten or more digits. Prices and raw fixed-point constants in a
/// strategy don't need that many, so a number this long is almost certainly
/// a date.
fn looks_like_timestamp(literal: &Literal) -> bool {
    let long_run = |text: &str| {
        let mut digits = 0;
        text.chars().any(|c| {
            match c {
                '0'..='9' => digits += 1,
                '_' => {}
                _ => digits = 0,
            }
            digits >= 10
        })
    };
    match Lit::new(literal.clone()) {
        // Hexadecimal is for hashes and bit masks, some of them long, so
        // there only values that would be a date in this century count.
        Lit::Int(int) if literal.to_string().starts_with('0') => {
            let value: f64 = int.base10_digits().parse().unwrap_or(0.0);
            [1.0, 1e3, 1e6, 1e9]
                .iter()
                .any(|unit| (978e6..4.1e9).contains(&(value / unit)))
        }
        Lit::Int(int) => int.base10_digits().len() >= 10,
        Lit::Float(float) => long_run(float.base10_digits().split(['.', 'e']).next().unwrap_or("")),
        _ => long_run(&literal.to_string()),
    }
}

fn check_tokens(tokens: &[(usize, Token)]) -> Result<(), String> {
    let at = |i: usize| tokens.get(i).map(|(_, token)| token);
    let ident = |i: usize| match at(i) {
        Some(Token::Ident(name)) => Some(name.as_str()),
        _ => None,
    };
    let punct = |i: usize, c: char| at(i).is_some_and(|token| token.is(c));
    let path_sep = |i: usize| punct(i, ':') && punct(i + 1, ':');
    let after_path_sep = |i: usize| i >= 2 && path_sep(i - 2);

    let mut exported = false;
    for (i, (line, token)) in tokens.iter().enumerate() {
        let reject = |message: String| Err(format!("line {line}: {message}"));
        match token {
            Token::Ident(name) => {
                let name = name.as_str();
                let bang = punct(i + 1, '!');
                if let Some((_, why)) = FORBIDDEN.iter().find(|(word, _)| *word == name) {
                    let bang = if bang { "!" } else { "" };
                    return reject(format!("`{name}{bang}` is not allowed ({why})"));
                }
                if let Some((_, why)) = FORBIDDEN_MACROS.iter().find(|(word, _)| *word == name)
                    && (bang || ident(i + 1) == Some("as") || after_path_sep(i))
                {
                    return reject(format!("`{name}!` is not allowed ({why})"));
                }
                if bang && matches!(at(i + 2), Some(Token::Open(_))) && !KEYWORDS.contains(&name) {
                    if !ALLOWED_MACROS.contains(&name) {
                        return reject(format!("the macro `{name}!` is not allowed"));
                    }
                    exported |= name == "export_strategy";
                }
                if name == "mod" && punct(i + 2, ';') {
                    return reject(
                        "strategies must be a single file (`mod name;` loads another)".into(),
                    );
                }
                if name == "date"
                    && matches!(at(i + 1), Some(Token::Open(Delimiter::Parenthesis)))
                    && i >= 1
                    && (punct(i - 1, '.') || after_path_sep(i))
                {
                    return reject(
                        "`.date()` is not allowed (conditions on calendar dates)".into(),
                    );
                }
                // `std::x` anywhere, but not `foo::std::x`: only a path that
                // starts there names the crate.
                let nested =
                    after_path_sep(i) && (i >= 3 && matches!(at(i - 3), Some(Token::Ident(_))));
                if is_std(name)
                    && !nested
                    && path_sep(i + 1)
                    && let Some(module) = ident(i + 3)
                    // Those get their own, better explanation.
                    && !FORBIDDEN.iter().any(|(word, _)| *word == module)
                    && !(punct(i + 4, '!') && ALLOWED_MACROS.contains(&module))
                    && let Some(problem) = std_problem(name, module)
                {
                    return reject(problem);
                }
            }
            Token::Punct('#') => {
                let crate_wide = punct(i + 1, '!');
                let open = i + 1 + usize::from(crate_wide);
                if !matches!(at(open), Some(Token::Open(Delimiter::Bracket))) {
                    continue;
                }
                let name = ident(open + 1).unwrap_or("");
                let (allowed, mark) = if crate_wide {
                    (ALLOWED_CRATE_ATTRIBUTES, "#!")
                } else {
                    (ALLOWED_ATTRIBUTES, "#")
                };
                if !allowed.contains(&name) {
                    return reject(format!("the attribute `{mark}[{name}]` is not allowed"));
                }
            }
            Token::Literal(literal) => {
                // Documentation comments arrive as `doc = "..."`.
                let documentation = i >= 2 && punct(i - 1, '=') && ident(i - 2) == Some("doc");
                if !documentation && looks_like_timestamp(literal) {
                    return reject(
                        "numbers with 10 or more digits look like timestamps and are not allowed; \
                         use Price/Qty/Money::from_int or from_raw with smaller numbers, or compute \
                         large values"
                            .into(),
                    );
                }
            }
            _ => {}
        }
    }
    if !exported {
        return Err("the strategy must be registered with export_strategy!".into());
    }
    Ok(())
}

const NANOS_PER_SEC: f64 = 1e9;

/// Nanoseconds per unit for the constructors of `Timestamp` and `TimeDelta`.
fn time_unit(constructor: &str) -> Option<f64> {
    Some(match constructor {
        "from_nanos" => 1.0,
        "from_micros" => 1e3,
        "from_millis" => 1e6,
        "from_secs" => NANOS_PER_SEC,
        "from_mins" => 60.0 * NANOS_PER_SEC,
        "from_hours" => 3_600.0 * NANOS_PER_SEC,
        "from_days" => 86_400.0 * NANOS_PER_SEC,
        _ => return None,
    })
}

/// No strategy waits ten years, but every date since 1980 is further than
/// that from 1970.
const LONGEST_DURATION: f64 = 3_650.0 * 86_400.0 * NANOS_PER_SEC;

/// The time since 1970 in anything up to weeks is above this.
const SMALLEST_DATE: f64 = 1_000.0;

/// Names given a value exactly once (`const`, `static` and `let`), so a
/// constant can be followed to its value. `None` marks a name with several.
#[derive(Default)]
struct Bindings(HashMap<String, Option<Expr>>);

impl Bindings {
    fn add(&mut self, name: String, value: &Expr) {
        self.0
            .entry(name)
            .and_modify(|seen| *seen = None)
            .or_insert_with(|| Some(value.clone()));
    }

    fn get(&self, path: &syn::ExprPath) -> Option<&Expr> {
        let name = path.path.segments.last()?.ident.to_string();
        self.0.get(&name)?.as_ref()
    }

    /// The value of an expression made of constants.
    fn constant(&self, expr: &Expr, depth: usize) -> Option<f64> {
        if depth == 0 {
            return None;
        }
        let value = |expr: &Expr| self.constant(expr, depth - 1);
        match expr {
            Expr::Lit(lit) => match &lit.lit {
                Lit::Int(int) => int.base10_digits().parse().ok(),
                Lit::Float(float) => float.base10_digits().parse().ok(),
                _ => None,
            },
            Expr::Paren(inner) => value(&inner.expr),
            Expr::Group(inner) => value(&inner.expr),
            Expr::Cast(cast) => value(&cast.expr),
            Expr::Unary(unary) if matches!(unary.op, UnOp::Neg(_)) => Some(-value(&unary.expr)?),
            Expr::Binary(binary) => {
                let (a, b) = (value(&binary.left)?, value(&binary.right)?);
                match binary.op {
                    BinOp::Add(_) => Some(a + b),
                    BinOp::Sub(_) => Some(a - b),
                    BinOp::Mul(_) => Some(a * b),
                    BinOp::Div(_) => Some(a / b),
                    _ => None,
                }
            }
            Expr::Path(path) => value(self.get(path)?),
            // `TimeDelta::from_days(1).as_nanos()`
            Expr::MethodCall(call) if call.method == "as_nanos" => {
                let Expr::Call(inner) = &*call.receiver else {
                    return None;
                };
                let (unit, arg) = time_constructor(inner)?;
                Some(value(arg)? * unit)
            }
            _ => None,
        }
    }

    /// Whether an expression is the time itself, perhaps in other units,
    /// rather than a time of day (`%`) or time elapsed (`-`).
    fn is_absolute_time(&self, expr: &Expr, depth: usize) -> bool {
        if depth == 0 {
            return false;
        }
        let absolute = |expr: &Expr| self.is_absolute_time(expr, depth - 1);
        match expr {
            Expr::Paren(inner) => absolute(&inner.expr),
            Expr::Group(inner) => absolute(&inner.expr),
            Expr::Cast(cast) => absolute(&cast.expr),
            Expr::Reference(inner) => absolute(&inner.expr),
            Expr::Field(field) => {
                matches!(&field.member, Member::Named(name) if name == "close_ts" || name == "open_ts")
            }
            Expr::MethodCall(call) => match call.method.to_string().as_str() {
                "now" => true,
                "as_nanos" | "as_millis" | "div_euclid" => absolute(&call.receiver),
                _ => false,
            },
            Expr::Binary(binary) => match binary.op {
                BinOp::Add(_) | BinOp::Mul(_) => absolute(&binary.left) || absolute(&binary.right),
                BinOp::Div(_) => absolute(&binary.left),
                BinOp::Sub(_) => {
                    absolute(&binary.left) && self.constant(&binary.right, depth - 1).is_some()
                }
                _ => false,
            },
            Expr::Path(path) => self.get(path).is_some_and(absolute),
            _ => false,
        }
    }
}

fn time_constructor(call: &syn::ExprCall) -> Option<(f64, &Expr)> {
    let Expr::Path(path) = &*call.func else {
        return None;
    };
    let unit = time_unit(&path.path.segments.last()?.ident.to_string())?;
    Some((unit, call.args.first()?))
}

/// Visits the expressions a macro was given, as far as they parse as such.
fn macro_arguments(mac: &syn::Macro) -> Vec<Expr> {
    let parse = |input: ParseStream<'_>| {
        let mut out = Vec::new();
        while let Ok(expr) = input.parse::<Expr>() {
            out.push(expr);
            if input.parse::<syn::Token![,]>().is_err() && input.parse::<syn::Token![;]>().is_err()
            {
                break;
            }
        }
        // Whatever is left (a pattern, say) isn't an expression.
        input.step(|cursor| {
            let mut rest = *cursor;
            while let Some((_, next)) = rest.token_tree() {
                rest = next;
            }
            Ok(((), rest))
        })?;
        Ok(out)
    };
    parse.parse2(mac.tokens.clone()).unwrap_or_default()
}

/// First pass: what names stand for.
#[derive(Default)]
struct Collector {
    bindings: Bindings,
    modules: Vec<String>,
    imports: usize,
}

impl<'ast> Visit<'ast> for Collector {
    fn visit_item_const(&mut self, item: &'ast syn::ItemConst) {
        self.bindings.add(item.ident.to_string(), &item.expr);
        visit::visit_item_const(self, item);
    }

    fn visit_item_static(&mut self, item: &'ast syn::ItemStatic) {
        self.bindings.add(item.ident.to_string(), &item.expr);
        visit::visit_item_static(self, item);
    }

    fn visit_impl_item_const(&mut self, item: &'ast syn::ImplItemConst) {
        self.bindings.add(item.ident.to_string(), &item.expr);
        visit::visit_impl_item_const(self, item);
    }

    fn visit_local(&mut self, local: &'ast syn::Local) {
        let pat = match &local.pat {
            Pat::Type(typed) => &*typed.pat,
            pat => pat,
        };
        if let (Pat::Ident(name), Some(init)) = (pat, &local.init) {
            self.bindings.add(name.ident.to_string(), &init.expr);
        }
        visit::visit_local(self, local);
    }

    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        self.modules.push(item.ident.to_string());
        visit::visit_item_mod(self, item);
    }

    fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
        self.imports += 1;
        visit::visit_item_use(self, item);
    }
}

/// Second pass: imports, and constants that are dates.
struct Checker<'a> {
    names: &'a Collector,
    problem: Option<String>,
}

const LOOKUP_DEPTH: usize = 64;

impl Checker<'_> {
    fn reject(&mut self, span: proc_macro2::Span, message: impl Into<String>) {
        let line = span.start().line;
        self.problem
            .get_or_insert_with(|| format!("line {line}: {}", message.into()));
    }

    /// `path` is what comes before `tree` in an import.
    fn check_import(&mut self, path: &mut Vec<String>, tree: &UseTree) {
        let name = match tree {
            UseTree::Path(step) => {
                let depth = path.len();
                path.push(step.ident.to_string());
                self.check_import(path, &step.tree);
                path.truncate(depth);
                return;
            }
            UseTree::Group(group) => {
                for tree in &group.items {
                    self.check_import(path, tree);
                }
                return;
            }
            UseTree::Name(name) => name.ident.to_string(),
            UseTree::Rename(rename) => rename.ident.to_string(),
            UseTree::Glob(_) => "*".to_owned(),
        };
        let mut full = path.clone();
        full.push(name);
        let clean = |name: &String| name.strip_prefix("r#").unwrap_or(name).to_owned();
        let full: Vec<String> = full.iter().map(clean).collect();
        let root = full[0].as_str();
        if is_std(root) {
            let problem = match full.get(1).map(String::as_str) {
                None => Some(format!("import what you need from `{root}`, not all of it")),
                Some("*" | "self") => {
                    Some(format!("import what you need from `{root}`, not all of it"))
                }
                Some(module) => std_problem(root, module),
            };
            if let Some(problem) = problem {
                self.reject(tree.span(), problem);
            }
            return;
        }
        // Types can be imported from too (`use Side::Buy`).
        let known = matches!(root, "tape_guest" | "crate" | "self" | "super")
            || root.starts_with(|c: char| c.is_uppercase())
            || self.names.modules.iter().any(|module| module == root);
        if !known {
            self.reject(
                tree.span(),
                format!("`{root}` is not available; only std and tape_guest are"),
            );
        }
    }
}

impl<'ast> Visit<'ast> for Checker<'_> {
    fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
        self.check_import(&mut Vec::new(), &item.tree);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        for expr in macro_arguments(mac) {
            // The arguments are a copy, so visit them as their own tree.
            let mut inner = Checker {
                names: self.names,
                problem: None,
            };
            inner.visit_expr(&expr);
            if let Some(problem) = inner.problem {
                self.problem.get_or_insert(problem);
            }
        }
        visit::visit_macro(self, mac);
    }

    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if let Some((unit, arg)) = time_constructor(call)
            && let Some(value) = self.names.bindings.constant(arg, LOOKUP_DEPTH)
            && (value * unit).abs() >= LONGEST_DURATION
        {
            self.reject(
                call.span(),
                "this builds a fixed date, which is not allowed; the strategy must work on any period",
            );
        }
        visit::visit_expr_call(self, call);
    }

    fn visit_expr_binary(&mut self, binary: &'ast syn::ExprBinary) {
        let comparison = matches!(
            binary.op,
            BinOp::Lt(_) | BinOp::Le(_) | BinOp::Gt(_) | BinOp::Ge(_) | BinOp::Eq(_) | BinOp::Ne(_)
        );
        if comparison {
            let bindings = &self.names.bindings;
            let is_date = |time: &Expr, constant: &Expr| {
                bindings.is_absolute_time(time, LOOKUP_DEPTH)
                    && bindings
                        .constant(constant, LOOKUP_DEPTH)
                        .is_some_and(|value| value.abs() >= SMALLEST_DATE)
            };
            if is_date(&binary.left, &binary.right) || is_date(&binary.right, &binary.left) {
                self.reject(
                    binary.span(),
                    "this compares the time with a fixed date, which is not allowed; \
                     use time of day, day of week or time elapsed",
                );
            }
        }
        visit::visit_expr_binary(self, binary);
    }
}

fn check(source: &str) -> Result<(), String> {
    let lexed: TokenStream = source.parse().map_err(|err: proc_macro2::LexError| {
        format!("line {}: not valid Rust: {err}", err.span().start().line)
    })?;
    let tokens = flatten(lexed)?;
    check_tokens(&tokens)?;

    let file = syn::parse_file(source)
        .map_err(|err| format!("line {}: not valid Rust: {err}", err.span().start().line))?;
    let mut names = Collector::default();
    names.visit_file(&file);
    // Macro arguments aren't parsed as items, so an import in one would go
    // unchecked.
    let written = tokens
        .iter()
        .filter(|(_, token)| matches!(token, Token::Ident(name) if name == "use"))
        .count();
    if written != names.imports {
        return Err("`use` inside a macro call is not allowed".into());
    }
    let mut checker = Checker {
        names: &names,
        problem: None,
    };
    checker.visit_file(&file);
    checker.problem.map_or(Ok(()), Err)
}

/// Checks model-written source before it is compiled. Returns the reason
/// it was rejected, if it was.
pub fn check_source(source: &str) -> Result<(), String> {
    if source.len() > MAX_BYTES {
        return Err(format!(
            "the source is {} bytes; the limit is {MAX_BYTES}",
            source.len()
        ));
    }
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("source check".into())
            .stack_size(PARSER_STACK)
            .spawn_scoped(scope, || check(source))
            .map_err(|err| format!("couldn't start the source check: {err}"))?
            .join()
            .unwrap_or_else(|_| Err("the source check failed on this file".into()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const OK: &str = "use tape_guest::*;\nstruct S;\nexport_strategy!(S);\n";

    fn verdict(item: &str) -> Result<(), String> {
        check_source(&format!("{OK}{item}\n"))
    }

    /// The same, for code inside a callback.
    fn in_callback(body: &str) -> Result<(), String> {
        verdict(&format!(
            "impl Strategy for S {{ fn name(&self) -> String {{ String::new() }}\n\
             fn on_bar(&mut self, ctx: &mut Ctx, bar: &Bar) {{ {body} }} }}"
        ))
    }

    fn assert_rejected(result: Result<(), String>, case: &str, reason: &str) {
        match result {
            Err(message) => assert!(
                message.contains(reason),
                "{case}\n  expected {reason:?}, got {message:?}"
            ),
            Ok(()) => panic!("should reject: {case}"),
        }
    }

    #[test]
    fn accepts_plain_strategies() {
        assert_eq!(check_source(OK), Ok(()));
        for item in [
            "const LOT: i64 = 100_000_000; // 1.0 in raw units, not 1735689600",
            "/// Since 1735689600 this comment has been fine.\n#[derive(Clone, Default)] struct T { env: f64 }",
            "use std::collections::{BTreeMap, VecDeque};\nuse Side::Buy;",
            "mod inner { pub const X: i64 = 1; }\nuse inner::X;",
            "#![allow(dead_code)]",
        ] {
            // Crate attributes have to come first.
            let source = if item.starts_with("#!") {
                format!("{item}\n{OK}")
            } else {
                format!("{OK}{item}\n")
            };
            assert_eq!(check_source(&source), Ok(()), "{item}");
        }
        for body in [
            "let std = 1.5; let z = std as f64 / 2.0; if !(z > 1.0) { return; }",
            "ctx.log(&format!(\"unsafe include_str! std::fs mod x; {}\", bar.close));",
            "if bar.close_ts - bar.open_ts > TimeDelta::from_mins(90) {}",
            "let day = TimeDelta::from_days(1).as_nanos(); if bar.close_ts.as_nanos() % day > day / 2 {}",
            "let minute = bar.close_ts.as_nanos() / TimeDelta::from_mins(1).as_nanos(); if minute % 1440 >= 1200 {}",
            "let start = Timestamp::from_nanos(0); if bar.close_ts.as_nanos() - start.as_nanos() > 3_600 * 1_000_000 * 1_000 {}",
            "let hash = 0x9e37_79b9_7f4a_7c15_u64;",
            "let x = std::cmp::max(1, 2); std::assert!(x > 0);",
        ] {
            assert_eq!(in_callback(body), Ok(()), "{body}");
        }
        let reference = include_str!("../../../guests/sma-cross/src/lib.rs");
        assert_eq!(check_source(reference), Ok(()));
    }

    /// Everything the published experiment compiled still passes, so the
    /// check rejects tricks and not ordinary strategies.
    #[test]
    fn accepts_every_published_strategy() {
        let runs = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../results/lab");
        let mut checked = 0;
        for run in ["full-1", "pilot-1"] {
            for entry in std::fs::read_dir(runs.join(run).join("code")).unwrap() {
                let path = entry.unwrap().path();
                let source = std::fs::read_to_string(&path).unwrap();
                assert_eq!(check_source(&source), Ok(()), "{}", path.display());
                checked += 1;
            }
        }
        assert_eq!(checked, 230);
    }

    #[test]
    fn spelling_does_not_hide_compile_time_reads() {
        for item in [
            "const D: &str = include_str!(\"../../data/test.csv\");",
            // The bypass the audit found.
            "const D: &str = include_str ! (\"../../../probe-secret.txt\");",
            "const D: &str = include_str/* */!(\"x\");",
            "const D: &str = include_str\n!\n{\"x\"};",
            "const D: &str = r#include_str!(\"x\");",
            "const D: &str = std::include_str!(\"x\");",
            "use std::include_str as harmless;\nconst D: &str = harmless!(\"x\");",
            "const D: &[u8] = include_bytes ! (\"x\");",
            "include ! (\"other.rs\");",
            "#[doc = include_str ! (\"x\")] struct T;",
        ] {
            assert_rejected(verdict(item), item, "reads files at compile time");
        }
        for item in [
            "const D: &str = env ! (\"HOME\");",
            "const D: Option<&str> = option_env ! (\"HOME\");",
        ] {
            assert_rejected(verdict(item), item, "reads the build environment");
        }
        let renamed = "use core::env as e;\nconst D: &str = e!(\"HOME\");";
        assert_rejected(verdict(renamed), renamed, "no environment");
        let nested = "ctx.log(&format!(\"{}\", include_str ! (\"x\")));";
        assert_rejected(in_callback(nested), nested, "reads files");
    }

    #[test]
    fn macros_cannot_be_used_to_assemble_code() {
        let item = "macro_rules! m { ($a:ident) => { $a!(\"x\") } }";
        assert_rejected(verdict(item), item, "macro_rules");
        let item = "const D: &str = file!();";
        assert_rejected(verdict(item), item, "macro `file!`");
        let body = "let v = vec![{ use std as s; s::fs::read(\"x\") }];";
        assert_rejected(in_callback(body), body, "inside a macro call");
    }

    #[test]
    fn code_must_come_from_this_file_and_the_sdk() {
        for (item, reason) in [
            ("mod helpers;", "single file"),
            ("mod\nhelpers\n;", "single file"),
            ("#[path = \"x.rs\"] mod helpers {}", "#[path]"),
            ("# [ path = \"x.rs\" ] mod helpers {}", "#[path]"),
            (
                "#[cfg_attr(all(), path = \"x.rs\")] mod helpers {}",
                "#[cfg_attr]",
            ),
            ("extern crate alloc;", "`extern`"),
            ("extern   \"C\" { fn now() -> i64; }", "`extern`"),
            ("#[unsafe(no_mangle)] fn tape_on_start() {}", "attribute"),
            ("fn f() { unsafe { } }", "`unsafe`"),
            ("use serde::Serialize;", "only std and tape_guest"),
        ] {
            assert_rejected(verdict(item), item, reason);
        }
        assert_rejected(
            check_source(&format!("#![no_std]\n{OK}")),
            "#![no_std]",
            "#![no_std]",
        );
    }

    #[test]
    fn only_computing_parts_of_std_are_available() {
        for (item, reason) in [
            ("use std::fs;", "no files"),
            ("use std::{collections::HashMap, fs::File};", "no files"),
            ("use std :: { time :: Instant };", "no clock"),
            ("use std as s;", "not all of it"),
            ("use {std as s};", "not all of it"),
            ("use std::*;", "not all of it"),
            ("use std::{self as s};", "not all of it"),
            ("use core::arch::wasm32;", "`core::arch`"),
        ] {
            assert_rejected(verdict(item), item, reason);
        }
        for (body, reason) in [
            ("let now = std::time::SystemTime::now();", "no clock"),
            ("let now = ::std :: time::SystemTime::now();", "no clock"),
            ("let _ = std::/**/fs::read(\"x\");", "no files"),
            ("let v = vec![std::net::Ipv4Addr::LOCALHOST];", "no network"),
        ] {
            assert_rejected(in_callback(body), body, reason);
        }
    }

    #[test]
    fn dates_are_rejected_however_they_are_written() {
        for (body, reason) in [
            (
                "if bar.open_ts.as_nanos() > 1_735_689_600_000_000_000 {}",
                "10 or more digits",
            ),
            ("let jan_2025: i64 = 1735689600;", "10 or more digits"),
            ("let jan_2025: i64 = 0x6774_8580;", "10 or more digits"),
            (
                "let t: i64 = \"1735689600\".parse().unwrap();",
                "10 or more digits",
            ),
            ("let t = Timestamp::from_ymd(2025, 1, 1);", "calendar dates"),
            ("if bar.close_ts.date().0 == 2025 {}", "calendar dates"),
            ("if bar.close_ts . date ( ).0 == 2025 {}", "calendar dates"),
            (
                "if Timestamp::date(bar.close_ts).0 == 2025 {}",
                "calendar dates",
            ),
            // The other bypass the audit found.
            (
                "if bar.close_ts > Timestamp::from_secs(20_605 * 86_400) {}",
                "fixed date",
            ),
            (
                "let d = 20_605; let s = d * 86_400; if bar.close_ts > Timestamp::from_secs(s) {}",
                "fixed date",
            ),
            (
                "if bar.close_ts > Timestamp::from_secs(1.78e9 as i64) {}",
                "fixed date",
            ),
            (
                "if bar.close_ts > Timestamp::EPOCH + TimeDelta::from_days(20_605) {}",
                "fixed date",
            ),
            (
                "ctx.log(if matches!(bar.close_ts > Timestamp::from_secs(20_605 * 86_400), true) { \"a\" } else { \"b\" });",
                "fixed date",
            ),
            (
                "let day = bar.close_ts.as_nanos() / TimeDelta::from_days(1).as_nanos(); if day >= 20_605 {}",
                "compares the time",
            ),
            (
                "if 2_943 < ctx.now().as_nanos() / TimeDelta::from_days(7).as_nanos() {}",
                "compares the time",
            ),
        ] {
            assert_rejected(in_callback(body), body, reason);
        }
        let named = "const CUTOFF: i64 = 20_605;\nfn f(t: Timestamp) -> bool { t > Timestamp::from_secs(CUTOFF * 86_400) }";
        assert_rejected(verdict(named), named, "fixed date");
    }

    #[test]
    fn a_strategy_must_be_registered_in_code() {
        for source in [
            "struct S;",
            "struct S; // export_strategy!(S);",
            "const X: &str = \"export_strategy!(S)\";",
        ] {
            assert_rejected(check_source(source), source, "export_strategy!");
        }
    }

    #[test]
    fn hostile_input_is_refused_not_crashed_on() {
        let deep = format!(
            "{OK}const X: i64 = {}1{};",
            "(".repeat(5_000),
            ")".repeat(5_000)
        );
        assert_rejected(check_source(&deep), "deep brackets", "nested too deeply");
        let huge = format!("{OK}//{}", "x".repeat(MAX_BYTES));
        assert_rejected(check_source(&huge), "a huge file", "the limit is");
        assert_rejected(verdict("fn f( {"), "unbalanced", "not valid Rust");
        // Long chains nest just as deeply once parsed.
        for (n, allowed) in [(9_000, true), (50_000, false)] {
            let chain = format!("{OK}const X: i64 = 1{};", "+1".repeat(n));
            assert_eq!(check_source(&chain).is_ok(), allowed);
        }
        for (n, allowed) in [(19_000, true), (100_000, false)] {
            let minus = format!("{OK}const X: i64 = {}1;", "-".repeat(n));
            assert_eq!(check_source(&minus).is_ok(), allowed);
        }
    }
}
