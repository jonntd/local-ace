use std::cell::RefCell;
use tree_sitter::{Language, Node, Parser};

#[derive(Debug, Clone)]
pub struct ExtractedSymbol {
    pub name: String,
    pub qualified_name: String,
    pub kind: String,
    pub signature: String,
    pub visibility: String,
    pub start_line: u32,
    pub end_line: u32,
    pub start_byte: usize,
    pub end_byte: usize,
    pub arity: Option<u32>,
    /// `(parameter name, parameter type)` for functions and methods.
    ///
    /// This is what lets a receiver call resolve: `store.fts_search()` arrives with the
    /// receiver `store`, which is a variable, not a type. The type level used to compare
    /// that against `qualified_name`, so it only ever fired when the receiver happened to
    /// be spelled like a type -- `AceError`, `Vec`, `String` -- and method calls to
    /// workspace types resolved at 9.6%.
    pub params: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub struct ExtractedImport {
    pub raw_specifier: String,
    pub imported_name: String,
    pub local_alias: String,
    pub is_reexport: bool,
    pub line: u32,
}

#[derive(Debug, Clone)]
pub struct ExtractedCall {
    pub caller_symbol_idx: Option<usize>,
    pub callee_name: String,
    pub receiver_hint: Option<String>,
    pub call_arity: Option<u32>,
    pub call_line: u32,
    /// PRD §5.8 edge kind. `calls` for a call site; `extends` / `implements` / `instantiates` /
    /// `references` for the type-level relations. The resolver is kind-agnostic (it resolves
    /// every unresolved row by name), so this only has to be right for the graph consumers:
    /// `load_weighted_file_graph` weights each kind differently, and `find_callers` filters to
    /// `calls` so `ace_find_references` keeps reporting call sites only.
    pub edge_kind: &'static str,
}

#[derive(Debug, Default)]
pub struct AstExtractResult {
    pub symbols: Vec<ExtractedSymbol>,
    pub imports: Vec<ExtractedImport>,
    pub calls: Vec<ExtractedCall>,
}

fn get_language(lang: &str) -> Option<Language> {
    match lang {
        "rust" => Some(tree_sitter_rust::LANGUAGE.into()),
        "python" => Some(tree_sitter_python::LANGUAGE.into()),
        "javascript" => Some(tree_sitter_javascript::LANGUAGE.into()),
        "typescript" => Some(tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()),
        "tsx" => Some(tree_sitter_typescript::LANGUAGE_TSX.into()),
        "go" => Some(tree_sitter_go::LANGUAGE.into()),
        "java" => Some(tree_sitter_java::LANGUAGE.into()),
        "cpp" | "c" => Some(tree_sitter_cpp::LANGUAGE.into()),
        _ => None,
    }
}

thread_local! {
    static TS_PARSER: RefCell<Parser> = RefCell::new(Parser::new());
}

pub fn extract_symbols_and_calls(lang: &str, source: &str) -> AstExtractResult {
    let Some(ts_lang) = get_language(lang) else {
        return AstExtractResult::default();
    };
    let tree = TS_PARSER.with(|cell| {
        let mut parser = cell.borrow_mut();
        if parser.set_language(&ts_lang).is_err() {
            return None;
        }
        parser.parse(source, None)
    });
    let Some(tree) = tree else {
        return AstExtractResult::default();
    };
    let mut out = AstExtractResult::default();
    let bytes = source.as_bytes();
    walk_node(tree.root_node(), lang, bytes, None, None, &mut out);
    out
}

fn node_text<'a>(node: Node, bytes: &'a [u8]) -> &'a str {
    node.utf8_text(bytes).unwrap_or("")
}

/// Builds a one-line signature from the declaration header only, i.e. everything before
/// the body node. Slicing at the body keeps parameter lists intact (a plain `split(':')`
/// used to truncate Rust/TS signatures and made arity inference impossible).
fn make_signature(node: Node, bytes: &[u8]) -> String {
    let end = node
        .child_by_field_name("body")
        .map(|b| b.start_byte())
        .unwrap_or_else(|| node.end_byte())
        .min(bytes.len())
        .max(node.start_byte());
    let raw = String::from_utf8_lossy(&bytes[node.start_byte()..end]);
    let header = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let header = header.trim_end_matches([':', ';']).trim();
    let truncated: String = if header.chars().count() > 240 {
        let mut s: String = header.chars().take(237).collect();
        s.push_str("...");
        s
    } else {
        header.to_string()
    };
    truncated
}

/// Splits on commas that are not nested inside `()`, `<>`, `[]`, `{}` or string literals.
///
/// `apostrophe_opens_string` is false only for Rust, and it has to be a parameter rather than
/// a heuristic: `'` is a string delimiter in Python, JS, Go, C/C++ and Java, but in Rust
/// `&'a str` is a *lifetime*. Treating the lifetime as a quote swallowed every comma up to the
/// next apostrophe -- `x: &'a str, y: &'b str` split into one parameter instead of two, so
/// `infer_param_arity` reported arity 1 and the L3 receiver join, which orders candidates by
/// arity, lost its discriminator. No local rule can tell `'a` from a one-char literal `'a'`
/// without knowing the language, and Rust has no single-quoted strings to protect.
fn split_top_level(input: &str, apostrophe_opens_string: bool) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut prev = '\0';
    for (idx, ch) in input.char_indices() {
        let prev_ch = prev;
        prev = ch;
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' => quote = Some(ch),
            '\'' if apostrophe_opens_string => quote = Some(ch),
            '(' | '<' | '[' | '{' => depth += 1,
            // `->` / `=>` end in `>` but are not closing brackets. Counting that `>` drove
            // depth negative, so commas inside a return tuple (`Fn() -> (u8, u8)`) split
            // one parameter into three. Clamping at zero also absorbs stray `>` in default
            // expressions such as `int f(int x = a > b, int y = 0)`.
            '>' if prev_ch != '-' && prev_ch != '=' => depth = (depth - 1).max(0),
            ')' | ']' | '}' => depth = (depth - 1).max(0),
            ',' if depth <= 0 => {
                out.push(&input[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    out.push(&input[start..]);
    out
}

/// Returns the text between the parameter list's `(` and its matching `)`, ignoring string
/// literals.
///
/// The opening paren is the first one *outside* any `<...>`: a generic bound can contain one
/// (`fn f<F: Fn(u8, u8)>(x: F)`), and taking the first `(` in the header made the bound's
/// parameter list look like the function's -- reporting two parameters for a one-parameter
/// function.
fn param_list<'a>(lang: &str, sig: &'a str, apostrophe_opens_string: bool) -> Option<&'a str> {
    let mut search_from = 0usize;
    // Go methods put a receiver parameter list `(s *Store)` between `func` and the method
    // name. Skip that first parenthesised group so we infer arity from the actual parameters.
    if lang == "go" && sig.starts_with("func (") {
        let mut depth = 0i32;
        for (idx, ch) in sig.char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        search_from = idx + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    let slice = &sig[search_from..];
    let mut angle = 0i32;
    let mut start = None;
    let mut prev = '\0';
    for (idx, ch) in slice.char_indices() {
        let prev_ch = prev;
        prev = ch;
        match ch {
            '<' => angle += 1,
            // `->` / `=>` inside a generic bound end in `>`, not the generic closer.
            // Decrementing angle on it made `fn f<F: Fn() -> (u8, u8)>(x: F)` treat the
            // bound's return tuple `(` as the function's parameter list.
            '>' if angle > 0 && prev_ch != '-' && prev_ch != '=' => angle -= 1,
            '(' if angle == 0 => {
                start = Some(search_from + idx);
                break;
            }
            _ => {}
        }
    }
    let start = start?;
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (offset, ch) in sig[start..].char_indices() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' => quote = Some(ch),
            '\'' if apostrophe_opens_string => quote = Some(ch),
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&sig[start + 1..start + offset]);
                }
            }
            _ => {}
        }
    }
    None
}

fn infer_param_arity(lang: &str, sig: &str) -> Option<u32> {
    let apostrophe_opens_string = lang != "rust";
    let inner = param_list(lang, sig, apostrophe_opens_string)?.trim();
    if inner.is_empty() {
        return Some(0);
    }
    let parts: Vec<&str> = split_top_level(inner, apostrophe_opens_string)
        .into_iter()
        .map(|s| s.trim())
        .filter(|s| {
            !s.is_empty()
                && *s != "self"
                && *s != "&self"
                && *s != "&mut self"
                && *s != "mut self"
                && *s != "cls"
                && *s != "*args"
                && *s != "**kwargs"
                // PEP 570 separators: `/` ends positional-only parameters, bare `*`
                // starts keyword-only ones. Neither is a parameter, but a comma split
                // used to count both, so `def f(a, /, b, *, c)` reported arity 5.
                && *s != "/"
                && *s != "*"
        })
        .collect();
    Some(parts.len() as u32)
}

