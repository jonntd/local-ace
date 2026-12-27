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
    let py = extract_symbols_and_calls("python", "class Foo(Base, metaclass=Meta):\n    pass\n");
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