/// Returns the module specifier of a CommonJS `require('./x')` call, or `None` when this node
/// is not one.
///
/// Only a plain `require` identifier with exactly one string-literal argument qualifies.
/// `require(name)` cannot be known statically, `module.require('./x')` is a member call, and
/// grep-style comment nodes inside the argument list are skipped rather than counted.
fn require_specifier(lang: &str, node: Node, bytes: &[u8]) -> Option<String> {
    if !matches!(lang, "javascript" | "typescript" | "tsx") {
        return None;
    }
    let func = node.child_by_field_name("function")?;
    if func.kind() != "identifier" || node_text(func, bytes) != "require" {
        return None;
    }
    let args = node.child_by_field_name("arguments")?;
    let mut cursor = args.walk();
    let mut literal: Option<Node> = None;
    for child in args.named_children(&mut cursor) {
        if child.kind() == "comment" {
            continue;
        }
        if literal.is_some() || child.kind() != "string" {
            return None;
        }
        literal = Some(child);
    }
    let raw = node_text(literal?, bytes).trim();
    let spec = raw.trim_matches(['\'', '"']).trim();
    if spec.is_empty() {
        return None;
    }
    Some(spec.to_string())
}

fn infer_call_arity(call_node: Node) -> Option<u32> {
    let args_node = call_node
        .child_by_field_name("arguments")
        .or_else(|| call_node.child_by_field_name("argument_list"))?;
    let mut count = 0u32;
    let mut cursor = args_node.walk();
    for child in args_node.children(&mut cursor) {
        if child.is_named() && child.kind() != "comment" {
            count += 1;
        }
    }
    Some(count)
}

/// Reduces a written type to the bare name we can look up: `&mut crate::db::Store<T>`
/// becomes `Store`.
///
/// Only capitalised names survive. `dyn`, `mut` and lifetimes are not types anyone defined
/// here, and keeping them would just add rows that can never match a symbol.
fn normalize_type_name(raw: &str) -> Option<String> {
    let mut t = raw.trim();
    // Peel references, lifetimes, mutability and impl-Trait wrappers, in whatever order they
    // appear. A lifetime (`'a Store` / `'static mut Store`) is a token of its own: keeping the
    // word after it used to keep `mut` instead of the type name, dropping the whole parameter.
    loop {
        let before = t;
        t = t.trim_start_matches('&').trim_start();
        if let Some(rest) = t.strip_prefix('\'') {
            t = rest
                .split_once(char::is_whitespace)
                .map(|(_, after)| after.trim_start())
                .unwrap_or("");
        }
        t = t.trim_start_matches("mut ").trim_start();
        t = t.trim_start_matches("impl ").trim_start();
        if t == before {
            break;
        }
    }
    // A generic parameter list is not part of the name.
    let head: &str = t.split(['<', '(', '[', ' ', ',']).next().unwrap_or("");
    let last = head.rsplit("::").next().unwrap_or(head).trim();
    let last = last.trim_end_matches(';');
    if last.is_empty() || !last.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
        return None;
    }
    if last.len() > 64 {
        return None;
    }
    Some(last.to_string())
}

/// Collects `(name, type)` for each parameter of a function-like node.
///
/// `child_by_field_name("type")` is the one thing every tree-sitter grammar we ship agrees
/// on: Rust's `parameter`, Go's `parameter_declaration`, Java's `formal_parameter` and C's
/// `parameter_declaration` all expose it. Python has no annotations and yields nothing,
/// which is correct rather than a gap.
fn extract_param_types(node: Node, bytes: &[u8]) -> Vec<(String, String)> {
    let Some(params) = node
        .child_by_field_name("parameters")
        .or_else(|| node.child_by_field_name("parameter"))
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut cursor = params.walk();
    for child in params.children(&mut cursor) {
        if !child.is_named() {
            continue;
        }
        let Some(ty_node) = child.child_by_field_name("type") else {
            continue;
        };
        let Some(ty) = normalize_type_name(node_text(ty_node, bytes)) else {
            continue;
        };
        let name = child
            .child_by_field_name("pattern")
            .or_else(|| child.child_by_field_name("name"))
            .or_else(|| child.child_by_field_name("declarator"))
            .map(|n| node_text(n, bytes))
            .unwrap_or("");
        // `declarator` can be `*name` or `name[]`; keep the identifier run.
        let name: String = name
            .chars()
            .skip_while(|c| !c.is_alphanumeric() && *c != '_')
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if name.is_empty() || name.len() > 64 {
            continue;
        }
        out.push((name, ty));
    }
    out
}
fn expand_rust_use_tree(
    prefix: &str,
    tree: &str,
    is_reexport: bool,
    line: u32,
    out: &mut Vec<ExtractedImport>,
) {
    // Iterative work stack with a nesting ceiling avoids stack overflow and quadratic blowup
    // on pathologically deep `use a::{a::{...}}` trees within the 1 MiB file limit.
    const MAX_USE_TREE_DEPTH: usize = 64;
    let mut stack: Vec<(String, String, usize)> = vec![(prefix.to_string(), tree.to_string(), 0)];
    while let Some((cur_prefix, cur_tree, depth)) = stack.pop() {
        let cur_tree = cur_tree.trim();
        if cur_tree.is_empty() {
            continue;
        }
        if let (Some(brace_start), Some(brace_end)) = (cur_tree.find('{'), cur_tree.rfind('}')) {
            if brace_end > brace_start {
                if depth >= MAX_USE_TREE_DEPTH {
                    continue;
                }
                let head = cur_tree[..brace_start].trim().trim_end_matches("::");
                let next_prefix = match (cur_prefix.is_empty(), head.is_empty()) {
                    (true, true) => String::new(),
                    (true, false) => head.to_string(),
                    (false, true) => cur_prefix,
                    (false, false) => format!("{}::{}", cur_prefix, head),
                };
                let inside = &cur_tree[brace_start + 1..brace_end];
                let items: Vec<&str> = split_top_level(inside, false);
                for item in items.into_iter().rev() {
                    stack.push((next_prefix.clone(), item.to_string(), depth + 1));
                }
                continue;
            }
        }
        let (path_part, alias) = if let Some((a, b)) = cur_tree.split_once(" as ") {
            (a.trim(), Some(b.trim()))
        } else {
            (cur_tree, None)
        };
        if path_part.is_empty() || path_part == "*" {
            continue;
        }
        let full = if path_part == "self" {
            cur_prefix
        } else if cur_prefix.is_empty() {
            path_part.to_string()
        } else {
            format!("{}::{}", cur_prefix, path_part)
        };
        let orig = full.rsplit("::").next().unwrap_or(&full).trim().to_string();
        if orig.is_empty() || orig == "*" {
            continue;
        }
        let local_alias = alias.map(str::to_string).unwrap_or_else(|| orig.clone());
        out.push(ExtractedImport {
            raw_specifier: full,
            imported_name: orig,
            local_alias,
            is_reexport,
            line,
        });
    }
}

fn parse_import_statement(lang: &str, raw: &str, line: u32, out: &mut Vec<ExtractedImport>) {
    let clean = raw.trim().trim_end_matches(';').trim();
    match lang {
        "rust" => {
            // `pub(crate)`/`pub(super)` re-exports are still re-exports; testing only
            // "pub " missed them, so `pub(crate) use inner::orig` entered the imports
            // table without the re-export flag and the chain walk in the resolver
            // never saw it.
            let is_reexport = clean.starts_with("pub ") || clean.starts_with("pub(");
            let mut body = clean;
            if let Some(rest) = body.strip_prefix("pub(") {
                if let Some((_, after)) = rest.split_once(')') {
                    body = after.trim();
                }
            } else if let Some(rest) = body.strip_prefix("pub ") {
                body = rest.trim();
            }
            let body = body.strip_prefix("use ").unwrap_or(body).trim();
            expand_rust_use_tree("", body, is_reexport, line, out);
        }
        "python" => {
            if let Some(rest) = clean.strip_prefix("from ") {
                if let Some((mod_path, names)) = rest.split_once(" import ") {
                    for item in names.trim_matches(['(', ')']).split(',') {
                        let item = item.trim();
                        if item.is_empty() || item == "*" {
                            continue;
                        }
                        let (orig, alias) = if let Some((a, b)) = item.split_once(" as ") {
                            (a.trim(), b.trim())
                        } else {
                            (item, item)
                        };
                        out.push(ExtractedImport {
                            raw_specifier: mod_path.trim().to_string(),
                            imported_name: orig.to_string(),
                            local_alias: alias.to_string(),
                            is_reexport: false,
                            line,
                        });
                    }
                }
            } else if let Some(rest) = clean.strip_prefix("import ") {
                for item in rest.split(',') {
                    let item = item.trim();
                    let (orig, alias) = if let Some((a, b)) = item.split_once(" as ") {
                        (a.trim(), b.trim())
                    } else {
                        (item, item.rsplit('.').next().unwrap_or(item))
                    };
                    if !orig.is_empty() {
                        out.push(ExtractedImport {
                            raw_specifier: orig.to_string(),
                            imported_name: orig.rsplit('.').next().unwrap_or(orig).to_string(),
                            local_alias: alias.to_string(),
                            is_reexport: false,
                            line,
                        });
                    }
                }
            }
        }
        "javascript" | "typescript" | "tsx" => {
            if let Some((left_raw, from_part)) = clean.split_once(" from ") {
                let is_reexport = clean.starts_with("export ");
                let spec = from_part
                    .trim()
                    .trim_end_matches(';')
                    .trim()
                    .trim_matches(['\'', '"']);
                if spec.is_empty() {
                    return;
                }
                let mut left = left_raw
                    .trim()
                    .strip_prefix("import ")
                    .or_else(|| left_raw.trim().strip_prefix("export "))
                    .unwrap_or(left_raw.trim())
                    .trim();
                if let Some(rest) = left.strip_prefix("type ") {
                    left = rest.trim();
                }

                if let Some(brace_s) = left.find('{') {
                    let before_brace = left[..brace_s].trim().trim_end_matches(',').trim();
                    if !before_brace.is_empty()
                        && before_brace
                            .chars()
                            .all(|c| c.is_alphanumeric() || c == '_' || c == '$')
                    {
                        out.push(ExtractedImport {
                            raw_specifier: spec.to_string(),
                            imported_name: before_brace.to_string(),
                            local_alias: before_brace.to_string(),
                            is_reexport,
                            line,
                        });
                    }
                    let inside = left[brace_s + 1..].split('}').next().unwrap_or("");
                    for item in inside.split(',') {
                        let item = item.trim();
                        let item = item.strip_prefix("type ").map(str::trim).unwrap_or(item);
                        if item.is_empty() {
                            continue;
                        }
                        let (orig, alias) = if let Some((a, b)) = item.split_once(" as ") {
                            (a.trim(), b.trim())
                        } else {
                            (item, item)
                        };
                        if !orig.is_empty() && !alias.is_empty() {
                            out.push(ExtractedImport {
                                raw_specifier: spec.to_string(),
                                imported_name: orig.to_string(),
                                local_alias: alias.to_string(),
                                is_reexport,
                                line,
                            });
                        }
                    }
                } else if left == "*" {
                    out.push(ExtractedImport {
                        raw_specifier: spec.to_string(),
                        imported_name: "*".to_string(),
                        local_alias: "*".to_string(),
                        is_reexport,
                        line,
                    });
                } else if let Some(rest) = left.strip_prefix("* as ") {
                    let alias = rest.trim();
                    if !alias.is_empty() {
                        out.push(ExtractedImport {
                            raw_specifier: spec.to_string(),
                            imported_name: "*".to_string(),
                            local_alias: alias.to_string(),
                            is_reexport,
                            line,
                        });
                    }
                } else if !left.is_empty()
                    && left
                        .chars()
                        .all(|c| c.is_alphanumeric() || c == '_' || c == '$')
                {
                    out.push(ExtractedImport {
                        raw_specifier: spec.to_string(),
                        imported_name: left.to_string(),
                        local_alias: left.to_string(),
                        is_reexport,
                        line,
                    });
                }
            }
        }
        "go" | "java" => {
            let trimmed = clean
                .trim_start_matches("import ")
                .trim_start_matches("static ")
                .trim_matches('"');
            let sym = trimmed.rsplit(['/', '.']).next().unwrap_or(trimmed).trim();
            if !sym.is_empty() && sym != "*" {
                out.push(ExtractedImport {
                    raw_specifier: trimmed.to_string(),
                    imported_name: sym.to_string(),
                    local_alias: sym.to_string(),
                    is_reexport: false,
                    line,
                });
            }
        }
        // PRD §5.4: an include pulls every name of the target file into scope, which is a
        // star import, not a named one. `imported_name`/`local_alias` are `*` so L1 can match
        // any callee against the resolved file's symbols (see the star branch in `L1_SQL`).
        // The specifier must carry an extension: `#include FOO` is a macro, and treating its
        // operand as a path would let it alias a same-named crate.
        "cpp" | "c" => {
            if let Some(rest) = clean.strip_prefix("#include") {
                let spec = rest.trim().trim_matches(['<', '>', '"']).trim();
                // A parent-relative include (`../shared/util.h`) is legitimate; the resolver,
                // not the extractor, decides whether it escapes the indexed root.
                let has_extension = spec
                    .rsplit('/')
                    .next()
                    .is_some_and(|name| name != "." && name != ".." && name.contains('.'));
                if has_extension {
                    out.push(ExtractedImport {
                        raw_specifier: spec.to_string(),
                        imported_name: "*".to_string(),
                        local_alias: "*".to_string(),
                        is_reexport: false,
                        line,
                    });
                }
            } else if let Some(rest) = clean.strip_prefix("using namespace") {
                // `using namespace mylib;` also pulls a whole namespace in, so it is a star
                // import too; resolution decides whether the name maps to a repo file.
                let ns = rest.trim();
                if !ns.is_empty()
                    && ns
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':')
                {
                    out.push(ExtractedImport {
                        raw_specifier: ns.to_string(),
                        imported_name: "*".to_string(),
                        local_alias: "*".to_string(),
                        is_reexport: false,
                        line,
                    });
                }
            } else if let Some(rest) = clean.strip_prefix("using") {
                // `using std::string;` binds the bare name `string` -- the one C/C++ import
                // form that is a named import. `using Foo = Bar;` is an alias declaration
                // (a different node) and the `=` guard keeps it out anyway.
                let target = rest.trim();
                if !target.is_empty() && !target.contains('=') {
                    let name = target.rsplit("::").next().unwrap_or(target).trim();
                    if !name.is_empty()
                        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                    {
                        out.push(ExtractedImport {
                            raw_specifier: target.to_string(),
                            imported_name: name.to_string(),
                            local_alias: name.to_string(),
                            is_reexport: false,
                            line,
                        });
                    }
                }
            }
        }
        _ => {}
    }
}

fn walk_node(
    node: Node,
    lang: &str,
    bytes: &[u8],
    scope_prefix: Option<&str>,
    current_sym_idx: Option<usize>,
    out: &mut AstExtractResult,
) {
    // Iterative DFS, not recursion: `walk_node` recursed once per tree level, and a
    // pathological but legal source (1 MiB of nested parentheses is a ~1M-level tree)
    // aborted the whole process with a stack overflow mid-index. The explicit stack
    // walks any tree tree-sitter produces. Children are pushed in reverse so they pop
    // left-to-right, keeping the exact pre-order the recursive form had.
    let mut stack: Vec<(Node<'_>, Option<String>, Option<usize>)> =
        vec![(node, scope_prefix.map(str::to_string), current_sym_idx)];
    while let Some((node, scope_prefix_owned, current_sym_idx)) = stack.pop() {
        let kind = node.kind();
        let scope_prefix: Option<&str> = scope_prefix_owned.as_deref();
        let mut next_scope: Option<String> = scope_prefix.map(str::to_string);
        let mut next_sym_idx = current_sym_idx;

        // 1. Imports
        let is_import = matches!(
            (lang, kind),
            ("rust", "use_declaration")
                | ("python", "import_statement" | "import_from_statement")
                | (
                    "javascript" | "typescript" | "tsx",
                    "import_statement" | "export_statement"
                )
                | ("go", "import_spec")
                | ("java", "import_declaration")
                | ("cpp" | "c", "preproc_include" | "using_declaration")
        );
        if is_import {
            let line = (node.start_position().row + 1) as u32;
            if lang == "go" && kind == "import_spec" {
                if let Some(path_node) = node.child_by_field_name("path") {
                    let spec = node_text(path_node, bytes)
                        .trim()
                        .trim_matches(['"', '`'])
                        .trim();
                    let alias = node
                        .child_by_field_name("name")
                        .map(|n| node_text(n, bytes).trim())
                        .filter(|s| !s.is_empty());
                    if !spec.is_empty() && alias != Some("_") {
                        let (imported_name, local_alias) = if alias == Some(".") {
                            ("*".to_string(), "*".to_string())
                        } else {
                            let pkg = spec.rsplit('/').next().unwrap_or(spec).trim();
                            (pkg.to_string(), alias.unwrap_or(pkg).to_string())
                        };
                        if !imported_name.is_empty() {
                            out.imports.push(ExtractedImport {
                                raw_specifier: spec.to_string(),
                                imported_name,
                                local_alias,
                                is_reexport: false,
                                line,
                            });
                        }
                    }
                }
            } else {
                parse_import_statement(lang, node_text(node, bytes), line, &mut out.imports);
            }
        }

        // 2. Symbols (PRD §5.6 seven-language symbol node mapping)
        let sym_kind = match (lang, kind) {
            ("rust", "function_item") => Some("function"),
            ("rust", "struct_item") => Some("struct"),
            ("rust", "enum_item") => Some("enum"),
            ("rust", "trait_item") => Some("trait"),
            ("rust", "mod_item") => Some("module"),
            ("rust", "type_item") => Some("type"),
            ("rust", "const_item") => Some("const"),
            ("python", "function_definition") => Some("function"),
            ("python", "class_definition") => Some("class"),
            ("javascript" | "typescript" | "tsx", "function_declaration") => Some("function"),
            ("javascript" | "typescript" | "tsx", "method_definition") => Some("method"),
            ("javascript" | "typescript" | "tsx", "class_declaration") => Some("class"),
            ("typescript" | "tsx", "interface_declaration") => Some("interface"),
            ("typescript" | "tsx", "type_alias_declaration") => Some("type"),
            ("typescript" | "tsx", "enum_declaration") => Some("enum"),
            ("go", "function_declaration") => Some("function"),
            ("go", "method_declaration") => Some("method"),
            ("go", "type_spec") => Some("struct"),
            ("go", "const_spec") => Some("const"),
            (
                "java",
                "class_declaration"
                | "interface_declaration"
                | "enum_declaration"
                | "record_declaration",
            ) => Some("class"),
            ("java", "method_declaration" | "constructor_declaration") => Some("method"),
            ("cpp" | "c", "function_definition") => Some("function"),
            ("cpp" | "c", "class_specifier" | "struct_specifier") => Some("class"),
            ("cpp" | "c", "enum_specifier") => Some("enum"),
            ("cpp" | "c", "namespace_definition") => Some("module"),
            ("cpp" | "c", "type_definition") => Some("type"),
            _ => None,
        };

        if let Some(sk) = sym_kind {
            let name_node = node
                .child_by_field_name("name")
                .or_else(|| node.child_by_field_name("declarator"));
            if let Some(nn) = name_node {
                let name = node_text(nn, bytes)
                    .split(['(', '<'])
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if !name.is_empty() && name.len() <= 128 {
                    let qname = match scope_prefix {
                        Some(p) => format!("{}::{}", p, name),
                        None => name.clone(),
                    };
                    let sig = make_signature(node, bytes);
                    let is_js_exported = matches!(lang, "typescript" | "tsx" | "javascript")
                        && node
                            .parent()
                            .is_some_and(|p| p.kind() == "export_statement");
                    // PRD 5.4 levels the graph on `public`, so visibility cannot be a blanket
                    // "not known". Rust and TS/JS spell it out (`pub`, `export`), and a symbol
                    // without either is *explicitly* private in those languages; languages with no
                    // per-symbol export syntax (Python, Go, C/C++) keep "unknown", which the
                    // resolver treats as eligible so level 4 still works for them.
                    // `pub(crate) fn` is as public as `pub fn` for this graph: L4 only
                    // considers public symbols, and the parenthesised visibility form used
                    // to drop these into "private".
                    let vis = if sig.starts_with("pub ")
                        || sig.starts_with("pub(")
                        || sig.starts_with("export ")
                        || sig.starts_with("public ")
                        || is_js_exported
                    {
                        "public"
                    } else if matches!(lang, "rust" | "typescript" | "tsx" | "javascript") {
                        "private"
                    } else {
                        "unknown"
                    };
                    let arity = if matches!(sk, "function" | "method") {
                        infer_param_arity(lang, &sig)
                    } else {
                        None
                    };
                    let params = if matches!(sk, "function" | "method") {
                        extract_param_types(node, bytes)
                    } else {
                        Vec::new()
                    };
                    let idx = out.symbols.len();
                    out.symbols.push(ExtractedSymbol {
                        name,
                        qualified_name: qname.clone(),
                        kind: sk.to_string(),
                        signature: sig,
                        visibility: vis.to_string(),
                        start_line: (node.start_position().row + 1) as u32,
                        end_line: (node.end_position().row + 1) as u32,
                        start_byte: node.start_byte(),
                        end_byte: node.end_byte(),
                        arity,
                        params,
                    });
                    next_sym_idx = Some(idx);
                    next_scope = Some(qname);
                }
            }
        } else if matches!(lang, "javascript" | "typescript" | "tsx")
            && kind == "variable_declarator"
        {
            // PRD §5.6: capture named JS/TS arrow functions and function expressions
            // (`const fetchData = (url: string) => { ... }`) without indexing anonymous callbacks.
            if let (Some(name_node), Some(val_node)) = (
                node.child_by_field_name("name"),
                node.child_by_field_name("value"),
            ) {
                if name_node.kind() == "identifier"
                    && matches!(
                        val_node.kind(),
                        "arrow_function" | "function_expression" | "function"
                    )
                {
                    let name = node_text(name_node, bytes).trim().to_string();
                    if !name.is_empty() && name.len() <= 128 {
                        let qname = match scope_prefix {
                            Some(p) => format!("{}::{}", p, name),
                            None => name.clone(),
                        };
                        let sig_end = val_node
                            .child_by_field_name("body")
                            .map(|b| b.start_byte())
                            .unwrap_or_else(|| node.end_byte())
                            .min(bytes.len())
                            .max(node.start_byte());
                        let raw_sig = String::from_utf8_lossy(&bytes[node.start_byte()..sig_end]);
                        let header = raw_sig.split_whitespace().collect::<Vec<_>>().join(" ");
                        let header = header.trim_end_matches([':', ';']).trim();
                        let sig = if header.chars().count() > 240 {
                            let mut s: String = header.chars().take(237).collect();
                            s.push_str("...");
                            s
                        } else {
                            header.to_string()
                        };
                        let is_exported = node.parent().is_some_and(|p| {
                            p.kind() == "export_statement"
                                || p.parent().is_some_and(|gp| gp.kind() == "export_statement")
                        });
                        let vis = if is_exported { "public" } else { "private" };
                        let arity = infer_param_arity(lang, &sig);
                        let params = extract_param_types(val_node, bytes);
                        let idx = out.symbols.len();
                        out.symbols.push(ExtractedSymbol {
                            name,
                            qualified_name: qname.clone(),
                            kind: "function".to_string(),
                            signature: sig,
                            visibility: vis.to_string(),
                            start_line: (node.start_position().row + 1) as u32,
                            end_line: (node.end_position().row + 1) as u32,
                            start_byte: node.start_byte(),
                            end_byte: node.end_byte(),
                            arity,
                            params,
                        });
                        next_sym_idx = Some(idx);
                        next_scope = Some(qname);
                    }
                }
            }
        } else if lang == "python" && kind == "assignment" {
            // PRD §5.6: capture module-level UPPER_CASE Python constants without
            // polluting the symbol table with local variables or lowercase bindings.
            let is_top_level = node.parent().is_some_and(|p| {
                p.kind() == "expression_statement"
                    && p.parent().is_some_and(|gp| gp.kind() == "module")
            });
            if let Some(left) = is_top_level
                .then(|| node.child_by_field_name("left"))
                .flatten()
                .filter(|n| n.kind() == "identifier")
            {
                let name = node_text(left, bytes).trim().to_string();
                let is_upper_const = name.len() >= 2
                    && name.len() <= 128
                    && name.chars().any(|c| c.is_ascii_uppercase())
                    && name
                        .chars()
                        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
                if is_upper_const {
                    let qname = match scope_prefix {
                        Some(p) => format!("{}::{}", p, name),
                        None => name.clone(),
                    };
                    let idx = out.symbols.len();
                    out.symbols.push(ExtractedSymbol {
                        name,
                        qualified_name: qname.clone(),
                        kind: "const".to_string(),
                        signature: make_signature(node, bytes),
                        visibility: "unknown".to_string(),
                        start_line: (node.start_position().row + 1) as u32,
                        end_line: (node.end_position().row + 1) as u32,
                        start_byte: node.start_byte(),
                        end_byte: node.end_byte(),
                        arity: None,
                        params: Vec::new(),
                    });
                    next_sym_idx = Some(idx);
                    next_scope = Some(qname);
                }
            }
        } else if lang == "rust" && kind == "impl_item" {
            if let Some(ty) = node.child_by_field_name("type") {
                let raw_ty = node_text(ty, bytes).trim();
                // Strip generic args (`Store<T>` -> `Store`) so method `qualified_name`
                // matches `normalize_type_name` during L3 receiver resolution.
                let ty_name = raw_ty
                    .split('<')
                    .next()
                    .unwrap_or(raw_ty)
                    .trim()
                    .to_string();
                if !ty_name.is_empty() {
                    // Emit the impl block as a symbol. Without it, methods had no container to
                    // nest under, so `symbol_outline` listed them flat alongside top-level
                    // functions and `max_depth` could not distinguish a type from its methods.
                    let qname = match scope_prefix {
                        Some(p) => format!("{}::{}", p, ty_name),
                        None => ty_name.clone(),
                    };
                    let idx = out.symbols.len();
                    out.symbols.push(ExtractedSymbol {
                        name: ty_name.clone(),
                        qualified_name: qname.clone(),
                        kind: "impl".to_string(),
                        signature: make_signature(node, bytes),
                        visibility: "unknown".to_string(),
                        start_line: (node.start_position().row + 1) as u32,
                        end_line: (node.end_position().row + 1) as u32,
                        start_byte: node.start_byte(),
                        end_byte: node.end_byte(),
                        arity: None,
                        params: Vec::new(),
                    });
                    next_sym_idx = Some(idx);
                    // Every other symbol branch scopes children under its full qualified
                    // name; passing the bare type name here dropped an enclosing module
                    // (`mod m { impl Foo { fn bar } }` -> `Foo::bar`), colliding with a
                    // same-named method on a top-level type.
                    next_scope = Some(qname);
                }
            }
        }

        // 3. Call expressions with receiver_hint & call_arity
        let is_call = matches!(kind, "call_expression" | "call" | "method_invocation");
        if is_call {
            // CommonJS `require('./x')` is this family's import statement, not a call into a
            // `require` symbol. Recording it in `imports` lets L1 resolve calls through the
            // required module at the same 0.95 as an ESM `import`; leaving it out of `calls`
            // avoids a bare `require` edge that could only bind to a same-named function by
            // accident. The module's whole export object enters scope, so it is a star import.
            if let Some(spec) = require_specifier(lang, node, bytes) {
                out.imports.push(ExtractedImport {
                    raw_specifier: spec,
                    imported_name: "*".to_string(),
                    local_alias: "*".to_string(),
                    is_reexport: false,
                    line: (node.start_position().row + 1) as u32,
                });
            } else if kind == "method_invocation" {
                if let Some(name_node) = node.child_by_field_name("name") {
                    let callee = node_text(name_node, bytes).trim();
                    let receiver_hint = node.child_by_field_name("object").and_then(|obj| {
                        let raw = node_text(obj, bytes).trim();
                        let last = raw.rsplit('.').next().unwrap_or(raw).trim();
                        if !last.is_empty() && last != "this" && last != "super" && last != "self" {
                            Some(last.to_string())
                        } else {
                            None
                        }
                    });
                    if !callee.is_empty()
                        && callee.len() <= 64
                        && callee
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '_')
                    {
                        out.calls.push(ExtractedCall {
                            caller_symbol_idx: next_sym_idx,
                            callee_name: callee.to_string(),
                            receiver_hint,
                            call_arity: infer_call_arity(node),
                            call_line: (node.start_position().row + 1) as u32,
                            edge_kind: "calls",
                        });
                    }
                }
            } else if let Some(fn_node) = node
                .child_by_field_name("function")
                .or_else(|| node.child_by_field_name("name"))
            {
                let raw_callee = node_text(fn_node, bytes).trim();
                let (receiver_hint, callee) = if let Some((recv, m)) = raw_callee.rsplit_once("::")
                {
                    let r_clean = recv.rsplit("::").next().unwrap_or(recv).trim();
                    let r_opt = if !r_clean.is_empty()
                        && r_clean != "self"
                        && r_clean != "crate"
                        && r_clean != "super"
                    {
                        Some(r_clean.to_string())
                    } else {
                        None
                    };
                    (r_opt, m.trim())
                } else if let Some((recv, m)) = raw_callee.rsplit_once('.') {
                    let r_clean = recv.rsplit('.').next().unwrap_or(recv).trim();
                    let r_opt = if !r_clean.is_empty() && r_clean != "self" && r_clean != "this" {
                        Some(r_clean.to_string())
                    } else {
                        None
                    };
                    (r_opt, m.trim())
                } else {
                    (None, raw_callee)
                };

                if !callee.is_empty()
                    && callee.len() <= 64
                    && callee
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_')
                {
                    out.calls.push(ExtractedCall {
                        caller_symbol_idx: next_sym_idx,
                        callee_name: callee.to_string(),
                        receiver_hint,
                        call_arity: infer_call_arity(node),
                        call_line: (node.start_position().row + 1) as u32,
                        edge_kind: "calls",
                    });
                }
            }
        }

        // 4. Type-level relations: extends / implements / instantiates / references.
        //
        // These are the edges PRD §5.8 asks for and the only ones that make the per-kind weights in
        // `load_weighted_file_graph` reachable. Before this, every writer stored the literal
        // 'calls', so the five other PRD weights were dead branches and the graph only ever knew
        // about call sites -- a subclass contributed nothing to its base class's relatedness.
        //
        // `next_sym_idx` here is the enclosing symbol (the class for a heritage clause, the
        // function for `new`), which is exactly the source the resolver expects.
        match kind {
            // TS/TSX: `class A extends B implements C` -> class_heritage { extends_clause, ... }.
            "extends_clause" => {
                if let Some(value) = node.child_by_field_name("value") {
                    push_type_edge(out, "extends", value, bytes, next_sym_idx);
                }
            }
            // JS has no extends_clause: the heritage node holds the expression directly.
            "class_heritage" => {
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    if child.kind() != "extends_clause" && child.kind() != "implements_clause" {
                        push_type_edge(out, "extends", child, bytes, next_sym_idx);
                    }
                }
            }
            "implements_clause" => {
                // No fields on this node: each named child is one implemented type.
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    push_type_edge(out, "implements", child, bytes, next_sym_idx);
                }
            }
            // Java: `class A extends B implements C, D`.
            "superclass" => {
                if let Some(child) = node.named_child(0) {
                    push_type_edge(out, "extends", child, bytes, next_sym_idx);
                }
            }
            "super_interfaces" => {
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    if child.kind() == "type_list" {
                        let mut inner = child.walk();
                        for t in child.named_children(&mut inner) {
                            push_type_edge(out, "implements", t, bytes, next_sym_idx);
                        }
                    } else {
                        push_type_edge(out, "implements", child, bytes, next_sym_idx);
                    }
                }
            }
            // C++: `class A : public B, private C`.
            "base_class_clause" => {
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    if child.kind() != "access_specifier" {
                        push_type_edge(out, "extends", child, bytes, next_sym_idx);
                    }
                }
            }
            // Python spells inheritance as a positional argument list on the class node.
            "class_definition" => {
                if let Some(supers) = node.child_by_field_name("superclasses") {
                    let mut cursor = supers.walk();
                    for child in supers.named_children(&mut cursor) {
                        // `metaclass=Meta` and `**kwargs` configure class creation, they are
                        // not base classes; pushing them used to claim an inheritance edge
                        // the class does not have.
                        if matches!(
                            child.kind(),
                            "keyword_argument" | "dictionary_splat" | "list_splat"
                        ) {
                            continue;
                        }
                        push_type_edge(out, "extends", child, bytes, next_sym_idx);
                    }
                }
            }
            // Construction is a dependency at least as strong as a call: the type must exist and
            // its constructor must keep its signature.
            "new_expression" | "object_creation_expression" => {
                if let Some(ty) = node
                    .child_by_field_name("constructor")
                    .or_else(|| node.child_by_field_name("type"))
                {
                    push_type_edge(out, "instantiates", ty, bytes, next_sym_idx);
                }
            }
            "composite_literal" => {
                if let Some(ty) = node.child_by_field_name("type") {
                    push_type_edge(out, "instantiates", ty, bytes, next_sym_idx);
                }
            }
            // A decorator is a reference: `@app.route(...)` couples this handler to `route`.
            "decorator" => {
                if let Some(child) = node.named_child(0) {
                    push_type_edge(out, "references", child, bytes, next_sym_idx);
                }
            }
            // JSX component usage (`<Foo />`). Lowercase names are host elements (`<div>`), not
            // symbols, so `push_type_edge` rejects anything that does not start uppercase.
            "jsx_opening_element" | "jsx_self_closing_element" => {
                if let Some(name) = node.child_by_field_name("name") {
                    let raw = node_text(name, bytes);
                    if raw
                        .trim_start()
                        .starts_with(|c: char| c.is_ascii_uppercase())
                    {
                        push_type_edge(out, "references", name, bytes, next_sym_idx);
                    }
                }
            }
            _ => {}
        }

        let mut cursor = node.walk();
        let children: Vec<Node<'_>> = node.children(&mut cursor).collect();
        for child in children.into_iter().rev() {
            stack.push((child, next_scope.clone(), next_sym_idx));
        }
    }
}

/// Records one non-call edge, reducing the source text to the declared type name.
///
/// The resolver matches `dst_name_hint` against `symbols.name`, so anything left in the hint
/// that is not the bare name — `Foo<T>`, `ns.Foo`, `crate::a::B`, `[]Bar`, `*Baz`, `@app.route(...)`
/// — makes the edge permanently unresolvable and it shows up as a bare edge forever.
fn push_type_edge(
    out: &mut AstExtractResult,
    edge_kind: &'static str,
    node: tree_sitter::Node<'_>,
    bytes: &[u8],
    caller_symbol_idx: Option<usize>,
) {
    let raw = node_text(node, bytes);
    let Some(name) = normalize_type_ref(raw) else {
        return;
    };
    // A decorator's receiver is meaningful (`@app.route` -> `route` on `app`, which is exactly
    // what L3 wants); everywhere else the qualifier is a path or package, not a receiver.
    let receiver_hint = if edge_kind == "references" {
        decorator_receiver(raw)
    } else {
        None
    };
    out.calls.push(ExtractedCall {
        caller_symbol_idx,
        callee_name: name,
        receiver_hint,
        call_arity: None,
        call_line: (node.start_position().row + 1) as u32,
        edge_kind,
    });
}

/// `Foo<T>` / `ns.Foo` / `crate::a::B` / `[]Bar` / `*Baz` / `app.route(...)` -> the last name.
fn normalize_type_ref(raw: &str) -> Option<String> {
    let mut head = raw.trim();
    if let Some(i) = head.find('<') {
        head = &head[..i];
    }
    if let Some(i) = head.find('(') {
        head = &head[..i];
    }
    let name = head
        .rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .find(|s| !s.is_empty())?;
    // No case requirement: Go and C declare unexported types in lower case, so rejecting
    // lower-case names here would silently drop legitimate edges. JSX host elements are the one
    // place where a lower-case name is not a symbol, and that check lives at the JSX site.
    if name.is_empty()
        || name.len() > 64
        || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return None;
    }
    Some(name.to_string())
}

/// `@app.route(...)` -> `Some("app")`; `@dataclass` -> `None`.
fn decorator_receiver(raw: &str) -> Option<String> {
    let head = raw.trim().trim_start_matches('@');
    let head = head.split('(').next().unwrap_or(head);
    let (recv, _) = head.rsplit_once('.')?;
    let recv = recv
        .rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .next()?;
    if recv.is_empty() || recv.len() > 64 {
        return None;
    }
    Some(recv.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PRD §5.8: inheritance, implementation and construction are edges, not just call sites.
    ///
    /// The graph only ever stored `calls`, so `load_weighted_file_graph`'s per-kind weights were
    /// unreachable and a subclass contributed nothing to its base class's relatedness.
    #[test]
    fn test_type_relations_are_extracted_as_edges() {
        let ts = r#"
            class Animal {}
            interface Flyer {}
            class Dog extends Animal {}
            class Robin extends Animal implements Flyer {}
            const d = new Dog();
        "#;
        let res = extract_symbols_and_calls("typescript", ts);
        let kinds = |name: &str, kind: &str| {
            res.calls
                .iter()
                .filter(|c| c.callee_name == name && c.edge_kind == kind)
                .count()
        };
        assert_eq!(kinds("Animal", "extends"), 2, "{:?}", res.calls);
        assert_eq!(kinds("Flyer", "implements"), 1, "{:?}", res.calls);
        assert_eq!(kinds("Dog", "instantiates"), 1, "{:?}", res.calls);

        // Java spells the same relations with different nodes.
        let java = "class B {} interface C {} class A extends B implements C {}";
        let res = extract_symbols_and_calls("java", java);
        assert_eq!(
            res.calls
                .iter()
                .filter(|c| c.edge_kind == "extends")
                .count(),
            1
        );
        assert_eq!(
            res.calls
                .iter()
                .filter(|c| c.edge_kind == "implements")
                .count(),
            1
        );

        // Python: the base list is an ordinary argument list on the class node.
        let py = "class Cat(Animal):\n    pass\n";
        let res = extract_symbols_and_calls("python", py);
        assert_eq!(
            res.calls
                .iter()
                .filter(|c| c.edge_kind == "extends")
                .count(),
            1
        );
        assert_eq!(res.calls[0].callee_name, "Animal");

        // C++: `class D : public B {}`.
        let cpp = "class B {}; class D : public B {};";
        let res = extract_symbols_and_calls("cpp", cpp);
        assert_eq!(
            res.calls
                .iter()
                .filter(|c| c.edge_kind == "extends")
                .count(),
            1
        );
        assert_eq!(res.calls[0].callee_name, "B");

        // Go: a composite literal constructs its element type.
        let go = "package p\nfunc f() { x := Foo{}; _ = x }\n";
        let res = extract_symbols_and_calls("go", go);
        assert_eq!(
            res.calls
                .iter()
                .filter(|c| c.edge_kind == "instantiates")
                .count(),
            1
        );
        assert_eq!(res.calls[0].callee_name, "Foo");
    }

    /// Generic arguments, module paths and decorator calls must reduce to the declared name,
    /// or the resolver's name lookup never matches and the edge stays bare forever.
    #[test]
    fn test_type_relation_names_are_reduced_to_the_declared_symbol() {
        assert_eq!(normalize_type_ref("Foo<T, U>").as_deref(), Some("Foo"));
        assert_eq!(normalize_type_ref("ns.Foo").as_deref(), Some("Foo"));
        assert_eq!(normalize_type_ref("crate::a::B").as_deref(), Some("B"));
        assert_eq!(normalize_type_ref("[]Bar").as_deref(), Some("Bar"));
        assert_eq!(normalize_type_ref("*Baz").as_deref(), Some("Baz"));
        assert_eq!(
            normalize_type_ref("app.route(\"/x\")").as_deref(),
            Some("route")
        );
        assert_eq!(normalize_type_ref("<T>"), None);

        assert_eq!(
            decorator_receiver("@app.route(\"/x\")").as_deref(),
            Some("app")
        );
        assert_eq!(decorator_receiver("@dataclass"), None);
    }

    /// `<Foo />` is a reference to a component; `<div />` is a host element with no symbol
    /// behind it, so only the capitalised form becomes an edge.
    #[test]
    fn test_jsx_host_elements_do_not_become_edges() {
        let tsx = r#"
            const a = <div className="x" />;
            const b = <Panel />;
        "#;
        let res = extract_symbols_and_calls("tsx", tsx);
        let refs: Vec<&str> = res
            .calls
            .iter()
            .filter(|c| c.edge_kind == "references")
            .map(|c| c.callee_name.as_str())
            .collect();
        assert_eq!(refs, vec!["Panel"], "{:?}", res.calls);
    }

    #[test]
    fn test_ast_extracts_imports_receivers_and_arity() {
        let src = r#"
            use crate::storage::sqlite::SqliteStore;
            pub fn run(store: &SqliteStore, q: &str) {
                store.fts_search(q, None, 10);
            }
        "#;
        let res = extract_symbols_and_calls("rust", src);
        assert_eq!(res.imports.len(), 1);
        assert_eq!(res.imports[0].imported_name, "SqliteStore");
        assert_eq!(res.symbols[0].arity, Some(2));
        assert_eq!(res.calls[0].callee_name, "fts_search");
        assert_eq!(res.calls[0].receiver_hint.as_deref(), Some("store"));
        assert_eq!(res.calls[0].call_arity, Some(3));
    }

    #[test]
    fn test_ast_records_parameter_types_for_receiver_resolution() {
        let src = r#"
            pub fn run(store: &mut SqliteStore, cfg: &AceConfig, n: usize) {
                store.fts_search("q", None, 10);
            }
        "#;
        let res = extract_symbols_and_calls("rust", src);
        let params = &res.symbols[0].params;
        assert_eq!(
            params,
            &vec![
                ("store".to_string(), "SqliteStore".to_string()),
                ("cfg".to_string(), "AceConfig".to_string()),
            ],
            "capitalised types are kept; `usize` is a primitive with no symbol to bind to"
        );
    }

    #[test]
    fn test_type_normalisation_strips_the_parts_that_are_not_a_name() {
        assert_eq!(
            normalize_type_name("&mut SqliteStore").as_deref(),
            Some("SqliteStore")
        );
        assert_eq!(
            normalize_type_name("crate::db::Store").as_deref(),
            Some("Store")
        );
        assert_eq!(
            normalize_type_name("&[SearchHit]").as_deref(),
            None,
            "slices have no type name"
        );
        assert_eq!(
            normalize_type_name("dyn Fn(u32)").as_deref(),
            None,
            "not a defined type"
        );
        assert_eq!(
            normalize_type_name("Option<&Chunk>").as_deref(),
            Some("Option")
        );
        assert_eq!(
            normalize_type_name("usize").as_deref(),
            None,
            "primitives are not symbols"
        );
    }

    /// A lifetime followed by `mut` used to consume the wrong token: stripping `'a` kept
    /// the *second* whitespace word (`mut`), which fails the capitalisation check and drops
    /// the type entirely. The receiver join then lost its parameter type.
    #[test]
    fn test_type_normalisation_peels_a_lifetime_before_mut() {
        assert_eq!(
            normalize_type_name("&'a mut Store").as_deref(),
            Some("Store")
        );
        assert_eq!(
            normalize_type_name("&'static mut crate::db::Store").as_deref(),
            Some("Store")
        );
    }

    #[test]
    fn test_rust_nested_brace_use_expansion() {
        let src = r#"
            pub use crate::a::{b::{Alpha, Beta as B2}, Gamma, self};
        "#;
        let res = extract_symbols_and_calls("rust", src);
        let got: Vec<(&str, &str, &str, bool)> = res
            .imports
            .iter()
            .map(|i| {
                (
                    i.raw_specifier.as_str(),
                    i.imported_name.as_str(),
                    i.local_alias.as_str(),
                    i.is_reexport,
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                ("crate::a::b::Alpha", "Alpha", "Alpha", true),
                ("crate::a::b::Beta", "Beta", "B2", true),
                ("crate::a::Gamma", "Gamma", "Gamma", true),
                ("crate::a", "a", "a", true),
            ]
        );
    }

    #[test]
    fn test_param_arity_ignores_commas_and_parens_inside_strings() {
        assert_eq!(
            infer_param_arity("python", r#"def fmt(sep=",", end=")", count=1)"#),
            Some(3)
        );
        assert_eq!(
            infer_param_arity("python", r#"def fmt(a='x,y', b="(z)")"#),
            Some(2),
            "a single-quoted default is a string in Python, not a lifetime"
        );
        assert_eq!(infer_param_arity("java", "void f(char c, char d)"), Some(2));
        assert_eq!(
            infer_param_arity("c", "int f(char a, char b)"),
            Some(2),
            "a C char literal is quoted, so `','` must not split"
        );
    }

    /// Rust lifetimes read as apostrophes. Treating `&'a str` as a quoted string swallowed the
    /// separating commas, so a two-parameter function reported arity 1 -- and the L3 receiver
    /// join orders candidates by arity, so it lost its discriminator.
    #[test]
    fn test_param_arity_counts_parameters_that_carry_lifetimes() {
        assert_eq!(
            infer_param_arity("rust", "fn pick<'a>(x: &'a str, y: &'a str)"),
            Some(2),
            "a lifetime is not a quote; both parameters must be counted"
        );
        assert_eq!(
            infer_param_arity(
                "rust",
                "fn borrow<'a, 'b>(a: &'a str, b: &'b str, n: usize)"
            ),
            Some(3)
        );
        // A real char literal still hides its contents, including a comma.
        assert_eq!(
            infer_param_arity("rust", "fn f(a: &'a mut [u8], b: usize)"),
            Some(2),
            "`&'a mut` is a lifetime and a type, not one quoted blob"
        );
    }

    /// A generic bound can contain a parameter list of its own. Taking the first `(` in the
    /// header made `Fn(u8, u8)` look like the function's parameters.
    #[test]
    fn test_param_arity_ignores_parens_inside_generic_bounds() {
        assert_eq!(
            infer_param_arity("rust", "fn run<F: Fn(u8, u8) -> bool>(f: F)"),
            Some(1),
            "the bound's `(u8, u8)` is not the function's parameter list"
        );
        assert_eq!(
            infer_param_arity("rust", "fn run<F: Fn()>(f: F, n: usize)"),
            Some(2),
            "an empty bound list must not be mistaken for an empty parameter list"
        );
    }

    /// `->` contains a `>` that used to close the `<...>` generic depth early. Once the
    /// depth dropped to zero, the next `(` inside the bound -- here the return tuple of
    /// `Fn() -> (u8, u8)` -- looked like the function's parameter list, so a one-parameter
    /// function reported arity 2.
    #[test]
    fn test_param_arity_arrow_inside_generic_bound_does_not_close_angle_depth() {
        assert_eq!(
            infer_param_arity("rust", "fn run<F: Fn() -> (u8, u8)>(f: F)"),
            Some(1),
            "the `>` in `->` is an arrow, not the end of `<F: ...>`"
        );
        assert_eq!(
            infer_param_arity(
                "rust",
                "fn run<F: Fn(u8) -> (bool, u8), G: Clone>(f: F, g: G)"
            ),
            Some(2),
            "a return tuple inside a bound must not become the parameter list"
        );
    }

    /// The `>` in `->` (and `=>`) is an arrow, not a closing bracket. Decrementing depth for
    /// it drove depth negative, so a comma inside the return tuple of `Fn() -> (u8, u8)` was
    /// treated as a parameter separator and a two-parameter function reported arity 3.
    #[test]
    fn test_param_arity_commas_inside_arrow_return_tuple_do_not_split_parameters() {
        assert_eq!(
            infer_param_arity("rust", "fn run(g: impl Fn() -> (u8, u8), n: usize)"),
            Some(2),
            "the comma inside `(u8, u8)` belongs to the parameter type"
        );
        assert_eq!(
            infer_param_arity("rust", "fn run(g: Box<dyn Fn(u8) -> (bool, u8)>, n: usize)"),
            Some(2),
            "a nested return tuple after `->` must not split the parameter list"
        );
    }

    /// PRD §5.4 (audit 5.7): C/C++ imports. An `#include` and a `using namespace` pull a
    /// whole file's or namespace's names into scope -- star imports -- while `using ns::name;`
    /// is the one named form. A macro operand (`#include GLOBAL_HEADER`) has no extension and
    /// must not become a path, and `using Foo = Bar;` is an alias declaration, not an import.
    #[test]
    fn test_cpp_includes_and_using_declarations_are_extracted() {
        let src = r#"
            #include <stdio.h>
            #include "engine/store.h"
            #include "../shared/util.h"
            #include GLOBAL_HEADER
            using namespace std;
            using std::string;
            using Foo = ns::Bar;
        "#;
        let res = extract_symbols_and_calls("cpp", src);
        let got: Vec<(&str, &str, &str)> = res
            .imports
            .iter()
            .map(|i| {
                (
                    i.raw_specifier.as_str(),
                    i.imported_name.as_str(),
                    i.local_alias.as_str(),
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                ("stdio.h", "*", "*"),
                ("engine/store.h", "*", "*"),
                ("../shared/util.h", "*", "*"),
                ("std", "*", "*"),
                ("std::string", "string", "string"),
            ],
            "{:?}",
            res.imports
        );
    }

    /// The same extraction must fire for `.c` files, which share the cpp grammar but map to
    /// the `c` language tag.
    #[test]
    fn test_c_files_extract_includes_the_same_way() {
        let res = extract_symbols_and_calls("c", "#include \"store.h\"\n");
        assert_eq!(res.imports.len(), 1);
        assert_eq!(res.imports[0].raw_specifier, "store.h");
        assert_eq!(res.imports[0].imported_name, "*");
    }

    #[test]
    fn test_js_ts_default_named_namespace_and_star_reexport() {
        let src = r#"
            import Client from "./client";
            import React, { useState, useEffect as onMount } from "react";
            import * as utils from "./utils";
            export { helper as pubHelper } from "./helper";
            export * from "./barrel";
        "#;
        let res = extract_symbols_and_calls("typescript", src);
        let got: Vec<(&str, &str, &str, bool)> = res
            .imports
            .iter()
            .map(|i| {
                (
                    i.raw_specifier.as_str(),
                    i.imported_name.as_str(),
                    i.local_alias.as_str(),
                    i.is_reexport,
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                ("./client", "Client", "Client", false),
                ("react", "React", "React", false),
                ("react", "useState", "useState", false),
                ("react", "useEffect", "onMount", false),
                ("./utils", "*", "utils", false),
                ("./helper", "helper", "pubHelper", true),
                ("./barrel", "*", "*", true),
            ]
        );
    }

    /// PRD §5.9: CommonJS `require('./x')` is an import, not a call. It has to land in
    /// `imports` (so L1 can resolve through it) and stay out of `calls` (there is no
    /// workspace symbol named `require` for that edge to bind to). Function bodies are
    /// walked like any other scope, so `require` nested in one is still seen.
    #[test]
    fn test_commonjs_require_becomes_an_import_even_inside_a_function_body() {
        let src = r#"
            const util = require('./util');
            function load() {
                const cfg = require("./config.json");
                require('./side-effect');
                return util;
            }
        "#;
        let res = extract_symbols_and_calls("javascript", src);
        let got: Vec<(&str, &str, &str, u32)> = res
            .imports
            .iter()
            .map(|i| {
                (
                    i.raw_specifier.as_str(),
                    i.imported_name.as_str(),
                    i.local_alias.as_str(),
                    i.line,
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                ("./util", "*", "*", 2),
                ("./config.json", "*", "*", 4),
                ("./side-effect", "*", "*", 5),
            ],
            "{:?}",
            res.imports
        );
        assert!(
            res.calls.iter().all(|c| c.callee_name != "require"),
            "a require call must not also leave a bare call edge: {:?}",
            res.calls
        );

        let ts = extract_symbols_and_calls("typescript", "const x = require('./x');");
        assert_eq!(ts.imports.len(), 1, "TS files use the same detector");
        assert_eq!(ts.imports[0].raw_specifier, "./x");
    }

    /// `require(name)`, `module.require('./x')` and a template-string operand are runtime
    /// expressions, not import statements: no import row, and the call-site extraction keeps
    /// its old behavior so nothing else about them changes.
    #[test]
    fn test_a_require_with_a_dynamic_argument_produces_no_import() {
        let src = r#"
            const name = './util';
            const util = require(name);
            module.require('./other');
            require(`./tpl`);
        "#;
        let res = extract_symbols_and_calls("javascript", src);
        assert!(res.imports.is_empty(), "{:?}", res.imports);
        let require_calls: Vec<Option<&str>> = res
            .calls
            .iter()
            .filter(|c| c.callee_name == "require")
            .map(|c| c.receiver_hint.as_deref())
            .collect();
        assert_eq!(
            require_calls,
            vec![None, Some("module"), None],
            "only the plain `require` call sites survive; the member call keeps its receiver"
        );
    }

    /// PRD §5.6: extended seven-language symbol nodes (Rust type/const, TS type/enum/arrow,
    /// Go const, Java record, C/C++ enum/namespace/typedef) and JS/TS export visibility.
    #[test]
    fn test_all_seven_languages_extract_extended_symbol_nodes() {
        let rs = extract_symbols_and_calls(
            "rust",
            "pub type ChunkId = i64;\npub const MAX_HITS: usize = 40;\n",
        );
        assert!(rs
            .symbols
            .iter()
            .any(|s| s.name == "ChunkId" && s.kind == "type" && s.visibility == "public"));
        assert!(rs
            .symbols
            .iter()
            .any(|s| s.name == "MAX_HITS" && s.kind == "const" && s.visibility == "public"));

        let ts = extract_symbols_and_calls(
            "typescript",
            "export type Mode = 'hybrid' | 'lexical';\nexport enum Tier { A, B }\nexport const fetchUser = (id: string, strict: boolean) => { return id; };\nconst helper = () => 1;\n",
        );
        assert!(ts
            .symbols
            .iter()
            .any(|s| s.name == "Mode" && s.kind == "type" && s.visibility == "public"));
        assert!(ts
            .symbols
            .iter()
            .any(|s| s.name == "Tier" && s.kind == "enum" && s.visibility == "public"));
        assert!(ts.symbols.iter().any(|s| s.name == "fetchUser"
            && s.kind == "function"
            && s.visibility == "public"
            && s.arity == Some(2)));
        assert!(ts.symbols.iter().any(|s| s.name == "helper"
            && s.kind == "function"
            && s.visibility == "private"
            && s.arity == Some(0)));

        let go = extract_symbols_and_calls("go", "package p\nconst MaxRetries = 3\n");
        assert!(go
            .symbols
            .iter()
            .any(|s| s.name == "MaxRetries" && s.kind == "const"));

        let java = extract_symbols_and_calls("java", "public record Point(int x, int y) {}");
        assert!(java
            .symbols
            .iter()
            .any(|s| s.name == "Point" && s.kind == "class" && s.visibility == "public"));

        let cpp = extract_symbols_and_calls(
            "cpp",
            "namespace ace { enum Color { Red }; typedef int MyInt; }\n",
        );
        assert!(cpp
            .symbols
            .iter()
            .any(|s| s.name == "ace" && s.kind == "module"));
        assert!(cpp
            .symbols
            .iter()
            .any(|s| s.name == "Color" && s.kind == "enum"));
        assert!(cpp
            .symbols
            .iter()
            .any(|s| s.name == "MyInt" && s.kind == "type"));

        let py = extract_symbols_and_calls(
            "python",
            "MAX_RETRIES = 3\nlower_var = 1\ndef run():\n    LOCAL_CONST = 9\n",
        );
        assert!(py
            .symbols
            .iter()
            .any(|s| s.name == "MAX_RETRIES" && s.kind == "const"));
        assert!(!py.symbols.iter().any(|s| s.name == "lower_var"));
        assert!(!py.symbols.iter().any(|s| s.name == "LOCAL_CONST"));
    }

    /// `pub(crate)` is a visibility restriction, not a privacy statement: L4 only
    /// considers public symbols, and the parenthesised form used to land in "private".
    #[test]
    fn test_pub_crate_items_are_public_and_reexported() {
        let rs = extract_symbols_and_calls("rust", "pub(crate) fn helper() {}\n");
        assert_eq!(
            rs.symbols
                .iter()
                .find(|s| s.name == "helper")
                .expect("helper extracted")
                .visibility,
            "public"
        );

        let rs = extract_symbols_and_calls("rust", "pub(crate) use inner::orig;\n");
        let imp = rs
            .imports
            .iter()
            .find(|i| i.raw_specifier == "inner::orig")
            .expect("re-export extracted");
        assert!(imp.is_reexport, "pub(crate) use is a re-export");
    }

    /// PEP 570's `/` and bare `*` separate parameter kinds, they are not parameters.
    #[test]
    fn test_param_arity_skips_python_positional_and_keyword_separators() {
        let py = extract_symbols_and_calls("python", "def f(a, /, b, *, c):\n    pass\n");
        assert_eq!(
            py.symbols
                .iter()
                .find(|s| s.name == "f")
                .expect("f extracted")
                .arity,
            Some(3),
            "a, b and c are the parameters; / and * are separators"
        );
    }

    /// `metaclass=Meta` configures class creation; it is not a base class, and the
    /// extends edge it used to produce claimed inheritance the class does not have.
    #[test]
    fn test_python_metaclass_keyword_is_not_a_base_class() {
        let py =
            extract_symbols_and_calls("python", "class Foo(Base, metaclass=Meta):\n    pass\n");
        let bases: Vec<&str> = py
            .calls
            .iter()
            .filter(|c| c.edge_kind == "extends")
            .map(|c| c.callee_name.as_str())
            .collect();
        assert!(bases.contains(&"Base"), "{bases:?}");
        assert!(!bases.contains(&"Meta"), "{bases:?}");
    }

    /// A Rust `impl` nested in a module must scope its methods the same way every
    /// other item does: the branch passed the bare type name to children, so the
    /// module prefix vanished (`Foo::bar` instead of `m::Foo::bar`) and a method
    /// on a nested type collided with a same-named method on a top-level type.
    #[test]
    fn test_a_nested_impl_method_keeps_its_module_qualified_name() {
        let rs = extract_symbols_and_calls(
            "rust",
            "mod m {\n    struct Foo;\n    impl Foo {\n        fn bar(&self) {}\n    }\n}\n",
        );
        let impl_sym = rs
            .symbols
            .iter()
            .find(|s| s.kind == "impl")
            .expect("impl extracted");
        assert_eq!(impl_sym.qualified_name, "m::Foo");
        let bar = rs
            .symbols
            .iter()
            .find(|s| s.name == "bar")
            .expect("method extracted");
        assert_eq!(
            bar.qualified_name, "m::Foo::bar",
            "the impl's children must inherit the impl's full qualified name"
        );
    }

    /// A pathological but legal 1 MiB-class source can nest expressions far deeper
    /// than the call stack: `walk_node` recursed once per tree level, so deeply nested
    /// (usually machine-generated) input killed the process with a stack overflow
    /// mid-index. The walk must survive any tree tree-sitter produces.
    #[test]
    fn test_deeply_nested_source_does_not_overflow_the_walk() {
        let depth = 100_000usize;
        let src = format!("{}x{}", "(".repeat(depth), ")".repeat(depth));
        let js = extract_symbols_and_calls("javascript", &src);
        assert!(js.symbols.is_empty() && js.calls.is_empty());
    }

    #[test]
    fn test_java_method_invocation_keeps_receiver_hint() {
        let src = "class Svc { void run(Store store) { store.save(1); } }";
        let ex = extract_symbols_and_calls("java", src);
        let call = ex
            .calls
            .iter()
            .find(|c| c.callee_name == "save")
            .expect("save call");
        assert_eq!(call.receiver_hint.as_deref(), Some("store"));
    }

    #[test]
    fn test_go_method_arity_skips_receiver_and_imports_preserve_alias() {
        let src = r#"package p
import myalias "example.com/mod/pkg/foo"
import _ "net/http/pprof"
import . "example.com/mod/pkg/bar"
func (s *Store) Close() error { return nil }
func (s *Store) Query(ctx Context, q string, limit int) error { return nil }
"#;
        let ex = extract_symbols_and_calls("go", src);
        let close = ex.symbols.iter().find(|s| s.name == "Close").unwrap();
        let query = ex.symbols.iter().find(|s| s.name == "Query").unwrap();
        assert_eq!(close.arity, Some(0));
        assert_eq!(query.arity, Some(3));
        assert_eq!(ex.imports.len(), 2);
        assert_eq!(ex.imports[0].raw_specifier, "example.com/mod/pkg/foo");
        assert_eq!(ex.imports[0].local_alias, "myalias");
        assert_eq!(ex.imports[1].local_alias, "*");
    }

    #[test]
    fn test_deeply_nested_rust_use_tree_does_not_overflow() {
        let depth = 1_000usize;
        let src = format!("use {}x{};", "a::{".repeat(depth), "}".repeat(depth));
        let ex = extract_symbols_and_calls("rust", &src);
        assert!(ex.imports.is_empty());
    }

    #[test]
    fn test_rust_generic_impl_strips_type_args_from_method_qname() {
        let src = "impl<T> Store<T> { pub fn save(&self) {} }";
        let ex = extract_symbols_and_calls("rust", src);
        let save = ex.symbols.iter().find(|s| s.name == "save").unwrap();
        assert_eq!(save.qualified_name, "Store::save");
    }
}
