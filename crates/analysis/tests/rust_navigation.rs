//! Resolve only source-confirmed callable names at byte coordinates in the reviewed tree.
use analysis::tech::{DeclarationIndex, plugin_for};
use std::fmt::Write;

const API: &str = r#"
/// First paragraph.
/** Second paragraph. */
#[doc = "Last paragraph."]
pub fn actual() {}
pub struct Wallet;
impl Wallet {
    /// Opens a wallet.
    pub fn open(&self) {}
}
pub struct Other;
impl Other { pub fn open(&self) {} }
"#;

struct FixtureLookup(analysis::tech::SymbolLookup, String);
impl std::ops::Deref for FixtureLookup {
    type Target = analysis::tech::SymbolLookup;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl FixtureLookup {
    fn resolve<'a>(
        &'a self,
        files: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> (Vec<analysis::tech::SymbolDefinition>, bool) {
        let mut files: Vec<_> = files.into_iter().collect();
        if !files.iter().any(|(path, _)| path.ends_with("Cargo.toml")) {
            files.push((&self.1, PACKAGE));
        }
        self.0.resolve(files)
    }
}

fn lookup(path: &str, source: &str, marker: &str) -> Option<FixtureLookup> {
    let byte = source.rfind(marker)?;
    let before = &source[..byte];
    let line = before.bytes().filter(|b| *b == b'\n').count() as u32 + 1;
    let column = before.rsplit('\n').next()?.len() as u32;
    let package = path
        .rsplit_once("/src/")
        .map_or("Cargo.toml".into(), |(p, _)| format!("{p}/Cargo.toml"));
    Some(FixtureLookup(
        plugin_for(path).symbol_lookup(path, source, line, column)?,
        package,
    ))
}

#[test]
fn imported_alias_resolves_at_utf8_byte_column_and_collects_all_outer_docs() {
    let path = "packages/wallet/src/user.rs";
    let target = "packages/wallet/src/api.rs";
    let src = "use crate::api::actual as alias;\nfn run(){ /* Ł */ alias(); }";
    let query = lookup(path, src, "alias()").expect("callable fixture");
    assert!(query.paths.iter().any(|p| p == target));
    let (found, _) = query.resolve([
        (target, API),
        ("packages/wallet/src/lib.rs", "mod user; mod api;"),
    ]);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].line, 5);
    assert_eq!(found[0].signature, "pub fn actual()");
    assert_eq!(
        found[0].documentation,
        "First paragraph.\nSecond paragraph.\nLast paragraph."
    );
}

#[test]
fn typed_receiver_excludes_another_types_method() {
    let path = "src/user.rs";
    let src = "use crate::api::Wallet;\nfn run(w: &Wallet) { w.open(); }";
    let query = lookup(path, src, "open()").expect("callable fixture");
    let (found, _) = query.resolve([("src/api.rs", API), ("src/lib.rs", "mod user; mod api;")]);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].documentation, "Opens a wallet.");
}

#[test]
fn local_definition_or_call_resolves_without_documentation() {
    let path = "src/lib.rs";
    let src = "fn local() {}\nfn run() { local(); }";
    for (line, column) in [(1, 3), (2, 11)] {
        let q = plugin_for(path)
            .symbol_lookup(path, src, line, column)
            .unwrap();
        assert_eq!(q.local.len(), 1);
        assert!(q.local[0].documentation.is_empty());
        assert_eq!(q.local[0].line, 1);
    }
}

#[test]
fn macro_generated_definition_gives_no_candidate_and_fields_are_not_calls() {
    let path = "src/lib.rs";
    let src = "make!(generated);\nfn run() { generated(); let _ = a.balance; }";
    let q = lookup(path, src, "generated()").expect("callable fixture");
    assert!(q.local.is_empty());
    assert!(plugin_for(path).symbol_lookup(path, src, 2, 34).is_none());
}

#[test]
fn explicit_path_and_unknown_receiver_do_not_collapse_same_names() {
    let path = "src/lib.rs";
    let s = "mod net { pub fn retry() {} }\nstruct One; impl One {fn retry(&self){}}\nstruct Two; impl Two {fn retry(&self){}}\nfn run(){ crate::net::retry(); unknown.retry(); }";
    let q = lookup(path, s, "retry(); unknown").expect("callable fixture");
    assert_eq!(q.local.len(), 1);
    assert_eq!(q.local[0].label, "net::retry");
    let q = lookup(path, s, "retry(); }").expect("callable fixture");
    assert!(q.uncertain);
    let mut names = q.0.local.into_iter().map(|d| d.label).collect::<Vec<_>>();
    names.sort();
    assert_eq!(names, ["One::retry", "Two::retry"]);
}

#[test]
fn source_budget_prevents_parsing_and_non_rust_has_no_provider() {
    let large = format!("fn run() {{}}{}", " ".repeat(1 << 20));
    assert!(
        plugin_for("src/lib.rs")
            .symbol_lookup("src/lib.rs", &large, 1, 3)
            .is_none()
    );
    assert!(
        plugin_for("app.ts")
            .symbol_lookup("app.ts", "fn run(){}", 1, 3)
            .is_none()
    );
}

#[test]
fn dense_index_preserves_a_precise_lookup_near_the_work_limit() {
    let path = "src/defs.rs";
    let mut defs = String::new();
    for i in 0..4000 {
        writeln!(defs, "pub trait T{i} {{fn pick();}}").unwrap();
    }
    defs.push_str("pub fn pick(){}");
    // Keep every comment on the candidate row so neither walk can skip its siblings.
    defs.push_str(&" /*x*/".repeat(60_000));
    let files = [("Cargo.toml", PACKAGE), (path, defs.as_str())];
    let mut index = DeclarationIndex::new();
    index
        .entry(path.into())
        .or_default()
        .insert("pick".into(), (0..=4000).collect());
    let origin = "mod defs;\nuse crate::defs::pick;\nfn run(){pick();}";
    let mut query = lookup("src/lib.rs", origin, "pick();").unwrap().0;
    for (mode, result) in [
        ("source walk", query.clone().resolve_round(files)),
        ("indexed walk", query.resolve_indexed_round(files, &index)),
    ] {
        let (hits, precise) = result.expect(mode);
        assert!(precise);
        let [hit] = hits.as_slice() else {
            panic!("expected one destination, got {hits:?}")
        };
        assert_eq!((hit.path.as_str(), hit.line, hit.column), (path, 4001, 7));
    }
}

#[test]
fn an_unlinked_conventional_file_cannot_override_a_path_attribute() {
    let path = "src/user.rs";
    let query = lookup(
        path,
        "use crate::api::actual; fn check(){actual();}",
        "actual()",
    )
    .expect("callable fixture");
    let (found, _) = query.resolve([
        ("src/lib.rs", "mod user; #[path = \"other.rs\"] mod api;"),
        ("src/api.rs", API),
    ]);
    assert!(found.is_empty());
}

#[test]
fn a_callable_local_binding_cannot_borrow_the_module_functions_docs() {
    let path = "src/lib.rs";
    let s = "/// Wrong.\nfn run(){}\nfn caller(run: fn()) { run(); }";
    assert!(plugin_for(path).symbol_lookup(path, s, 3, 23).is_none());
}

#[test]
fn rustdoc_handles_raw_and_escaped_literals_without_expanding_macros() {
    let src = r###"#[doc = r#"**Raw**"#]
#[doc = "\u{141}\x41"]
#[doc = include_str!("other.md")]
fn documented(){}"###;
    let q = lookup("src/lib.rs", src, "documented()").expect("callable fixture");
    assert_eq!(q.local[0].documentation, "**Raw**\nŁA");
}

#[test]
fn rustdoc_normalizes_crlf_before_decoding_attribute_escapes() {
    let source =
        "#[doc = \"First \\\r\n  paragraph.\"]\r\n#[doc = r\"Line\r\nbreak\"]\r\nfn documented(){}";
    let target = precise_target(source, "documented()").unwrap();
    assert_eq!((target.line, target.column), (5, 3));
    assert_eq!(target.documentation, "First paragraph.\nLine\nbreak");
}

#[test]
fn module_path_normalizes_crlf_before_decoding_attribute_escapes() {
    let source = "#[path = \"nested/\\\r\n  actual.rs\"] mod api;\r\nfn run(){ api::pick(); }";
    let (hits, complete) = lookup("src/lib.rs", source, "pick();").unwrap().resolve([
        ("src/nested/actual.rs", "\r\npub fn pick(){}"),
        ("src/api.rs", "pub fn pick(){}"),
    ]);
    assert!(complete);
    assert_eq!(hits.len(), 1);
    assert_eq!(
        (hits[0].path.as_str(), hits[0].line),
        ("src/nested/actual.rs", 2)
    );
}

#[test]
fn explicitly_self_typed_parameter_resolves_the_inherent_owner() {
    for (receiver, annotation) in [
        ("self", "Wallet"),
        ("self", "Self"),
        ("&self", "&Self"),
        ("&mut self", "&mut Self"),
    ] {
        let source = format!(
            "struct Wallet;\nimpl Wallet {{\n fn open({receiver}) -> u8 {{ 1 }}\n fn forward(value: {annotation}) -> u8 {{ value.open() }}\n}}"
        );
        let target = precise_target(&source, "open()").expect(annotation);
        assert_eq!((target.label.as_str(), target.line), ("Wallet::open", 3));
    }
}

#[test]
fn explicitly_self_typed_local_resolves_the_inherent_owner() {
    for (receiver, annotation) in [
        ("self", "Wallet"),
        ("self", "Self"),
        ("&self", "&Self"),
        ("&mut self", "&mut Self"),
    ] {
        let source = format!(
            "struct Wallet;\nimpl Wallet {{\n fn open({receiver}) {{}}\n fn forward(input: {annotation}) {{ let value: {annotation} = input; value.open(); }}\n}}"
        );
        let target = precise_target(&source, "open();").expect(annotation);
        assert_eq!((target.label.as_str(), target.line), ("Wallet::open", 3));
    }
}

#[test]
fn explicitly_self_typed_local_requires_its_own_inherent_impl() {
    let source = r#"struct Wallet<T = bool>(T);
trait Open: Sized { fn open(self); }
impl Open for Wallet<u8> { fn open(self) {} }
impl Wallet {
    fn open(self) {}
    fn plain(input: Self) { let value: Self = input; value.open(); } // control
    fn outer() {
        fn inner(input: Wallet) { let value: Self = input; value.open(); } // inner
        trait Local: Open { fn run(input: Self) { let value: Self = input; value.open(); } } // trait
    }
    #[rewrite]
    fn rewritten(input: Self) { let value: Self = input; value.open(); } // macro
    fn rewritten_binding(input: Self) { #[rewrite] let value: Self = input; value.open(); } // binding
}
impl Wallet<u8> {
    fn run(input: Self) { let value: Self = input; value.open(); } // specialized
}"#;
    assert_eq!(
        precise_target(source, "open(); } // control")
            .unwrap()
            .label,
        "Wallet::open"
    );
    for marker in [
        "open(); } // inner",
        "open(); } } // trait",
        "open(); } // macro",
        "open(); } // binding",
        "open(); } // specialized",
    ] {
        assert!(precise_target(source, marker).is_none(), "{marker}");
    }
}

#[test]
fn explicitly_self_typed_parameter_keeps_trait_and_specialization_uncertainty() {
    let source = r#"struct Wallet<T = bool>(T);
trait Open { fn open(self); }
impl Open for Wallet<u8> { fn open(self) {} }
impl Wallet { fn open(self) {} }
impl Wallet<u8> {
    fn forward(value: Self) { value.open(); } // specialized
    fn nested() {
        trait Local: Open + Sized { fn forward(value: Self) { value.open(); } } // trait
    }
}"#;
    for marker in ["open(); } // specialized", "open(); } } // trait"] {
        assert!(precise_target(source, marker).is_none());
    }
}

const OUTER_CONSTANT: &str = "struct A;
impl A { fn pick(self) -> u8 { 1 } }
trait Pick { fn pick(self) -> u8; }
impl Pick for u8 { fn pick(self) -> u8 { 2 } }
fn outer() -> u8 {
    const N: A = A;";

#[test]
fn const_generic_receiver_shadows_an_outer_constant() {
    let source = [
        OUTER_CONSTANT,
        r#"
    fn nested<const N: u8>() -> u8 { N.pick() }
    nested::<3>()
}
fn main() { println!("{}", outer()); }
"#,
    ]
    .concat();
    if let Some(query) = lookup("src/main.rs", &source, "pick() }") {
        let (found, complete) = query.resolve([]);
        assert!(
            !complete || (found.len() == 1 && found[0].line == 4),
            "{found:?}"
        );
    }
}

#[test]
fn const_generic_receivers_follow_item_and_namespace_boundaries() {
    for (body, expected_outer) in [
        (
            "struct W<const K:u8>; impl<const r#N:u8> W<N>{fn check()->u8{N.pick()}} W::<3>::check()",
            false,
        ),
        (
            "trait T<const N:u8>{fn check()->u8{N.pick()}} impl T<3> for () {} <() as T<3>>::check()",
            false,
        ),
        (
            "struct W<const K:u8>; impl<const N:u8> W<N>{const CHECK:fn()->u8=||N.pick();} W::<3>::CHECK()",
            false,
        ),
        (
            "type Byte=u8; fn nested<const N:Byte>()->u8{N.pick()} nested::<3>()",
            false,
        ),
        (
            "fn nested<const N:u8>()->u8{ (|| N.pick())() } nested::<3>()",
            false,
        ),
        // Rust rejects a nested item capturing its parent's generic parameter.
        (
            "fn nested<const N:u8>()->u8{ fn inner()->u8{N.pick()} inner() } nested::<3>()",
            false,
        ),
        (
            "fn nested<#[cfg(enabled)] const N:u8>()->u8{N.pick()} #[cfg(enabled)] {nested::<3>()} #[cfg(not(enabled))] {nested()}",
            false,
        ),
        (
            "fn nested<#[cfg(any())] const N:u8>()->u8{N.pick()} nested()",
            true,
        ),
        (
            "fn generic<const N:u8>(){} fn nested()->u8{N.pick()} nested()",
            true,
        ),
        (
            "struct W<const N:u8>; impl W<3>{fn check()->u8{N.pick()}} W::<3>::check()",
            true,
        ),
        ("fn nested<N>()->u8{N.pick()} nested::<()>()", true),
        (
            "fn nested<const N:u8>()->u8{ const N:A=A; N.pick() } nested::<3>()",
            true,
        ),
    ] {
        let source = format!("{OUTER_CONSTANT} {body} }}");
        let (found, complete) = lookup("src/main.rs", &source, "pick()")
            .map(|q| q.resolve([]))
            .unwrap_or_default();
        assert_eq!(
            complete && found.len() == 1 && found[0].label == "A::pick",
            expected_outer,
            "{body}: {found:?}"
        );
    }
}

#[test]
fn only_an_unshadowed_primitive_impl_can_be_ruled_out_by_its_spelling() {
    for (prefix, receiver, precise) in [
        ("", "u8", true),
        ("type u8 = A;", "u8", false),
        ("use self::A as u8;", "u8", false),
        (
            "macro_rules! alias {()=>{type u8=A;};} alias!();",
            "u8",
            false,
        ),
        (
            "macro_rules! alias {()=>{use crate::A as u8;};} alias!();",
            "u8",
            false,
        ),
        (
            "macro_rules! alias {()=>{type u8=A;};} #[cfg(any())] alias!();",
            "u8",
            true,
        ),
        ("#[emit_alias] struct Marker;", "u8", false),
        ("#[rewrite]", "u8", false),
        ("type Byte = u8;", "Byte", false),
        ("", "(u8,)", false),
    ] {
        let source = format!(
            "struct A; impl A {{ fn pick(self) {{}} }} trait Pick {{ fn pick(self); }}
             {prefix} impl Pick for {receiver} {{ fn pick(self) {{}} }}
             fn call(a: A) {{ a.pick(); }}"
        );
        let (found, complete) = lookup("src/lib.rs", &source, "pick();")
            .unwrap()
            .resolve([]);
        assert_eq!(found.len(), 1, "{source}");
        assert_eq!(found[0].label, "A::pick");
        assert_eq!(complete, precise, "{source}");
    }
}

#[test]
fn a_const_parameter_shadows_a_free_callable_in_the_value_namespace() {
    let source = "fn call() {} fn other() {} fn nested<const call:u8>() {call();}";
    assert!(lookup("src/lib.rs", source, "call();").is_none());
    let source = source.replace("{call();}", "{use crate::other as call; call();}");
    let (found, complete) = lookup("src/lib.rs", &source, "call();")
        .unwrap()
        .resolve([]);
    assert!(complete && found.len() == 1 && found[0].label == "other");
}

#[test]
fn a_generic_receiver_cannot_resolve_to_an_unrelated_concrete_type() {
    let src = "struct T; impl T {fn run(&self){}}\nfn caller<T>(value:T){ value.run(); }";
    assert!(lookup("src/lib.rs", src, "run();").is_none());
}

#[test]
fn block_local_callable_items_shadow_the_module_function() {
    for kind in ["const", "static"] {
        let source = format!(
            "fn target() -> u8 {{ 1 }} fn different() -> u8 {{ 2 }} fn inspect() -> u8 {{ {kind} target: fn() -> u8 = different; target() }}"
        );
        assert!(lookup("src/lib.rs", &source, "target() }").is_none());
    }
}

#[test]
fn configured_bindings_shadow_unqualified_calls_only_when_in_scope() {
    let path = "src/lib.rs";
    for (gate, inactive) in [
        ("#[cfg(any())]", true),
        ("#[cfg_attr(all(), cfg(any()))]", true),
        ("#[cfg_attr(any(), cfg(any()))]", false),
        ("#[cfg_attr(feature=\"maybe\", cfg(any()))]", false),
        ("#[cfg(unix)]", false),
        ("#[cfg(all())]", false),
    ] {
        for (caller, resolves) in [
            (
                "fn f() { GATE /* let */ let (run,) = (|| {},); run(); }",
                inactive,
            ),
            ("fn f() { run(); GATE let run = || {}; }", true),
            ("fn f() { run(); GATE fn run() {} }", inactive),
            ("fn f() { GATE const run: fn() = || {}; run(); }", inactive),
            ("fn f() { run(); GATE static run: fn() = || {}; }", inactive),
            ("fn f(GATE run: fn()) { run(); }", inactive),
            (
                "fn f() { GATE let run = || {}; if let Some(run) = Some(|| {}) { run(); } }",
                false,
            ),
        ] {
            let source = format!("fn run() {{}}\n{}", caller.replace("GATE", gate));
            let query = lookup(path, &source, "run();");
            if resolves {
                let (found, complete) = query.unwrap_or_else(|| panic!("{source}")).resolve([]);
                assert!(complete, "{source}");
                let [target] = found.as_slice() else {
                    panic!("{source}: {found:?}")
                };
                assert_eq!(
                    (target.path.as_str(), target.line, target.label.as_str()),
                    (path, 1, "run"),
                    "{source}"
                );
            } else {
                assert!(query.is_none(), "{source}");
            }
        }
    }
}

#[test]
fn a_receivers_type_uses_imports_at_its_declaration() {
    let source = r#"
mod a { pub struct Wallet; impl Wallet { /// From a.
pub fn open(&self) -> u8 { 1 } } }
mod b { pub struct Wallet; impl Wallet { /// From b.
pub fn open(&self) -> u8 { 2 } } }
use crate::a::Wallet;
fn inspect(w: &Wallet) -> u8 { use crate::b::Wallet; let _ = Wallet; w.open() }
"#;
    let q = lookup("src/lib.rs", source, "open() }").unwrap();
    let (hits, complete) = q.resolve([]);
    assert!(complete);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].documentation, "From a.");
}

#[test]
fn block_glob_never_resolves_a_shadowed_outer_callable() {
    let source = "pub fn target() -> u32 { 1 }\nmod nested { pub fn target() -> u32 { 2 } }\nfn actual() -> u32 { use crate::nested::*; target() }";
    for source in [
        source.to_owned(),
        source.replace("nested::*", "nested::{*}"),
    ] {
        assert!(lookup("src/lib.rs", &source, "target()").is_none());
    }
    let specific = "pub fn target() {} mod nested { pub fn target() {} } fn f(){ use crate::nested::*; use crate::target as chosen; chosen() }";
    assert_eq!(
        lookup("src/lib.rs", specific, "chosen()").unwrap().local[0].label,
        "target"
    );
}

#[test]
fn waiting_between_parser_phases_does_not_consume_semantic_work() {
    let source = "use crate::api::call; fn run() { call() }";
    let plan = lookup("src/user.rs", source, "call()").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2100));
    let (hits, complete) = plan.resolve([
        ("src/lib.rs", "mod api; mod user;"),
        ("src/api.rs", "pub fn call() {}"),
    ]);
    assert!(complete);
    assert_eq!(hits[0].label, "api::call");
}

#[test]
fn gated_declarations_imports_and_parents_do_not_prove_a_call() {
    for source in [
        "#[cfg(any())] fn drop(_: u8) {} fn run(){ drop(1); }",
        "struct Wallet; #[cfg_attr(feature=\"switch\",cfg(any()))] impl Wallet {fn drop(){}} fn run(){ Wallet::drop(); }",
        "#[cfg(any())] mod api {pub fn drop(){}} fn run(){ crate::api::drop(); }",
        "mod api {pub fn drop(){}} #[cfg(any())] use crate::api::drop; fn run(){ drop(); }",
    ] {
        if let Some(q) = lookup("src/lib.rs", source, "drop(") {
            let (hits, complete) = q.resolve([]);
            assert!(!complete || hits.is_empty(), "{source}: {hits:?}");
        }
    }
}

#[test]
fn local_alias_and_same_scope_items_have_rust_precedence() {
    let source = "mod first {pub struct Wallet; impl Wallet {pub fn open(){}}} mod second {pub struct Wallet; impl Wallet {pub fn open(){}}} use crate::first::Wallet; fn actual(){ type Wallet = crate::second::Wallet; Wallet::open(); }";
    let (hits, complete) = lookup("src/lib.rs", source, "open()").unwrap().resolve([]);
    assert!(complete);
    assert_eq!(hits[0].label, "second::Wallet::open");
    let source = "#[cfg(test)] mod tests {use super::*; fn helper(){} fn test(){ helper(); }}";
    let (hits, complete) = lookup("src/lib.rs", source, "helper();")
        .unwrap()
        .resolve([]);
    assert!(complete);
    assert_eq!(hits[0].label, "tests::helper");
    let source = "use crate::prelude::*; struct Wallet; impl Wallet { fn open(){} } fn run(){ Wallet::open(); }";
    let (hits, complete) = lookup("src/lib.rs", source, "open();").unwrap().resolve([]);
    assert!(complete);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].label, "Wallet::open");
}

#[test]
fn external_definition_requires_unconditional_module_membership() {
    for (edge, source, expected) in [
        (
            "#[cfg(any())] /* gap */ #[allow(unused)] mod api;",
            API,
            false,
        ),
        ("#[cfg_attr(test, path=\"other.rs\")] mod api;", API, false),
        ("mod api;", "#![cfg(any())]\npub fn actual() {}", false),
        ("#[doc=\"Network\"] mod api;", API, true),
    ] {
        let root = format!("mod user; {edge}");
        let query = lookup(
            "src/user.rs",
            "use crate::api::actual; fn check(){actual();}",
            "actual()",
        )
        .unwrap();
        let (found, complete) =
            query.resolve([("src/lib.rs", root.as_str()), ("src/api.rs", source)]);
        assert_eq!(complete && found.len() == 1, expected, "{edge}, {source}");
    }
}

#[test]
fn qualified_impl_uses_the_type_owner_at_its_declaration() {
    let source = r#"
struct Wallet;
mod other { pub struct Wallet; }
impl other::Wallet { /// Other wallet.
    pub fn open() -> u8 { 1 }
}
mod implementation {
    impl crate::Wallet { /// Root wallet.
        pub fn open() -> u8 { 2 }
        pub fn again() -> u8 { Self::open() }
    }
}
fn actual() -> u8 { Wallet::open() }
"#;
    for (row, line) in source
        .lines()
        .enumerate()
        .filter(|(_, l)| l.contains("::open()"))
    {
        let column = line.find("open()").unwrap() as u32;
        let (found, complete) = plugin_for("src/lib.rs")
            .symbol_lookup("src/lib.rs", source, row as u32 + 1, column)
            .unwrap()
            .resolve([("Cargo.toml", PACKAGE)]);
        assert!(complete);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].documentation, "Root wallet.");
        assert_eq!(found[0].label, "Wallet::open");
        assert_eq!(found[0].line, 9);
    }
}

#[test]
fn impl_aliases_resolve_in_the_implementation_module() {
    for owner in [
        "super::Wallet",
        "self::superfluous::Picked",
        "Picked",
        "Local",
    ] {
        let source = format!(
            "pub struct Wallet; mod other {{ pub struct Wallet; }} impl other::Wallet {{ pub fn open() {{}} }}\n\
             mod nested {{ use crate::Wallet as Picked; type Local = super::Wallet; mod superfluous {{pub struct Picked;}}\n\
             impl {owner} {{ /// Nested impl.\n pub fn open() {{}} }} }} fn run() {{ Wallet::open() }}"
        );
        let (found, complete) = lookup("src/lib.rs", &source, "open() }")
            .unwrap()
            .resolve([]);
        if owner == "self::superfluous::Picked" {
            assert!(found.is_empty());
        } else {
            assert!(complete);
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].documentation, "Nested impl.");
            assert_eq!(found[0].label, "Wallet::open");
        }
    }
}

#[test]
fn a_trait_implementation_cannot_silently_supply_an_inherent_target() {
    let source = "struct Wallet; trait Open {fn open();} impl Open for Wallet {fn open(){}} fn run(){ Wallet::open(); }";
    let (found, complete) = lookup("src/lib.rs", source, "open(); }")
        .unwrap()
        .resolve([]);
    assert!(!complete || found.is_empty());
    let source = source.replace(
        "fn run()",
        "impl Wallet { /// Inherent.\n fn open(){} } fn run()",
    );
    let (found, complete) = lookup("src/lib.rs", &source, "open(); }")
        .unwrap()
        .resolve([]);
    assert!(complete);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].documentation, "Inherent.");
}

#[test]
fn opaque_method_or_impl_attributes_preserve_viable_trait_targets() {
    for (on_impl, on_method) in [
        ("", "#[erase::item]"),
        ("#[erase::item]", ""),
        ("", "#[cfg_attr(feature=\"trace\", instrument)]"),
    ] {
        let source = format!(
            "struct A; trait T {{ fn pick(self) -> u8; }}
             impl T for A {{ fn pick(self) -> u8 {{ 2 }} }}
             {on_impl} impl A {{ {on_method} fn pick(self) -> u8 {{ 1 }} fn also(a: A) -> u8 {{ a.pick() /* inside */ }} }}
             fn run(a: A) -> u8 {{ a.pick() /* outside */ }}"
        );
        for marker in ["pick() /* inside", "pick() /* outside"] {
            let (found, complete) = lookup("src/lib.rs", &source, marker).unwrap().resolve([]);
            assert!(!complete, "{on_impl}{on_method} {marker}: {found:?}");
            assert!(found.iter().any(|d| d.label == "<A as T>::pick"));
        }
    }
}

#[test]
fn opaque_module_can_remove_an_inherent_method_while_preserving_its_caller() {
    let source = "struct A; trait T { fn pick(self) -> u8; }
        impl T for A { fn pick(self) -> u8 { 2 } }
        #[erase::item] mod methods {
            impl super::A { pub fn pick(self) -> u8 { 1 } }
            use super::T;
            pub fn inner(a: super::A) -> u8 { a.pick() /* inside */ }
        }
        fn run(a: A) -> u8 { a.pick() /* outside */ }";
    for marker in ["pick() /* outside", "pick() /* inside"] {
        let (found, complete) = lookup("src/lib.rs", source, marker).unwrap().resolve([]);
        assert!(!complete, "{marker}: {found:?}");
        assert!(
            found.iter().any(|d| d.label == "<A as T>::pick"),
            "{marker}: {found:?}"
        );
    }
}

#[test]
fn opaque_module_can_change_the_receivers_type_at_the_call_site() {
    for (attr, exact) in [
        ("rewrite::module", false),
        ("cfg_attr(any(), rewrite::module)", true),
        ("allow(dead_code)", true),
    ] {
        let source = format!(
            "struct A; impl A {{ fn pick(self) {{}} }}
             struct B; impl B {{ fn pick(self) {{}} }}
             #[{attr}] mod caller {{ pub fn run(a: super::A) {{ a.pick(); }} }}"
        );
        assert_eq!(
            precise_target(&source, "pick();").map(|d| d.line),
            exact.then_some(1),
            "{attr}"
        );
    }
}

#[test]
fn opaque_callers_can_rewrite_the_type_of_a_method_receiver() {
    for caller in [
        "ATTR fn read(a: A) { a.pick(); }",
        "ATTR impl Context { fn read(a: A) { a.pick(); } }",
        "ATTR trait Read { fn read(a: A) { a.pick(); } }",
    ] {
        for (attr, expected) in [
            ("#[rewrite::caller]", None),
            ("#[cfg_attr(feature=\"rewrite\", rewrite::caller)]", None),
            ("#[cfg_attr(any(), rewrite::caller)]", Some("A::pick")),
            ("#[allow(dead_code)]", Some("A::pick")),
        ] {
            let source = format!(
                "struct A; struct B; struct Context;
                 impl A {{ fn pick(self) {{}} }} impl B {{ fn pick(self) {{}} }}
                 {}",
                caller.replace("ATTR", attr)
            );
            let target = precise_target(&source, "pick();");
            assert_eq!(
                target.as_ref().map(|d| d.label.as_str()),
                expected,
                "{caller} {attr}"
            );
        }
    }
}

#[test]
fn rewritten_nominal_parameters_cannot_exclude_a_trait_method() {
    for (attributes, arguments, exact) in [
        ("#[add_param]", "u8, i32", false),
        (
            "use rewrite::attr as derive; #[derive(Debug)]",
            "u8, i32",
            false,
        ),
        ("#[derive(Debug)]", "u8", true),
        ("#[cfg_attr(any(), add_param)]", "u8", true),
    ] {
        let source = format!(
            "{attributes} struct Wallet<T>(T);
             trait Open {{ fn open(&self) -> u8; }}
             impl Open for Wallet<{arguments}> {{ fn open(&self) -> u8 {{ 2 }} }}
             impl<T> Wallet<T> {{ fn open(&self) -> u8 {{ 1 }} }}
             fn run(w: &Wallet<{arguments}>) -> u8 {{ w.open() }}"
        );
        let (found, complete) = lookup("src/lib.rs", &source, "open() }")
            .unwrap()
            .resolve([]);
        assert_eq!(complete, exact, "{attributes}: {found:?}");
        assert!(found.iter().any(|d| d.label == "Wallet::open"));
        assert_eq!(
            found.iter().any(|d| d.label == "<Wallet as Open>::open"),
            !exact
        );
    }
}

#[test]
fn erased_nominal_items_cannot_hide_a_glob_receiver() {
    for declaration in [
        "struct Selected;",
        "enum Selected { A }",
        "union Selected { a: u8 }",
    ] {
        let source = format!(
            "mod fallback {{ pub struct Selected; impl Selected {{ pub fn pick(self) {{}} }} }}
             use crate::fallback::*; #[erase::item] {declaration}
             trait Pick {{ fn pick(self); }} impl Pick for Selected {{ fn pick(self) {{}} }}
             fn run(x: Selected) {{ x.pick(); }}"
        );
        assert!(
            lookup("src/lib.rs", &source, "pick();").is_none(),
            "{declaration}"
        );
    }
}

#[test]
fn opaque_nominal_attributes_can_introduce_a_competing_constructor() {
    for (attr, exact) in [
        ("rewrite::constructor", false),
        ("cfg_attr(feature=\"rewrite\", rewrite::constructor)", false),
        ("cfg_attr(any(), rewrite::constructor)", true),
        ("cfg_attr(all(), derive(Debug))", true),
        ("allow(dead_code)", true),
    ] {
        for declaration in ["enum Task { Other }", "struct Task;"] {
            let source = format!(
                "#[{attr}] {declaration}
                 impl Task {{ fn pick() {{}} }}
                 fn run() {{ Task::pick(); }}"
            );
            let target = precise_target(&source, "pick();");
            assert_eq!(
                target.map(|d| d.line),
                exact.then_some(2),
                "{attr} {declaration}"
            );
        }
    }
}

#[test]
fn imported_derive_can_replace_an_enum() {
    for (imports, exact) in [
        ("use rewrite::constructor as derive;", false),
        ("use rewrite::*;", false),
        ("install_import!();", false),
        ("#[macro_use] extern crate rewrite;", false),
        ("#[cfg(any())] use rewrite::constructor as derive;", true),
        ("use unrelated::Thing;", true),
        ("#[derive(Default)] struct Sibling;", true),
        (
            "use std::fmt::Debug; #[derive(Default)] struct Sibling;",
            true,
        ),
        (
            "use emit::Alias as Default; #[derive(Default)] #[derive(Debug)] struct Sibling;",
            false,
        ),
        (
            "#[derive(Debug)] #[derive(Default)] struct Sibling; use emit::Alias as Default;",
            false,
        ),
        (
            "#[cfg_attr(all(), derive(Copy, Clone))] struct Sibling;",
            true,
        ),
        ("#[derive(EmitAlias)] struct Sibling;", false),
        ("#[derive(custom::Default)] struct Sibling;", false),
        ("#[derive(Debug, EmitAlias)] struct Sibling;", false),
        (
            "use custom::EmitAlias as Default; #[derive(Default)] struct Sibling;",
            false,
        ),
        ("#[opaque] #[derive(Default)] struct Sibling;", false),
    ] {
        let source = format!(
            "{imports} #[derive(Debug)] enum Task {{ Other }}
             impl Task {{ fn pick() {{}} }}
             fn run() {{ Task::pick(); }}"
        );
        let target = precise_target(&source, "pick();");
        assert_eq!(target.map(|d| d.line), exact.then_some(2), "{imports}");
    }
}

#[test]
fn opaque_import_can_yield_to_a_glob() {
    for (attr, exact) in [
        ("erase::item", false),
        ("cfg_attr(feature=\"maybe\", erase::item)", false),
        ("cfg_attr(any(), erase::item)", true),
        ("allow(unused_imports)", true),
    ] {
        for import in ["old::pick", "old::original as pick"] {
            let source = format!(
                "mod old {{ pub fn pick() {{}} pub fn original() {{}} }}
                 mod new {{ pub fn pick() {{}} }}
                 #[{attr}] use crate::{import}; use crate::new::*;
                 fn run() {{ pick(); }}"
            );
            let target = precise_target(&source, "pick();");
            assert_eq!(
                target.map(|d| d.line),
                exact.then_some(1),
                "{attr} {import}"
            );
        }
    }
}

#[test]
fn opaque_type_and_crate_aliases_cannot_shadow_a_fallback_path_with_certainty() {
    for (alias, root_target) in [
        (
            "type Selected = Old;",
            "struct Old; impl Old { fn pick() {} }",
        ),
        ("extern crate self as Selected;", "pub fn pick() {}"),
    ] {
        let source = format!(
            "{root_target} mod fallback {{ pub mod Selected {{ pub fn pick() {{}} }} }}
             use crate::fallback::*; #[erase::item] {alias}
             fn run() {{ Selected::pick(); }}"
        );
        let target = precise_target(&source, "pick();");
        assert!(target.is_none(), "{alias}: {target:?}");
    }
}

#[test]
fn explicit_receiver_arguments_cannot_borrow_a_default_types_inherent_method() {
    let source = "struct Wallet<T = bool>(T); trait Open { fn open(&self); } impl Open for Wallet<u8> { fn open(&self){} } impl Wallet { fn open(&self){} } fn run(w: &Wallet<u8>) { w.open(); }";
    if let Some(q) = lookup("src/lib.rs", source, "open();") {
        let (found, complete) = q.resolve([]);
        assert!(!complete || found.is_empty());
    }
}

#[test]
fn competing_trait_receiver_adjustments_do_not_select_an_exact_inherent_method() {
    let source = "struct Wallet; trait Open { fn open(&self); } impl Open for Wallet { fn open(&self){} } impl Wallet { fn open(&mut self){} } fn run(mut w: Wallet) { w.open(); }";
    let (found, complete) = lookup("src/lib.rs", source, "open();").unwrap().resolve([]);
    assert!(!complete || found.is_empty(), "{found:?}");
    assert!(found.iter().any(|d| d.label == "<Wallet as Open>::open"));
    let inherited = source
        .replace("fn open(&self);", "fn open(&self){}")
        .replace(
            "impl Open for Wallet { fn open(&self){} }",
            "impl Open for Wallet {}",
        );
    let (found, complete) = lookup("src/lib.rs", &inherited, "open();")
        .unwrap()
        .resolve([]);
    assert!(!complete || found.is_empty(), "{found:?}");
}

#[test]
fn associated_members_are_not_lexical_names_in_impl_and_trait_bodies() {
    for associated in ["Error", "Other"] {
        let s = format!(
            "mod api {{ pub struct Error; impl Error {{ /// Module error.\n pub fn new() {{}} }} pub fn target() {{}} }} use crate::api::{{Error, target}}; struct Other; impl Other {{fn new(){{}}}} struct Order; trait Try {{ type Error; fn target(); fn inspect(); }} impl Try for Order {{type Error = {associated}; fn target() {{}} fn inspect() {{ Error::new(); target(); }} }}"
        );
        for (marker, label) in [
            ("new();", "api::Error::new"),
            ("target(); }", "api::target"),
        ] {
            let (found, complete) = lookup("src/lib.rs", &s, marker).unwrap().resolve([]);
            assert!(complete);
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].label, label);
        }
    }
    let s = "mod x {pub fn target(){}} use crate::x::target; trait Run {fn target(); fn run(){ target(); }}";
    let (found, complete) = lookup("src/lib.rs", s, "target(); }").unwrap().resolve([]);
    assert!(complete);
    assert_eq!(found[0].label, "x::target");
}

#[test]
fn cfg_attr_changes_membership_only_when_it_applies_a_gate() {
    let source = r#"
#[cfg_attr(feature="serde", derive(Debug))]
struct Wallet;
#[cfg_attr(test, allow(dead_code))]
impl Wallet { #[cfg_attr(feature="trace", inline)] fn open(){} }
fn run(){ Wallet::open(); }
"#;
    let (found, exact) = lookup("src/lib.rs", source, "open();").unwrap().resolve([]);
    assert!(exact);
    assert_eq!(found[0].label, "Wallet::open");
    for (attribute, exact) in [
        ("cfg_attr(any(), cfg(any()))", true),
        (
            "cfg_attr(feature=\"maybe\", cfg_attr(test, cfg(any())))",
            false,
        ),
        ("cfg_attr(test, doc=\"cfg(any())\", allow(unused))", true),
    ] {
        let s = format!("#[{attribute}] fn make(){{}} fn run(){{make();}}");
        let (found, complete) = lookup("src/lib.rs", &s, "make();").unwrap().resolve([]);
        assert_eq!(found.len(), 1);
        assert_eq!(complete, exact, "{attribute}");
    }
}

#[test]
fn conditional_variants_are_possible_but_never_inactive_or_precise() {
    let s = r#"
#[cfg(feature="a")] fn make(){}
#[cfg(not(feature="a"))] fn make(){}
#[cfg(any())] fn make(){}
#[cfg(false)] fn make(){}
fn run(){make();}
"#;
    let (found, complete) = lookup("src/lib.rs", s, "make();").unwrap().resolve([]);
    assert!(!complete);
    assert_eq!(found.iter().map(|d| d.line).collect::<Vec<_>>(), [2, 3]);
}

#[test]
fn receiverless_associated_function_is_never_a_dot_method() {
    let source = r#"
struct Wallet;
impl Wallet { fn to_string() -> String { "associated function".into() } }
impl std::fmt::Display for Wallet {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { out.write_str("ToString trait") }
}
fn run(w: Wallet) { let _ = w.to_string(); let _ = Wallet::to_string(); }
"#;
    let (dot, _) = lookup("src/lib.rs", source, "to_string(); let")
        .unwrap()
        .resolve([]);
    assert!(dot.is_empty(), "{dot:?}");
    let (associated, complete) = lookup("src/lib.rs", source, "to_string(); }")
        .unwrap()
        .resolve([]);
    assert!(complete);
    assert_eq!(associated.len(), 1);
    assert_eq!(associated[0].line, 3);
    assert_eq!(associated[0].label, "Wallet::to_string");
}

#[test]
fn dot_call_eligibility_recognizes_the_first_parameter_as_self() {
    for (receiver, expression_type) in [
        ("self", "Wallet"),
        ("mut self", "Wallet"),
        ("&self", "&Wallet"),
        ("&mut self", "&mut Wallet"),
        ("&'a self", "&Wallet"),
        ("self: Self", "Wallet"),
        ("self: &Self", "&Wallet"),
        ("mut self: Self", "Wallet"),
        ("/* source */ self: &Self", "&Wallet"),
        ("#[allow(unused)] self: &Self", "&Wallet"),
    ] {
        let source = format!(
            "struct Wallet; impl Wallet {{fn run<'a>({receiver}) {{}}}} fn use_it(w: {expression_type}) {{ w.run(); }}"
        );
        let (found, complete) = lookup("src/lib.rs", &source, "run();").unwrap().resolve([]);
        assert!(complete, "{receiver}");
        assert_eq!(found.len(), 1, "{receiver}");
    }
    let source =
        "struct Wallet; impl Wallet {fn run(value: Self) {}} fn use_it(w: Wallet) { w.run(); }";
    assert!(
        lookup("src/lib.rs", source, "run();")
            .unwrap()
            .resolve([])
            .0
            .is_empty()
    );
}

#[test]
fn an_unconstrained_inherent_impl_is_precise_for_a_generic_receiver_and_self() {
    let source = "struct Wallet<T>(T); impl<T> Wallet<T> { fn open(&self) {} fn again(&self) { Self::open(self); } } fn run(w: &Wallet<u8>) { w.open(); }";
    for marker in ["open(self);", "open();"] {
        let (found, complete) = lookup("src/lib.rs", source, marker).unwrap().resolve([]);
        assert!(complete, "{marker}: {found:?}");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].label, "Wallet::open");
    }
}

#[test]
fn concrete_and_defaulted_impls_stay_possible_for_a_generic_receiver() {
    for source in [
        "struct Wallet<T>(T); impl Wallet<u8> { fn open(&self){} } impl Wallet<u16> { fn open(&self){} } fn run(w: &Wallet<u8>) {w.open();}",
        "struct Wallet<T=bool>(T); impl<T> Wallet<T> { fn open(&self){} } fn run(w:&Wallet<u8>){w.open();}",
        "struct Wallet<T,U=bool>(T,U); impl<T> Wallet<T> {fn open(&self){}} fn run(w:&Wallet<u8,u8>){w.open();}",
        "struct Wallet<T>(T); impl<T> Wallet<T> where T: Copy { fn open(&self){} } fn run(w:&Wallet<u8>){w.open();}",
        "struct Wallet<T>(T); impl<T> Wallet<T> { fn open(&self) where T: Copy {} } fn run(w:&Wallet<u8>){w.open();}",
        "struct Wallet<T,U>(T,U); impl<T> Wallet<T,T> {fn open(&self){}} fn run(w:&Wallet<u8,u16>){w.open();}",
    ] {
        let (found, complete) = lookup("src/lib.rs", source, "open();").unwrap().resolve([]);
        assert!(!complete && !found.is_empty(), "{source}: {found:?}");
    }
}

#[test]
fn a_wrapped_or_gated_receiver_needs_further_proof() {
    for (receiver, expected) in [
        ("self: Box<Self>", 1),
        ("#[cfg(feature=\"fast\")] &self", 1),
        ("#[cfg(any())] &self", 0),
    ] {
        let s = format!(
            "struct Wallet; impl Wallet {{fn run({receiver}) {{}}}} fn use_it(w: Wallet) {{ w.run(); }}"
        );
        let (found, complete) = lookup("src/lib.rs", &s, "run();").unwrap().resolve([]);
        assert_eq!(found.len(), expected, "{receiver}");
        assert!(!(complete && found.len() == 1), "{receiver}");
    }
}

#[test]
fn destructured_parameters_do_not_inherit_the_outer_type() {
    for (param, outer) in [
        (
            "Envelope { wallet: w }: Envelope",
            "struct Envelope { wallet: Wallet }",
        ),
        ("Envelope(w): Envelope", "struct Envelope(Wallet)"),
    ] {
        let s = format!(
            "struct Wallet; {outer} impl Wallet {{ /// Field.\n fn open(self) {{}} }} impl Envelope {{ /// Envelope.\n fn open(self) {{}} }} fn inspect({param}) {{ w.open(); }}"
        );
        let (found, complete) = lookup("src/lib.rs", &s, "open();").unwrap().resolve([]);
        assert!(!complete, "{param}: {found:?}");
        assert!(found.iter().any(|d| d.documentation == "Field."));
        let plain = s.replace(param, "w: Wallet");
        let (found, complete) = lookup("src/lib.rs", &plain, "open();").unwrap().resolve([]);
        assert!(complete);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].documentation, "Field.");
    }
}

#[test]
fn external_blanket_methods_can_precede_an_autoborrowed_inherent_receiver() {
    let source = r#"struct Wallet; struct Token;
impl Wallet { fn into(&self)->u8 {0} fn to_string(&mut self)->String {String::new()} }
impl From<Wallet> for Token {fn from(_:Wallet)->Token{Token}}
impl std::fmt::Display for Wallet {fn fmt(&self, out:&mut std::fmt::Formatter<'_>)->std::fmt::Result{out.write_str("wallet")}}
fn convert(w:Wallet)->Token {w.into()}
fn display(w:Wallet)->String {w.to_string()}
fn borrowed(w:&Wallet)->u8 {w.into()}
fn mutable(w:&mut Wallet)->String {w.to_string()}
fn associated(w:&Wallet)->u8 {Wallet::into(w)}"#;
    for (call, precise, label) in [
        ("into()}\nfn display", false, "Wallet::into"),
        ("to_string()}\nfn borrowed", false, "Wallet::to_string"),
        ("into()}\nfn mutable", true, "Wallet::into"),
        ("to_string()}\nfn associated", true, "Wallet::to_string"),
        ("into(w)}", true, "Wallet::into"),
    ] {
        let (found, complete) = lookup("src/lib.rs", source, call).unwrap().resolve([]);
        assert_eq!(complete, precise, "{call}: {found:?}");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].label, label);
    }
}

#[test]
fn direct_inherent_receiver_precedes_even_an_in_scope_trait() {
    let s = "struct Wallet; trait Open { fn open(&self) {} } impl Open for Wallet {} impl Wallet {fn open(&self) {} fn again(&self) { self.open(); }} fn run(w:&Wallet) {w.open();}";
    for source in [
        s.to_owned(),
        s.replace(
            "impl Open for Wallet {}",
            "impl Open for Wallet {fn open(&self) {}}",
        ),
    ] {
        for call in ["open(); }", "open();}"] {
            let (found, complete) = lookup("src/lib.rs", &source, call).unwrap().resolve([]);
            assert!(complete, "{call}: {found:?}");
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].label, "Wallet::open");
        }
    }
}

#[test]
fn a_destructured_shorthand_local_shadows_a_typed_parameter() {
    let source = "struct Outer; struct Wallet; struct Envelope {w: Wallet} impl Outer {fn open(self){}} impl Wallet {fn open(self){}} fn run(w: Outer, e: Envelope){let Envelope{w} = e; w.open();}";
    let (found, complete) = lookup("src/lib.rs", source, "open();").unwrap().resolve([]);
    assert!(!complete);
    assert_eq!(found.len(), 2);
}

#[test]
fn pattern_macros_can_introduce_a_receiver_or_callable_within_their_scope() {
    for (call, marker, value, ty, label) in [
        ("x.pick()", "pick()", "B", "B", "A::pick"),
        ("action()", "action()", "|| {}", "fn()", "action"),
    ] {
        for (body, exact) in [
            ("let pattern::binding!() = VALUE; CALL;", false),
            ("let (_, pattern::binding!()) = ((), VALUE); CALL;", false),
            (
                "if let Some(pattern::binding!()) = Some(VALUE) { CALL; }",
                false,
            ),
            (
                "match VALUE { pattern::binding!() if { CALL; true } => {}, _ => {} }",
                false,
            ),
            ("for pattern::binding!() in [VALUE] { CALL; }", false),
            ("let _ = |pattern::binding!(): TYPE| { CALL; };", false),
            ("#[cfg(any())] let pattern::binding!() = VALUE; CALL;", true),
            (
                "let Pair { #[cfg(any())] value: pattern::binding!(), .. } = Pair { value: VALUE }; CALL;",
                false,
            ),
            (
                "let Pair { #[allow(unused)] value: pattern::binding!(), .. } = Pair { value: VALUE }; CALL;",
                false,
            ),
            ("let pattern::binding!() = { CALL; VALUE };", true),
            ("{ let pattern::binding!() = VALUE; } CALL;", true),
            (
                "if let Some(pattern::binding!()) = Some(VALUE) {} else { CALL; }",
                true,
            ),
        ] {
            let body = body
                .replace("VALUE", value)
                .replace("CALL", call)
                .replace("TYPE", ty);
            let source = format!(
                "struct A; struct B; impl A {{ fn pick(self) {{}} }} impl B {{ fn pick(self) {{}} }}
                 struct Pair<T> {{ value: T }} fn action() {{}} fn run(x: A) {{ {body} }}"
            );
            let target = precise_target(&source, marker);
            assert_eq!(
                target.as_ref().map(|d| d.label.as_str()),
                exact.then_some(label),
                "{body}"
            );
        }
    }
}

#[test]
fn a_new_typed_local_supersedes_a_recovered_pattern() {
    let source = "struct A; impl A { fn pick(self) {} } struct Pair { value: u8 }
        fn run(p: Pair) { let Pair { #[allow(unused)] value: pattern::binding!(), .. } = p;
        let x: A = A; x.pick(); }";
    assert_eq!(
        precise_target(source, "pick();")
            .map(|d| d.label)
            .as_deref(),
        Some("A::pick")
    );
}

#[test]
fn match_pattern_bindings_do_not_shadow_its_own_const_arguments() {
    let source = "const fn action() -> u8 { 1 } struct Wrap<const N: u8>(u8);
        fn run(w: Wrap<1>) { match w { Wrap::<{action()}>(pattern::callable!()) => {} } }";
    assert_eq!(
        precise_target(source, "action()}")
            .map(|d| d.label)
            .as_deref(),
        Some("action")
    );
}

#[test]
fn function_parameter_macros_can_shadow_free_calls() {
    for (parameter, exact) in [
        ("pattern::callable!(): fn()", false),
        ("#[cfg(any())] pattern::callable!(): fn()", true),
        (
            "Pair { #[allow(unused)] value: pattern::callable!(), .. }: Pair",
            false,
        ),
    ] {
        let source = format!(
            "struct Pair {{ value: fn() }} fn action() {{}} fn run({parameter}) {{ action(); }}"
        );
        let target = precise_target(&source, "action();");
        assert_eq!(target.is_some(), exact, "{parameter}: {target:?}");
    }
}

#[test]
fn configured_local_shadows_follow_rust_lexical_order() {
    for (gate, expected) in [
        ("#[cfg(any())]", Some("Wallet::open")),
        ("#[cfg_attr(all(), cfg(any()))]", Some("Wallet::open")),
        ("#[cfg_attr(any(), cfg(any()))]", Some("Envelope::open")),
        (
            "#[cfg_attr(feature=\"fast\", allow(unused))]",
            Some("Envelope::open"),
        ),
        ("#[cfg(feature=\"fast\")]", None),
        ("#[cfg(target_os=\"linux\")]", None),
        ("#[cfg_attr(feature=\"fast\", cfg(any()))]", None),
        ("", Some("Envelope::open")),
    ] {
        let s = format!(
            "struct Wallet; struct Envelope; impl Wallet {{fn open(self){{}}}} impl Envelope {{fn open(self){{}}}} fn inspect(w: Wallet) {{ {gate} /* binding */ let w: Envelope = Envelope; w.open(); }}"
        );
        let (found, complete) = lookup("src/lib.rs", &s, "open();").unwrap().resolve([]);
        assert_eq!(complete, expected.is_some(), "{gate}: {found:?}");
        if let Some(label) = expected {
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].label, label, "{gate}");
        } else {
            assert_eq!(found.len(), 2, "{gate}: {found:?}");
        }
    }
}

#[test]
fn conditional_bindings_must_agree_at_their_declarations() {
    let source = "mod a {pub struct W; impl W {pub fn open(self){}}} mod b {pub struct W; impl W {pub fn open(self){}}} use crate::a::W; fn run(w: W) { { use crate::b::W; #[cfg(unix)] let w: W = W; w.open(); } }";
    let (found, complete) = lookup("src/lib.rs", source, "open();").unwrap().resolve([]);
    assert!(!(complete && found.len() == 1), "{found:?}");
    let alias = source.replace(
        "use crate::b::W; #[cfg(unix)] let w: W = W;",
        "use crate::a::W as Alias; #[cfg(unix)] let w: Alias = Alias;",
    );
    let (found, complete) = lookup("src/lib.rs", &alias, "open();").unwrap().resolve([]);
    assert!(complete);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].label, "a::W::open");
}

#[test]
fn inactive_parameter_and_inner_binding_fall_back_to_the_active_binding() {
    let source = "struct A; struct B; impl A {fn open(self){}} impl B {fn open(self){}} fn run(#[cfg(any())] w: A, w: B) {{ #[cfg(any())] let w: A = A; w.open(); }}";
    for code in [
        source.to_owned(),
        source.replace(
            "#[cfg(any())] let w: A = A; w.open();",
            "let _ = |#[cfg(any())] w: A| w.open();",
        ),
    ] {
        let (found, complete) = lookup("src/lib.rs", &code, "open();").unwrap().resolve([]);
        assert!(complete);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].label, "B::open");
    }
}

#[test]
fn rust_identifier_spellings_share_bindings_and_preserve_definition_spelling() {
    for (decl, call) in [("r#run", "run"), ("cafe\u{301}", "café")] {
        let source = format!("fn {call}() {{}} fn inspect() {{let {decl} = || 2; {call}();}}");
        assert!(lookup("src/lib.rs", &source, &format!("{call}();")).is_none());
    }
    let source = "mod r#api { pub fn cafe\u{301}() {} } fn café() {} fn inspect(){use crate::api::café as r#café; café();}";
    let (hits, complete) = lookup("src/lib.rs", source, "café();").unwrap().resolve([]);
    assert!(complete);
    assert_eq!(hits[0].label, "r#api::cafe\u{301}");
    let source = "struct T; impl T {fn make(){}} trait Make {fn make();} fn inspect<r#T: Make>() { T::make(); }";
    assert!(lookup("src/lib.rs", source, "make();").is_none());
}

#[test]
fn pattern_bindings_start_after_the_initializer_and_end_before_else() {
    let functions =
        "fn run() -> Option<fn() -> bool> { None } fn inspect(value: Option<fn() -> bool>)";
    for body in [
        "if let Some(run) = run() {}",
        "if let Some(run) = value {} else { run(); }",
        "for run in run() {}",
        "while let Some(run) = run() {}",
        "if run().is_some() && let Some(run) = value {}",
    ] {
        let source = format!("{functions} {{ {body} }}");
        let (found, complete) = lookup("src/lib.rs", &source, "run()").unwrap().resolve([]);
        assert!(complete);
        assert_eq!(found[0].label, "run");
    }
    for body in [
        "if let Some(run) = value && run() {}",
        "for run in value {run();}",
    ] {
        let source = format!("{functions} {{ {body} }}");
        assert!(lookup("src/lib.rs", &source, "run()").is_none());
    }
    for body in [
        "for w in w.items() {}",
        "if let Some(w) = value {} else { w.items(); }",
    ] {
        let source = format!(
            "struct W; impl W {{fn items(self) -> Option<W> {{None}}}} fn inspect(w: W, value: Option<W>) {{ {body} }}"
        );
        let (found, complete) = lookup("src/lib.rs", &source, "items()")
            .unwrap()
            .resolve([]);
        assert!(complete);
        assert_eq!(found[0].label, "W::items");
    }
}

#[test]
fn retained_definition_labels_fit_the_qualified_name_budget() {
    for (outer, inner) in [(1500, 1), (600, 419), (600, 417)] {
        let source = format!(
            "mod {} {{mod {} {{fn run() {{}} fn inspect() {{ run(); }} }} }}",
            "a".repeat(outer),
            "b".repeat(inner)
        );
        for marker in ["run() {}", "run();"] {
            let (hits, complete) = lookup("src/lib.rs", &source, marker)
                .map(|q| q.resolve([]))
                .unwrap_or_default();
            if outer + inner + 7 <= 1024 {
                assert!(complete);
                assert_eq!(hits[0].label.len(), 1024);
            } else {
                assert!(!complete);
                assert!(hits.is_empty());
            }
        }
    }
    let long_trait = "T".repeat(1024);
    let source = format!(
        "struct W; trait {long_trait} {{fn run(self);}} impl {long_trait} for W {{fn run(self){{}}}} impl W {{fn run(self){{}}}} fn inspect(w: W){{w.run();}}"
    );
    let (hits, complete) = lookup("src/lib.rs", &source, "run();").unwrap().resolve([]);
    assert!(!complete);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].label, "W::run");
}

#[test]
fn match_guard_calls_use_only_visible_pattern_bindings() {
    let source = r#"fn check() -> bool { true }
enum E { Case(fn()) }
fn f(v: E) {
    match v {
        E::Case(_) if check() => { check(); },
        E::Case(_) if let Some(check) = Some(if check() { || true } else { || false })
            && check() => { check(); },
        E::Case(check) => { let _ = check(); },
    }
}"#;
    let query = |line: u32, last: bool| {
        let row = source.lines().nth(line as usize - 1).unwrap();
        let column = if last {
            row.rfind("check()")
        } else {
            row.find("check()")
        }
        .unwrap();
        plugin_for("src/lib.rs").symbol_lookup("src/lib.rs", source, line, column as u32)
    };
    for (line, last) in [(5, false), (5, true), (6, true)] {
        assert_eq!(query(line, last).unwrap().local[0].line, 1);
    }
    for (line, last) in [(7, false), (7, true), (8, true)] {
        assert!(query(line, last).is_none());
    }
}

#[test]
fn local_tuple_constructor_shadows_for_the_whole_block_when_present() {
    for (attribute, shadows) in [
        ("", true),
        ("#[cfg(feature = \"maybe\")]", true),
        ("#[cfg(any())]", false),
    ] {
        let source = format!(
            "fn Wrap(_: u8) {{}} fn f() {{ Wrap(1); {attribute} struct Wrap(u8); Wrap(2); fn inner() {{ Wrap(3); }} }}"
        );
        for call in ["Wrap(1)", "Wrap(2)", "Wrap(3)"] {
            assert_eq!(lookup("src/lib.rs", &source, call).is_none(), shadows);
        }
    }
}

#[test]
fn block_items_shadow_outer_typed_receivers_throughout_the_block() {
    for item in [
        "const v: B = B;",
        "static v: B = B;",
        "use crate::values::{DEFAULT as v};",
        "use crate::values::*;",
        "struct v; GATE impl v {fn open(self){}}",
    ] {
        for (gate, permits_outer) in [
            ("", false),
            ("#[cfg(unix)]", false),
            ("#[cfg(any())]", true),
        ] {
            let item = item.replace("GATE", gate);
            let source = format!(
                "#[derive(Copy, Clone)] struct B; struct A; impl A {{fn open(self){{}}}} impl B {{fn open(self){{}}}} mod values {{pub const DEFAULT: super::B = super::B; pub const v: super::B = super::B;}} fn run(v: A) {{{{ v.open(); {gate} {item} }}}}"
            );
            let (hits, complete) = lookup("src/lib.rs", &source, "open();")
                .unwrap()
                .resolve([]);
            let precise_outer = complete && hits.len() == 1 && hits[0].label == "A::open";
            assert_eq!(precise_outer, permits_outer, "{gate} {item}");
        }
    }
}

#[test]
fn an_inner_let_receiver_precedes_block_items_and_outer_lets() {
    let source = "struct A; struct B; impl A {fn open(self){}} impl B {fn open(self){}} fn run(){let v: B=B; {fn v(){} let v: A=A; v.open();}}";
    let (hits, complete) = lookup("src/lib.rs", source, "open();").unwrap().resolve([]);
    assert!(complete);
    assert_eq!(
        hits.iter().map(|h| h.label.as_str()).collect::<Vec<_>>(),
        ["A::open"]
    );
}

#[test]
fn raw_shadow_cannot_select_an_outer_receiver() {
    for (outer, inner) in [("w", "r#w"), ("r#w", "w")] {
        let s = format!(
            "struct Wallet; struct Envelope; impl Wallet {{fn open(self){{}}}} impl Envelope {{fn open(self){{}}}} fn review({outer}:Wallet){{let {inner}:Envelope=Envelope; {outer}.open();}}"
        );
        let (found, complete) = lookup("src/lib.rs", &s, "open();").unwrap().resolve([]);
        assert!(complete);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].label, "Envelope::open");
    }
}

#[test]
fn raw_and_plain_bindings_share_a_lexical_name_but_keep_source_coordinates() {
    for (caller, local) in [("w", "r#w"), ("r#w", "w")] {
        for (attr, expected) in [
            ("", Some("Envelope::r#open")),
            ("#[cfg(any())]", Some("Wallet::r#open")),
            ("#[cfg(unix)]", None),
        ] {
            let source = format!(
                "struct Wallet; struct Envelope;\nimpl Wallet {{ fn r#open(self) {{}} }}\nimpl Envelope {{ fn r#open(self) {{}} }}\nfn run({caller}:Wallet) {{ {attr} let {local}:Envelope = Envelope; {caller}.open(); }}"
            );
            let (found, complete) = lookup("src/lib.rs", &source, "open();")
                .unwrap()
                .resolve([]);
            if let Some(label) = expected {
                assert!(complete);
                assert_eq!(found.len(), 1);
                assert_eq!(found[0].label, label);
                let line = source.lines().nth(found[0].line as usize - 1).unwrap();
                assert!(line[found[0].column as usize..].starts_with("r#open"));
            } else {
                assert!(!complete);
                assert_eq!(found.len(), 2);
            }
        }
        let source = format!("fn {caller}() {{}} fn run({local}:fn()) {{ {caller}(); }}");
        assert!(lookup("src/lib.rs", &source, &format!("{caller}();")).is_none());
    }
}

#[test]
fn inherent_method_visibility_is_checked_from_the_calls_lexical_module() {
    for (vis, from_parent, from_root) in [
        ("", false, false),
        ("pub(self)", false, false),
        ("pub(super)", true, false),
        ("pub(in crate::outer)", true, false),
        ("pub(in super)", true, false),
        ("pub(in super::super)", true, true),
        ("pub(in crate::r#outer::methods)", false, false),
        ("pub(in crate /* ancestor */ ::outer)", true, false),
        ("pub(crate)", true, true),
        ("pub", true, true),
    ] {
        let s = format!(
            r#"pub struct Wallet;
trait Open {{fn open(self);}} impl Open for Wallet {{ fn open(self) {{}} }}
mod outer {{
    pub mod methods {{
        impl crate::Wallet {{ {vis} fn open(self) {{}} }}
        fn inside(w: crate::Wallet) {{ w.open(); /* inside */ }}
        mod deeper {{fn descendant(w: crate::Wallet) {{w.open(); /* descendant */}}}}
    }}
    use crate::Open;
    fn parent(w: crate::Wallet) {{ w.open(); /* parent */ }}
}}
fn root(w: Wallet) {{ w.open(); /* root */ }}"#
        );
        for (tag, direct) in [
            ("inside", true),
            ("descendant", true),
            ("parent", from_parent),
            ("root", from_root),
        ] {
            let (found, complete) = lookup("src/lib.rs", &s, &format!("open(); /* {tag}"))
                .unwrap()
                .resolve([]);
            assert_eq!(
                complete && found.len() == 1 && found[0].label == "Wallet::open",
                direct,
                "{vis} from {tag}: {found:?}"
            );
            if !direct {
                assert!(
                    found.iter().all(|d| d.label != "Wallet::open"),
                    "{vis} from {tag}: {found:?}"
                );
                assert!(
                    found.iter().any(|d| d.label == "<Wallet as Open>::open"),
                    "{vis} from {tag}: {found:?}"
                );
            }
        }
    }
}

#[test]
fn an_inaccessible_associated_method_does_not_remove_the_trait_candidate() {
    let source = "mod wallet {pub struct Wallet; impl Wallet {fn open(self){}}} trait Open {fn open(self);} impl Open for wallet::Wallet {fn open(self){}} fn run(w:wallet::Wallet){wallet::Wallet::open(w);}";
    let (found, complete) = lookup("src/lib.rs", source, "open(w);")
        .unwrap()
        .resolve([]);
    assert!(!complete);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].label, "<wallet::Wallet as Open>::open");
}

#[test]
fn raw_generic_bindings_match_plain_arguments_without_changing_the_label() {
    let s = "struct r#Wallet<T>(T); impl<r#T> r#Wallet<T> { fn r#open(&self) {} } fn run(w:&Wallet<u8>) { w.open(); }";
    let (found, complete) = lookup("src/lib.rs", s, "open();").unwrap().resolve([]);
    assert!(complete);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].label, "r#Wallet::r#open");
}

#[test]
fn canonically_equivalent_receivers_follow_the_nearest_binding() {
    for (caller, local) in [("café", "cafe\u{301}"), ("cafe\u{301}", "café")] {
        for (attr, expected) in [
            ("", Some("Envelope::open")),
            ("#[cfg(any())]", Some("Wallet::open")),
            ("#[cfg(unix)]", None),
        ] {
            let source = format!(
                "struct Wallet; struct Envelope; impl Wallet {{fn open(self){{}}}} impl Envelope {{fn open(self){{}}}} fn review({caller}:Wallet){{ {attr} let r#{local}:Envelope=Envelope; {caller}.open(); }}"
            );
            let (found, complete) = lookup("src/lib.rs", &source, "open();")
                .unwrap()
                .resolve([]);
            if let Some(label) = expected {
                assert!(complete, "{caller} {attr}");
                assert_eq!(found.len(), 1);
                assert_eq!(found[0].label, label);
            } else {
                assert!(!complete);
                assert_eq!(found.len(), 2);
            }
        }
    }
}

#[test]
fn nfc_names_match_through_import_paths_generics_and_visibility_without_moving_source() {
    let source = "mod café {pub mod definitions {pub struct État<T>(T); impl<E\u{301}> État<É> {pub(in crate::cafe\u{301}) fn r#cre\u{301}er(&self){}}}\nuse crate::cafe\u{301}::definitions::E\u{301}tat as Aliás; fn use_it(w:&Alia\u{301}s<u8>){w.créer();}}";
    let (found, complete) = lookup("src/lib.rs", source, "créer();")
        .unwrap()
        .resolve([]);
    assert!(complete);
    assert_eq!(found.len(), 1);
    let def = &found[0];
    assert_eq!(def.label, "café::definitions::État::r#cre\u{301}er");
    assert_eq!(def.line, 1);
    assert_eq!(def.column as usize, source.find("r#cre").unwrap());
    assert!(def.signature.contains("r#cre\u{301}er"));
}

#[test]
fn statement_macros_with_caller_names_can_shadow_a_receiver() {
    let prefix = r#"struct Wallet; struct Envelope;
impl Wallet {fn open(self){}} impl Envelope {fn open(self){}}
macro_rules! bind {
    ($name:ident) => {let $name:Envelope=Envelope;};
    (([{$name:ident}])) => {bind!($name);};
    ($ignored:literal) => {};
}
mod qualified {pub(crate) use bind;}
macro_rules! expression {($ignored:ident) => {()};}"#;
    for (stmt, exact) in [
        ("bind!(w);", false),
        ("bind![r#w];", false),
        ("bind!{w}", false),
        ("qualified::bind!(([{w}]));", false),
        ("#[cfg(unix)] bind!(w);", false),
        ("#[cfg_attr(unix, cfg(any()))] bind!(w);", false),
        ("#[cfg_attr(all(), cfg(any()))] bind!(w);", true),
        ("#[cfg(any())] bind!(w);", true),
        ("bind!(other);", false),
        ("bind!(\"w\" /* w */);", false),
        ("{ bind!(w); }", true),
        ("let _ignored = expression!(w);", true),
        ("bind!(w); let w:crate::Wallet=crate::Wallet;", true),
        ("bind!(w); #[cfg(unix)] let w:Wallet=Wallet;", false),
    ] {
        let s = format!("{prefix} fn check(w:Wallet) {{ {stmt} w.open(); }}");
        let (found, complete) = lookup("src/lib.rs", &s, "open();").unwrap().resolve([]);
        assert_eq!(complete, exact, "{stmt}: {found:?}");
        if exact {
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].label, "Wallet::open");
        }
    }
}

#[test]
fn qualified_calls_resolve_path_segments_across_comments_and_whitespace() {
    for call in [
        "self :: nested :: run();",
        "self:: /* explanation :: other */ nested /* more */ ::run();",
        "crate::nested:: // next segment\n run();",
    ] {
        let source = format!("mod nested {{pub fn run(){{}}}} fn probe(){{{call}}}");
        let target = precise_target(&source, "run();").expect(call);
        assert_eq!(target.label, "nested::run");
        assert_eq!(target.column as usize, source.find("run()").unwrap());
    }
}

#[test]
fn qualified_call_paths_use_the_segments_of_imports_and_type_aliases() {
    for bindings in [
        "use crate:: /* source */ nested::A as Client;",
        "use crate:: /* source */ nested::{A as Client};",
        "type Client = crate:: /* source */ nested::A;",
    ] {
        let source = format!(
            "mod nested {{pub struct A; impl A {{pub fn create(){{}}}}}} {bindings} fn run(){{Client :: create();}}"
        );
        let target = precise_target(&source, "create();").expect(bindings);
        assert_eq!(target.label, "nested::A::create");
    }
}

#[test]
fn an_unexpanded_statement_macro_can_introduce_a_receiver_absent_from_its_input() {
    for (body, expected) in [
        ("install!();", None),
        ("install!(other);", None),
        (
            "install!(); let reader:crate::B=crate::B;",
            Some("B::inspect"),
        ),
        ("#[cfg(any())] install!();", Some("A::inspect")),
        ("{ install!(); }", Some("A::inspect")),
    ] {
        let source = format!(
            "use bindings::install; struct A; struct B; impl A{{fn inspect(self){{}}}} impl B{{fn inspect(self){{}}}}
             fn run(){{let reader:crate::A=crate::A; {body} reader.inspect();}}"
        );
        let target = precise_target(&source, "inspect();");
        assert_eq!(
            target.as_ref().map(|d| d.label.as_str()),
            expected,
            "{body}"
        );
    }
}

#[test]
fn a_macro_bound_callable_cannot_borrow_the_outer_functions_docs() {
    let source = "fn call() {} macro_rules! bind {($f:ident) => {let $f:fn() = || {};};} fn run() {bind!(r#call); call();}";
    assert!(lookup("src/lib.rs", source, "call();").is_none());
    let source = source.replace("bind!(r#call); call();", "call(); bind!(r#call);");
    assert!(lookup("src/lib.rs", &source, "call();").is_none());
    let source = source.replace("call(); bind!", "call(); #[cfg(any())] bind!");
    let (found, complete) = lookup("src/lib.rs", &source, "call();")
        .unwrap()
        .resolve([]);
    assert!(complete);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].label, "call");
}

#[test]
fn block_items_and_imports_shadow_a_receiver_throughout_the_block() {
    let declarations = "struct A; #[derive(Clone, Copy)] pub struct B; impl A {fn check(self) {}} impl B {fn check(self) {}} mod values {pub use crate::B as client;}";
    for (item, expected) in [
        ("const r#client: B = B;", Some("B::check")),
        ("static r#client:B=B;", Some("B::check")),
        (r#"unsafe extern "Rust" {static client:B;}"#, None),
        ("use crate::B as r#client;", None),
        ("use crate::{B as client};", None),
        ("use values::*;", None),
        ("struct client; impl client {fn check(self) {}}", None),
        ("#[cfg(feature=\"inner\")] const client: B = B;", None),
        ("#[cfg(any())] const client: B = B;", Some("A::check")),
        ("#[cfg(any())] use values::*;", Some("A::check")),
        ("use crate::B as unrelated;", Some("A::check")),
        ("struct client {x:u8}", Some("A::check")),
        ("{ use values::*; }", Some("A::check")),
    ] {
        for body in [
            format!("{item} r#client.check();"),
            format!("r#client.check(); {item}"),
        ] {
            let source = format!("{declarations} fn probe(client:A) {{unsafe {{ {body} }}}}");
            let (found, precise) = lookup("src/lib.rs", &source, "check();")
                .unwrap()
                .resolve([]);
            assert_eq!(precise, expected.is_some(), "{body}: {found:?}");
            if let Some(label) = expected {
                assert_eq!(found.len(), 1, "{body}: {found:?}");
                assert_eq!(found[0].label, label, "{body}");
            }
        }
    }
    let source = format!(
        "{declarations} mod funcs {{pub fn client(){{}}}} fn probe() {{ use funcs::*; let client:crate::A=A; client.check(); }}"
    );
    let (found, precise) = lookup("src/lib.rs", &source, "check();")
        .unwrap()
        .resolve([]);
    assert!(precise && found.len() == 1 && found[0].label == "A::check");
}

#[test]
fn a_block_constructor_shadows_an_outer_free_function_in_the_value_namespace() {
    for (item, shadows) in [
        ("struct r#make(u8);", true),
        (
            "struct make; impl std::ops::Deref for make {type Target=fn(u8)->u8; fn deref(&self)->&Self::Target { &(identity as fn(u8)->u8) }} fn identity(x:u8)->u8{x}",
            true,
        ),
        (r#"unsafe extern "Rust" {fn make(x:u8)->u8;}"#, true),
        ("#[cfg(feature=\"inner\")] struct make(u8);", true),
        ("#[cfg(any())] struct make(u8);", false),
        ("struct make {x:u8}", false),
        ("{struct make(u8);}", false),
    ] {
        for body in [format!("{item} r#make(4);"), format!("r#make(4); {item}")] {
            let source = format!("fn make(x:u8)->u8{{x+1}} fn run() {{unsafe {{{body}}}}}");
            let (found, complete) = lookup("src/lib.rs", &source, "r#make(4)")
                .map(|q| q.resolve([]))
                .unwrap_or_default();
            assert_eq!(
                complete && found.len() == 1 && found[0].label == "make",
                !shadows,
                "{body}: {found:?}"
            );
        }
    }
}

#[test]
fn nested_functions_see_enclosing_block_items_on_either_side() {
    for (item, expected) in [
        ("const r#target:fn(u8) = other;", None),
        ("static target:fn(u8) = other;", None),
        ("struct target(u8);", None),
        (r#"unsafe extern "Rust" {fn target(n:u8);}"#, None),
        ("use crate::other as r#target;", Some("other")),
        ("#[cfg(any())] const target:fn(u8) = other;", Some("target")),
        (
            "#[cfg(feature=\"inner\")] const target:fn(u8) = other;",
            None,
        ),
        ("{ const target:fn(u8) = other; }", Some("target")),
    ] {
        let inner = "fn nested(){ unsafe {r#target(7);} }";
        for body in [format!("{item} {inner}"), format!("{inner} {item}")] {
            let source = format!("fn target(_:u8){{}} fn other(_:u8){{}} fn outer(){{{body}}}");
            let (found, complete) = lookup("src/lib.rs", &source, "r#target(7)")
                .map(|q| q.resolve([]))
                .unwrap_or_default();
            if let Some(label) = expected {
                assert!(
                    complete && found.len() == 1 && found[0].label == label,
                    "{body}: {found:?}"
                );
            } else {
                assert!(
                    !(complete && found.len() == 1 && found[0].label == "target"),
                    "{body}: {found:?}"
                );
            }
        }
    }
    let source = "fn other(_:u8){} fn outer(){const target:fn(u8)=other; mod nested {use crate::other as target; fn run(){target(7);}}}";
    let (found, complete) = lookup("src/lib.rs", source, "target(7)")
        .unwrap()
        .resolve([]);
    assert!(complete && found.len() == 1 && found[0].label == "other");
    let source = "struct B; impl B{fn inspect(self){}} fn outer(){fn inner(){reader.inspect();} const r#reader:B=B;}";
    let (found, complete) = lookup("src/lib.rs", source, "inspect();")
        .unwrap()
        .resolve([]);
    assert!(complete && found.len() == 1 && found[0].label == "B::inspect");
    // Rust rejects both captures. A partial review must not supply their types to the nested call.
    for outer in ["fn outer(reader:A){", "fn outer(){let reader:A=A;"] {
        let source = format!(
            "struct A; impl A{{fn inspect(self){{}}}} {outer} fn inner(){{reader.inspect();}} }}"
        );
        let (found, complete) = lookup("src/lib.rs", &source, "inspect();")
            .unwrap()
            .resolve([]);
        assert!(!complete, "{outer}: {found:?}");
    }
}

#[test]
fn a_fixed_macro_import_can_shadow_an_outer_receiver_before_or_after_the_call() {
    let prefix = "struct A; struct B; impl A{fn inspect(self){}} impl B{fn inspect(self){}} macro_rules! install {()=>{use crate::B as reader;};}";
    for (body, expected) in [
        ("install!(); reader.inspect();", None),
        ("reader.inspect(); install!();", None),
        (
            "#[cfg(any())] install!(); reader.inspect();",
            Some("A::inspect"),
        ),
        ("{install!();} reader.inspect();", Some("A::inspect")),
        (
            "install!(); {let reader:crate::B=B; reader.inspect();}",
            Some("B::inspect"),
        ),
    ] {
        let source = format!("{prefix} fn outer(reader:A) {{{{ {body} }}}}");
        let target = precise_target(&source, "inspect();");
        assert_eq!(
            target.as_ref().map(|d| d.label.as_str()),
            expected,
            "{body}"
        );
    }
}

#[test]
fn a_following_statement_macro_can_supply_a_block_wide_value() {
    let declarations = "struct A; struct B; impl A{fn inspect(self){}} impl B{fn inspect(self){}} macro_rules! import {($n:ident)=>{use crate::B as $n;};}";
    for (tail, precise) in [
        ("import!(r#reader);", false),
        ("#[cfg(feature=\"inner\")] import!(reader);", false),
        ("#[cfg(any())] import!(reader);", true),
        ("{import!(reader);}", true),
        ("import!(other);", false),
    ] {
        let source =
            format!("{declarations} fn outer(reader:A) {{{{ reader.inspect(); {tail} }}}}");
        let (found, complete) = lookup("src/lib.rs", &source, "inspect();")
            .unwrap()
            .resolve([]);
        assert_eq!(complete, precise, "{tail}: {found:?}");
        if precise {
            assert!(found.len() == 1 && found[0].label == "A::inspect");
        }
    }
    for body in [
        "fn nested(){target();} provide!(r#target);",
        "provide!(target); fn nested(){r#target();}",
        "target(); provide!(target);",
    ] {
        let source = format!(
            "fn target(){{}} macro_rules! provide {{($n:ident)=>{{const $n:fn()=||{{}};}};}} fn outer(){{{body}}}"
        );
        let (found, complete) = lookup("src/lib.rs", &source, "target();")
            .map(|q| q.resolve([]))
            .unwrap_or_default();
        assert!(
            !(complete && found.len() == 1 && found[0].label == "target"),
            "{body}: {found:?}"
        );
    }
}

fn precise_target(source: &str, marker: &str) -> Option<analysis::tech::SymbolDefinition> {
    let (mut found, complete) = lookup("src/lib.rs", source, marker)?.resolve([]);
    if complete && found.len() == 1 {
        found.pop()
    } else {
        None
    }
}

#[path = "fixtures/inner_function_cfg.rs"]
mod inner_function_cfg;

#[test]
fn inner_function_cfg_selects_the_compiled_binding() {
    let source = include_str!("fixtures/inner_function_cfg.rs");
    let conditional = if cfg!(debug_assertions) { 1 } else { 2 };
    assert_eq!(inner_function_cfg::selections(), [2, 2, 1, conditional, 2]);
    for (marker, declaration) in [
        ("removed()", None),
        ("enabled()", Some("fn enabled")),
        ("conditional()", None),
        ("alternative()", Some("fn alternative")),
    ] {
        let expected = declaration
            .map(|name| source[..source.rfind(name).unwrap()].lines().count() as u32 + 1);
        assert_eq!(
            precise_target(source, marker).map(|d| d.line),
            expected,
            "{marker}"
        );
    }
}

#[test]
fn inner_cfg_applies_only_to_the_owning_item() {
    for (source, expected_line) in [
        (
            "struct T; impl T { fn pick(self) { #![cfg(any())] } }\nimpl T { fn pick(self) {} } fn probe(t:T){t.pick();}",
            2,
        ),
        (
            "struct T; impl T { #![cfg(any())] fn pick() {} }\nimpl T { fn pick() {} } fn probe(){T::pick();}",
            2,
        ),
        (
            "mod other { pub fn pick() {} } mod api { #![cfg(any())] pub fn pick() {} }\nuse self::other as api; fn probe(){api::pick();}",
            1,
        ),
        (
            "fn pick() {}\nfn probe(){unsafe extern \"C\" { #![cfg(any())] fn pick(); } pick();}",
            1,
        ),
        (
            "fn pick() {}\nfn probe(){fn pick(){ #![cfg(any())] } pick();}",
            1,
        ),
        (
            "fn pick(){ { #![cfg(any())] return; } }\nfn probe(){pick();}",
            1,
        ),
    ] {
        assert_eq!(
            precise_target(source, "pick();}").map(|d| d.line),
            Some(expected_line),
            "{source}"
        );
    }
}

#[test]
fn test_attribute_changes_which_function_shadows_a_glob() {
    for (attr, exact) in [
        ("test", false),
        ("std::prelude::v1::test", false),
        ("cfg_attr(all(), std::prelude::v1::test)", false),
        ("suite", false),
        ("cfg_attr(all(), test)", false),
        ("cfg_attr(feature=\"suite\", test)", false),
        ("cfg_attr(any(), test)", true),
    ] {
        let source = format!(
            "mod fallback {{pub fn work() {{}}}} use fallback::*; use std::prelude::v1::test as suite;\n#[{attr}] fn work() {{}}\nfn run() {{work();}}"
        );
        assert_eq!(
            precise_target(&source, "work();").map(|d| d.line),
            exact.then_some(2),
            "{attr}"
        );
    }
}

#[test]
fn opaque_test_attributes_cannot_prove_a_call_with_a_prelude_fallback() {
    for attr in ["std::prelude::v1::test", "suite", "cfg_attr(all(), suite)"] {
        let source = format!(
            "use std::prelude::v1::test as suite;\n#[{attr}] fn drop() {{ helper(); }}\nfn helper() {{}}\n#[cfg(not(test))] fn run() {{ drop(42); }}"
        );
        let (found, complete) = lookup("src/lib.rs", &source, "drop(42)")
            .unwrap()
            .resolve([]);
        assert!(!complete || found.is_empty(), "{attr}: {found:?}");
        assert_eq!(precise_target(&source, "drop() {").unwrap().line, 2);
        let (helpers, complete) = lookup("src/lib.rs", &source, "helper();")
            .unwrap()
            .resolve([]);
        assert!(!complete, "{attr}: {helpers:?}");
        assert_eq!(helpers.len(), 1);
        assert_eq!(helpers[0].line, 3);
        let source = format!("{source}\n#[cfg(test)] fn verify() {{ drop(); }}");
        let (found, _) = lookup("src/lib.rs", &source, "drop();")
            .unwrap()
            .resolve([]);
        assert!(found.iter().any(|d| d.line == 2), "{attr}: {found:?}");
    }
    let source = r#"mod fallback {pub fn pick(_: u8) {}}
mod api {pub use crate::fallback::*; #[std::prelude::v1::test] pub fn pick() {}}
#[cfg(not(test))] fn run() {crate::api::pick(42);}"#;
    assert_ne!(precise_target(source, "pick(42)").map(|d| d.line), Some(2));

    let source = "#[cfg_attr(any(), suite)] fn drop(_: u8) {} fn run(){crate::drop(42);}";
    assert_eq!(precise_target(source, "drop(42)").unwrap().line, 1);
}

#[test]
fn attributed_block_items_can_supply_a_callable_absent_from_their_input() {
    for (body, exact) in [
        ("#[emit_pick] struct Fixture; pick();", false),
        ("pick(); #[macros::emit_pick] fn fixture() {}", false),
        ("#[derive(EmitPick)] struct Fixture; pick();", false),
        (
            "#[cfg_attr(unix, emit_pick)] struct Fixture; pick();",
            false,
        ),
        (
            "#[cfg_attr(any(), emit_pick)] struct Fixture; pick();",
            true,
        ),
        ("#[emit_pick] #[cfg(any())] struct Fixture; pick();", true),
        ("#[allow(dead_code)] struct Fixture; pick();", true),
        (
            "#[cfg_attr(unix, cfg(any()), emit_pick)] struct Fixture; pick();",
            true,
        ),
        (
            "#[cfg_attr(all(), macros::emit_pick)] struct Fixture; pick();",
            false,
        ),
        ("#[cfg(unix)] struct Fixture; pick();", true),
        ("{ #[emit_pick] struct Fixture; } pick();", true),
        ("#[emit_pick] struct Fixture; crate::pick();", true),
    ] {
        let source = format!("fn pick() {{}}\nfn run() {{ {body} }}");
        assert_eq!(
            precise_target(&source, "pick();").map(|d| d.line),
            exact.then_some(1),
            "{body}"
        );
    }
}

#[test]
fn self_in_a_nested_trait_default_method_uses_the_traits_implementor() {
    let source = r#"struct Outer;
impl Outer {
    fn pick() -> u8 { 1 }
    fn probe() -> u8 {
        trait Local {
            fn pick() -> u8;
            fn go() -> u8 { Self::pick() } // trait
        }
        impl Local for () { fn pick() -> u8 { 2 } }
        <() as Local>::go()
    }
    fn own() -> u8 { Self::pick() } // inherent
}"#;
    assert!(precise_target(source, "pick() } // trait").is_none());
    assert_eq!(
        precise_target(source, "pick() } // inherent")
            .unwrap()
            .label,
        "Outer::pick"
    );
}

#[test]
fn statement_macros_can_supply_a_fixed_block_item_name() {
    let prefix = "fn select()->u8{1}\nmacro_rules! install {($($arg:tt)*)=>{fn select()->u8{2}};}";
    for (body, exact) in [
        ("install!(); select()", false),
        ("install!(other); select()", false),
        ("let n=select(); install!(); n", false),
        ("fn inner()->u8{select()} install!{} inner()", false),
        ("#[cfg(any())] install!(); select()", true),
        ("{install!();} select()", true),
        ("let _=stringify!(select); select()", true),
        ("install!(); crate::select()", true),
    ] {
        let source = format!("{prefix} fn probe()->u8{{ {body} }}");
        let target = precise_target(&source, "select()");
        assert_eq!(
            target.is_some_and(|d| d.line == 1 && d.label == "select"),
            exact,
            "{body}"
        );
    }
}

#[test]
fn match_guard_bindings_apply_to_later_conditions_and_the_arm_value() {
    let source = r#"fn select()->u8{1}
fn probe(v:Option<fn()->u8>)->u8 {
    match () {
        () if select() == 0 && let Some(select) = v && select() == 2 => select(), // chained
        _ if let Some(select) = v.or_else(|| { select(); None }) => select(), // single
        _ => select(), // fallback
    }
}"#;
    for (marker, exact) in [
        ("select() == 0", true),
        ("select() == 2", false),
        ("select(), // chained", false),
        ("select(); None", true),
        ("select(), // single", false),
        ("select(), // fallback", true),
    ] {
        let target = precise_target(source, marker);
        assert_eq!(
            target.is_some_and(|d| d.line == 1 && d.label == "select"),
            exact,
            "{marker}"
        );
    }
}

#[test]
fn a_statement_macro_can_shadow_a_receiver_type_or_associated_qualifier() {
    let declarations = "
        struct A; struct B;
        impl A {fn check(self){} fn make(){}} impl B {fn check(self){} fn make(){}}
        macro_rules! provide {
            ($($arg:literal)?)=>{type A=crate::B;};
            ($n:ident)=>{type $n=crate::B;};
        }";
    for (body, marker, exact) in [
        (
            "let value:A=B; value.check(); provide!(r#A);",
            "check();",
            false,
        ),
        (
            "provide!(A); let value:A=B; value.check();",
            "check();",
            false,
        ),
        (
            "type Other=A; let value:Other=B; value.check(); provide!(A);",
            "check();",
            false,
        ),
        ("A::make(); provide!(A);", "make();", false),
        ("A::make(); provide!();", "make();", false),
        ("provide!(); A::make();", "make();", false),
        ("provide!(42); A::make();", "make();", false),
        (
            "let value:A=B; value.check(); provide!();",
            "check();",
            false,
        ),
        (
            "provide!(); let value:A=B; value.check();",
            "check();",
            false,
        ),
        ("fn inner(){A::make();} provide!(A);", "make();", false),
        (
            "A::make(); #[cfg(feature=\"alias\")] provide!(A);",
            "make();",
            false,
        ),
        ("crate::A::make(); provide!(A);", "make();", true),
        ("A::make(); #[cfg(any())] provide!(A);", "make();", true),
        ("{provide!();} A::make();", "make();", true),
        ("provide!(); input.check();", "check();", false),
        (
            "let value:A=A; value.check(); {provide!(A);}",
            "check();",
            true,
        ),
        (
            "let value:crate::A=A; value.check(); provide!(A);",
            "check();",
            true,
        ),
    ] {
        let source = format!("{declarations} fn probe(input:A){{{body}}}");
        let target = precise_target(&source, marker);
        assert_eq!(target.is_some(), exact, "{body}: {target:?}");
        if let Some(target) = target {
            assert!(target.label.starts_with("A::"), "{body}: {target:?}");
        }
    }
    let source = "mod normal{pub struct A; impl A{pub fn make(){}}} mod other{pub struct A; impl A{pub fn make(){}}} macro_rules! shadow{($n:ident)=>{use crate::other as $n;};} fn probe(){normal::A::make(); shadow!(normal);}";
    assert!(precise_target(source, "make();").is_none());
}

#[test]
fn a_function_local_module_does_not_share_the_crate_modules_identity() {
    let source="mod inner{pub fn go(){} pub struct A; impl A{fn hidden(){} pub fn visible(){}}}
fn outer(){mod inner{pub fn go(){} pub fn local(){go();} pub fn rooted(){crate::inner::go();} pub fn above(){super::inner::go();} pub fn public(){crate::inner::A::visible();}}}";
    assert!(precise_target(source, "go();} pub fn rooted").is_none_or(|d| d.line != 1));
    for (marker, label) in [
        ("go();} pub fn above", "inner::go"),
        ("go();} pub fn public", "inner::go"),
        ("visible();", "inner::A::visible"),
    ] {
        let target = precise_target(source, marker).expect(marker);
        assert_eq!((target.line, target.label.as_str()), (1, label));
    }
    let private = source.replace("::visible();", "::hidden();");
    assert!(precise_target(&private, "hidden();").is_none());
}

#[test]
fn grouped_self_imports_bind_the_prefixed_module_in_the_type_namespace() {
    let declarations =
        "mod inner{pub fn go(){}} mod outer{pub mod inner{pub fn go(){}}} fn pick(){}";
    for import in [
        "use crate::outer::inner::{self,go};",
        "use crate::{outer::{inner::{self as r#inner}}};",
        "use crate::outer::inner::{self as inner};",
    ] {
        let source = format!("{declarations} fn probe(){{{import} inner::go();}}");
        assert_eq!(
            precise_target(&source, "go();").expect(import).label,
            "outer::inner::go"
        );
    }
    for import in [
        "use unknown::inner::{self};",
        "use crate::outer /* f */ :: inner :: {self};",
    ] {
        let source = format!("{declarations} fn probe(){{{import} inner::go();}}");
        assert!(
            precise_target(&source, "go();").is_none_or(|d| d.label == "outer::inner::go"),
            "{import}"
        );
    }
    for (gate, outer_visible) in [("any()", true), ("feature=\"maybe\"", false)] {
        let source = format!(
            "{declarations} fn probe(){{#[cfg({gate})] use crate::outer::inner::{{self}}; inner::go();}}"
        );
        let target = precise_target(&source, "go();").map(|d| d.label);
        assert_eq!(
            target.as_deref(),
            outer_visible.then_some("inner::go"),
            "{gate}"
        );
    }
    let source =
        format!("{declarations} fn probe(){{use crate::outer::inner::{{self as pick}}; pick();}}");
    assert_eq!(precise_target(&source, "pick();").unwrap().label, "pick");
}

#[test]
fn extern_crate_bindings_select_self_or_leave_an_external_crate_unresolved() {
    let declarations = "pub struct Actual; impl Actual {pub fn inspect(self){} pub fn make(){}} mod local {pub struct Actual; impl Actual {pub fn inspect(self){} pub fn make(){}}}";
    for (body, marker, expected) in [
        (
            "extern crate self as local; let value:local::Actual=Actual; value.inspect();",
            "inspect();",
            Some("Actual::inspect"),
        ),
        (
            "r#local::Actual::make(); extern crate self as local;",
            "make();",
            Some("Actual::make"),
        ),
        (
            "crate::local::Actual::make(); extern crate self as local;",
            "make();",
            Some("local::Actual::make"),
        ),
        (
            "#[cfg(any())] extern crate self as local; local::Actual::make();",
            "make();",
            Some("local::Actual::make"),
        ),
        (
            "#[cfg(feature=\"alias\")] extern crate self as local; local::Actual::make();",
            "make();",
            None,
        ),
        (
            "extern crate core as local; local::hint::spin_loop();",
            "spin_loop();",
            None,
        ),
    ] {
        let source = format!("{declarations} fn probe(){{{body}}}");
        let target = precise_target(&source, marker).map(|d| d.label);
        assert_eq!(target.as_deref(), expected, "{body}");
    }
    let source = "mod core{pub mod hint{pub fn spin_loop(){}}} fn probe(){core::hint::spin_loop(); extern crate core;}";
    assert!(precise_target(source, "spin_loop();").is_none());
}

#[test]
fn projected_generic_prefixes_do_not_resolve_to_a_homonymous_module() {
    let declarations = "pub struct Actual; impl Actual{pub fn inspect(self){} pub fn make(){}} trait Provider{type Item;} mod ProviderType{pub struct Item; impl Item{pub fn inspect(self){} pub fn make(){}}}";
    for (function, marker, expected) in [
        (
            "fn f<ProviderType:Provider<Item=Actual>>(value:ProviderType::Item){value.inspect();}",
            "inspect();",
            None,
        ),
        (
            "fn f<#[cfg(any())] ProviderType:Provider<Item=Actual>>(v:ProviderType::Item){v.inspect();}",
            "inspect();",
            Some("ProviderType::Item::inspect"),
        ),
        (
            "fn f<#[cfg(feature=\"alias\")] ProviderType:Provider<Item=Actual>>(v:ProviderType::Item){v.inspect();}",
            "inspect();",
            None,
        ),
        (
            "fn f<ProviderType:Provider<Item=Actual>>(){r#ProviderType::Item::make();}",
            "make();",
            None,
        ),
        (
            "fn f<ProviderType:Provider<Item=Actual>>(value:crate::ProviderType::Item){value.inspect();}",
            "inspect();",
            Some("ProviderType::Item::inspect"),
        ),
        (
            "fn f<ProviderType:Provider<Item=Actual>>(){crate::ProviderType::Item::make();}",
            "make();",
            Some("ProviderType::Item::make"),
        ),
        (
            "fn f<ProviderType:Provider<Item=Actual>>(){use crate::ProviderType; ProviderType::Item::make();}",
            "make();",
            Some("ProviderType::Item::make"),
        ),
        (
            "fn f<Actual>(){crate::Actual::make();}",
            "make();",
            Some("Actual::make"),
        ),
    ] {
        let source = format!("{declarations} {function}");
        let target = precise_target(&source, marker).map(|d| d.label);
        assert_eq!(target.as_deref(), expected, "{function}");
    }
}

#[test]
fn enum_value_constructors_do_not_open_inherent_functions() {
    for variant in ["New(u8)", "New", "#[cfg(feature=\"variant\")] New(u8)"] {
        let source = format!(
            "enum Task{{{variant}}} impl Task{{fn New(_:u8){{}}}} fn check(){{Task::New(7);}}"
        );
        let (found, _) = lookup("src/lib.rs", &source, "New(7)").unwrap().resolve([]);
        assert!(found.is_empty(), "{variant}: {found:?}");
    }
    for (source, marker) in [
        (
            "enum Task{#[cfg(any())] New(u8), Other} impl Task{fn New(_:u8){}} fn f(){Task::New(7);}",
            "New(7)",
        ),
        (
            "enum Task{New{n:u8}} impl Task{fn New(_:u8){}} fn f(){Task::New(7);}",
            "New(7)",
        ),
        (
            "enum Task{New(u8)} impl Task{fn New(self){}} fn f(t:Task){t.New();}",
            "New();",
        ),
    ] {
        let (found, complete) = lookup("src/lib.rs", source, marker).unwrap().resolve([]);
        assert!(complete);
        assert_eq!(found[0].label, "Task::New");
    }
    for (source, marker) in [
        (
            "enum Task{r#New(u8)} impl Task{fn New(_:u8){}} type Work=Task; fn f(){Work::New(7);}",
            "New(7)",
        ),
        (
            "enum Task{New(u8)} impl Task{fn New(_:u8)->Self{Self::New(7)}}",
            "New(7)",
        ),
    ] {
        let q = lookup("src/lib.rs", source, marker).unwrap();
        assert!(q.resolve([]).0.is_empty());
    }
    let source = "mod api; impl api::Task{fn New(_:u8){}} fn f(){api::Task::New(7);}";
    let query = lookup("src/lib.rs", source, "New(7)").unwrap();
    assert!(
        query
            .resolve([("src/api.rs", "pub enum Task{New(u8)}")])
            .0
            .is_empty()
    );
}

#[test]
fn an_uninspected_enum_owner_cannot_prove_an_associated_function() {
    let source = "macro_rules! task { () => {enum Task{New(u8)}} } task!(); impl Task {fn New(_:u8)->Self{Self::New(99)}} fn check(){Task::New(7);}";
    let q = lookup("src/lib.rs", source, "New(7)").unwrap();
    let (found, complete) = q.resolve([]);
    assert!(!complete || found.is_empty(), "{found:?}");
}

#[test]
fn conventional_cargo_targets_resolve_crate_paths_from_the_target_file() {
    let source = "fn run(){}\nmod bin{pub mod cli{pub fn run(){}}}\nfn main(){crate::run(); crate::bin::cli::run();}";
    for path in [
        "src/bin/cli.rs",
        "packages/client/src/bin/cli/main.rs",
        "examples/cli.rs",
        "packages/client/examples/main.rs",
        "packages/client/tests/cli/main.rs",
        "benches/cli.rs",
    ] {
        for (marker, line) in [("run(); crate", 1), ("run();}", 2)] {
            let manifest = if path.starts_with("packages/client/") {
                "packages/client/Cargo.toml"
            } else {
                "Cargo.toml"
            };
            let (found, complete) = lookup(path, source, marker)
                .unwrap()
                .resolve([(manifest, PACKAGE)]);
            assert!(complete, "{path}");
            assert_eq!(
                found.iter().map(|d| d.line).collect::<Vec<_>>(),
                [line],
                "{path} {marker}"
            );
        }
    }
    let q = lookup(
        "src/bin/cli.rs",
        "mod worker; fn main(){crate::worker::run();}",
        "run();",
    )
    .unwrap();
    let (found, complete) = q.resolve([
        ("Cargo.toml", PACKAGE),
        ("src/bin/worker.rs", "pub fn run(){}"),
        ("src/lib.rs", "mod worker{pub fn run(){}}"),
    ]);
    assert!(complete);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].path, "src/bin/worker.rs");
}

#[test]
fn rooted_same_file_targets_require_a_declared_module_origin() {
    let path = "src/conventional.rs";
    let source = "pub fn visit(){} fn entry(){crate::conventional::visit();} fn local(){visit();}";
    let query = lookup(path, source, "visit();} fn local").unwrap();
    let (found, complete) = query.resolve([(
        "src/lib.rs",
        "#[path=\"conventional.rs\"] mod actual; mod conventional{pub fn visit(){}}",
    )]);
    assert!(complete);
    assert_eq!(found[0].path, "src/lib.rs");
    let (found, complete) =
        query.resolve([("src/lib.rs", "#[cfg(feature=\"on\")] mod conventional;")]);
    assert!(!complete || found.is_empty());
    let (found, complete) = query.resolve([("src/lib.rs", "mod conventional;")]);
    assert!(complete);
    assert_eq!(found[0].path, path);
    let (found, complete) = lookup(path, source, "visit();}").unwrap().resolve([]);
    assert!(complete);
    assert_eq!(found[0].line, 1);
}

const PACKAGE: &str = "[package]\nname='sample'\nversion='1.0.0'\nedition='2024'\n";

const IMPORT_COLLISION: &str = "mod pick { pub fn pick() {} }
mod inner {
    mod r#pick { pub fn pick() {} }
    use pick::pick;
    pub fn run() { pick(); }
}";

#[test]
fn bare_use_resolves_from_the_compiling_targets_edition() {
    let source = IMPORT_COLLISION;
    let q = lookup("app/src/lib.rs", source, "pick();").unwrap();
    let package = "[package]\nname='app'\nversion='1.0.0'\n";
    for (field, workspace_edition, target, expected) in [
        ("", "2018", "", Some(1)),
        ("edition='2015'", "2018", "", Some(1)),
        ("edition='2018'", "2015", "", Some(3)),
        ("edition.workspace=true", "2015", "", Some(1)),
        ("edition.workspace=true", "2024", "", Some(3)),
        ("edition.workspace=true", "unknown", "", None),
        ("edition='2015'", "2015", "[lib]\nedition='2018'", Some(3)),
        ("edition='2021'", "2018", "[lib]\nedition='2015'", Some(1)),
        (
            "edition='2018'",
            "2018",
            "[[bin]]\nname='shared'\npath='src/lib.rs'\nedition='2015'",
            None,
        ),
    ] {
        let manifest = format!("{package}{field}\n{target}");
        let workspace = format!(
            "[workspace]\nmembers=['app']\n[workspace.package]\nedition='{workspace_edition}'"
        );
        let (hits, complete) = q.resolve([
            ("app/Cargo.toml", manifest.as_str()),
            ("Cargo.toml", workspace.as_str()),
        ]);
        assert_eq!(
            complete.then(|| hits[0].line),
            expected,
            "{manifest}: {hits:?}"
        );
    }
}

#[test]
fn import_origins_preserve_explicit_anchors_and_do_not_guess_missing_names() {
    let check = |source: &str, legacy, modern| {
        let q = lookup("src/lib.rs", source, "pick();").unwrap();
        for (edition, expected) in [("2015", legacy), ("2018", modern)] {
            let manifest = PACKAGE.replace("2024", edition);
            let (hits, complete) = q.resolve([("Cargo.toml", manifest.as_str())]);
            assert_eq!(
                complete.then(|| hits[0].line),
                expected,
                "{edition}: {source}"
            );
        }
    };
    for (import, legacy, modern) in [
        ("use self::r#pick::pick;", Some(3), Some(3)),
        ("use super::pick::pick;", Some(1), Some(1)),
        ("use crate::pick::pick;", Some(1), Some(1)),
        ("use ::{r#pick::pick};", Some(1), None),
        ("use ::pick::pick;", Some(1), None),
        ("use :: pick::pick;", Some(1), None),
        ("use :: /* comment */ pick::pick;", Some(1), None),
        ("use :: /* comment */ r#pick::{pick};", Some(1), None),
        ("use r#pick::{pick};", Some(1), Some(3)),
    ] {
        let source = IMPORT_COLLISION.replace("use pick::pick;", import);
        check(&source, legacy, modern);
    }
    for (remove, legacy, modern) in [
        ("mod pick { pub fn pick() {} }", None, Some(3)),
        ("mod r#pick { pub fn pick() {} }", Some(1), None),
    ] {
        let source = IMPORT_COLLISION.replace(remove, "");
        check(&source, legacy, modern);
    }
}

#[test]
fn shared_source_requires_agreement_from_each_compiling_target() {
    let source = "pub fn check()->u32{crate::run()}";
    let query = lookup("src/common.rs", source, "run()").unwrap();
    let lib = "mod common; pub fn run()->u32{1}";
    for main in [
        "mod common; mod imp{pub fn from_bin()->u32{2}} use imp::from_bin as run;",
        "mod common; pub fn run()->u32{2}",
    ] {
        let (found, complete) = query.resolve([
            ("Cargo.toml", PACKAGE),
            ("src/lib.rs", lib),
            ("src/main.rs", main),
        ]);
        assert!(!complete || found.len() != 1, "{found:?}");
    }
    let (found, complete) = query.resolve([
        ("Cargo.toml", PACKAGE),
        ("src/lib.rs", lib),
        ("src/main.rs", "fn main(){}"),
    ]);
    assert!(complete);
    assert_eq!(found[0].path, "src/lib.rs");
    let query = lookup(
        "src/common.rs",
        "pub fn check(){crate::api::run();}",
        "run();",
    )
    .unwrap();
    let (found, complete) = query.resolve([
        ("Cargo.toml", PACKAGE),
        ("src/lib.rs", "mod common; mod api;"),
        ("src/main.rs", "mod common; mod api;"),
        ("src/api.rs", "pub fn run(){}"),
    ]);
    assert!(complete);
    assert_eq!(found[0].path, "src/api.rs");
}

#[test]
fn macro_attachments_in_another_target_prevent_a_direct_jump() {
    let query = lookup(
        "src/shared.rs",
        "pub fn shared()->u8{crate::target()}",
        "target()",
    )
    .unwrap();
    let lib = "mod shared; fn target()->u8{1}";
    for (binary, exact) in [
        ("macro_rules! mount{()=>{mod shared;}} mount!();", false),
        ("mod shared{include!(\"shared.rs\");}", false),
        ("macro_rules! mount{()=>{mod shared;}}", true),
        ("#[cfg(any())] mod shared{include!(\"shared.rs\");}", true),
        ("#[cfg(any())] mount!();", true),
    ] {
        let main = format!("{binary} fn target()->u8{{2}} fn main(){{}}");
        let (found, complete) = query.resolve([("src/lib.rs", lib), ("src/main.rs", &main)]);
        assert_eq!(complete, exact, "{binary}: {found:?}");
        if exact {
            assert_eq!(found[0].path, "src/lib.rs");
        }
    }
}

#[test]
fn a_macro_can_attach_the_same_source_to_another_cargo_target() {
    let source = "pub fn result() -> u8 { crate::pick() }";
    let query = lookup("src/shared.rs", source, "pick()").unwrap();
    let lib = "mod shared; fn pick()->u8{1}";
    for (invocation, exact) in [
        ("attach!();", false),
        ("#[cfg(unix)] attach!();", false),
        ("fn inner(){attach!();}", false),
        ("fn inner(){let _ = value!();}", false),
        ("#[attach_module] struct Marker;", false),
        ("#[cfg_attr(any(), attach_module)] struct Marker;", true),
        ("#[cfg(any())] attach!();", true),
        ("#[cfg(any())] fn unused(){attach!();}", true),
        ("", true),
    ] {
        let main = format!(
            r#"macro_rules! attach {{ () => {{ #[path="shared.rs"] mod shared; }} }}
macro_rules! value {{ () => {{{{attach!(); 0}}}} }}
fn pick()->u8{{2}} {invocation} fn main(){{}}"#
        );
        let (found, complete) = query.resolve([("src/lib.rs", lib), ("src/main.rs", &main)]);
        assert_eq!(complete, exact, "{invocation}: {found:?}");
        if complete {
            assert_eq!(found[0].path, "src/lib.rs");
        }
    }
}

#[test]
fn fixed_macro_items_can_shadow_an_outer_method_receiver() {
    let defs = "struct A; impl A{fn m(self)->u8{1}} #[derive(Copy,Clone)] struct B; impl B{fn m(self)->u8{2}} macro_rules! shadow{()=>{static x:B=B;}}";
    for (body, exact) in [
        ("shadow!(); x.m()", false),
        ("let n=x.m(); shadow!(); n", false),
        ("#[cfg(any())] shadow!(); x.m()", true),
        ("{shadow!();} x.m()", true),
        (
            "macro_rules! bind{()=>{fn x(){}}} bind!(); {let x:crate::A=A; x.m()}",
            true,
        ),
    ] {
        let source = format!("{defs} fn probe(x:A)->u8{{{{{body}}}}}");
        let found = precise_target(&source, "m()");
        assert_eq!(
            found.map(|d| d.label).as_deref(),
            exact.then_some("A::m"),
            "{body}"
        );
    }
}

#[test]
fn disabled_binary_discovery_respects_a_path_module_and_nested_binary_root() {
    let manifest = format!("{PACKAGE}autobins=false");
    let worker = "pub fn run()->u32{1} pub fn check()->u32{crate::run()}";
    let root = "#[path=\"bin/worker.rs\"] pub mod worker; pub fn run()->u32{2}";
    let query = lookup("src/bin/worker.rs", worker, "run()}").unwrap();
    let (found, complete) =
        query.resolve([("Cargo.toml", manifest.as_str()), ("src/lib.rs", root)]);
    assert!(complete, "{found:?}");
    assert_eq!(
        found.iter().map(|d| d.path.as_str()).collect::<Vec<_>>(),
        ["src/lib.rs"]
    );
    let query = lookup("src/bin/cli/worker.rs", worker, "run()}").unwrap();
    let (found, complete) = query.resolve([
        ("Cargo.toml", PACKAGE),
        ("src/bin/cli/main.rs", "mod worker; fn run()->u32{3}"),
    ]);
    assert!(complete);
    assert_eq!(found[0].path, "src/bin/cli/main.rs");
}

#[test]
fn integration_helpers_use_manifest_targets_and_module_declarations() {
    let helper = "pub fn target()->u32{1} pub fn observed()->u32{crate::target()}";
    let integration = "mod common; fn target()->u32{2}";
    let query = lookup("tests/common.rs", helper, "target()}").unwrap();
    for manifest in [
        format!("{PACKAGE}autotests=false\n[[test]]\nname='integration'"),
        format!("{PACKAGE}autotests=false\n[[test]]\nname='checked'\npath='tests/integration.rs'"),
    ] {
        let (found, complete) = query.resolve([
            ("Cargo.toml", manifest.as_str()),
            ("tests/integration.rs", integration),
        ]);
        assert!(complete);
        assert_eq!(
            found.iter().map(|d| d.path.as_str()).collect::<Vec<_>>(),
            ["tests/integration.rs"]
        );
    }
    let (found, complete) = query.resolve([
        ("Cargo.toml", PACKAGE),
        ("tests/integration.rs", integration),
    ]);
    assert!(!complete || found.len() != 1, "{found:?}");
    let (found, complete) = query.resolve([("Cargo.toml", PACKAGE)]);
    assert!(complete);
    assert_eq!(found[0].path, "tests/common.rs");
}

#[test]
fn incomplete_package_target_evidence_cannot_authorize_a_jump() {
    let source = "pub fn run(){} fn inspect(){crate::run();}";
    let query = lookup("tests/case.rs", source, "run();").unwrap();
    for manifest in [
        "[",
        "[workspace]",
        "[package]\nname='sample'\nautotests='no'",
        "[package]\nname='sample'\n[[test]]\nname='t'\npath='../outside.rs'",
    ] {
        let (found, complete) = query.resolve([("Cargo.toml", manifest)]);
        assert!(!complete || found.is_empty(), "{manifest}: {found:?}");
    }
}

#[test]
fn target_precision_requires_metadata_and_accounts_for_parent_relative_attachments() {
    let source = "pub fn run()->u8{1} pub fn inspected()->u8{crate::run()}";
    let query = lookup("src/lib.rs", source, "run()}").unwrap();
    let (hits, complete) = query.0.resolve([]);
    assert!(!complete || hits.is_empty(), "{hits:?}");
    let query = lookup("src/bin/cli.rs", source, "run()}").unwrap();
    let test = "#[path=\"../src/bin/cli.rs\"] mod cli; fn run()->u8{2}";
    let (hits, complete) = query.resolve([("Cargo.toml", PACKAGE), ("tests/check.rs", test)]);
    assert!(!complete || hits.len() != 1, "{hits:?}");
}

#[test]
fn an_uninspected_alternative_target_cannot_prove_the_helpers_own_root() {
    let source = "pub fn run()->u8{1} pub fn inspected()->u8{crate::run()}";
    let query = lookup("tests/common.rs", source, "run()}").unwrap();
    let outer = "mod indirect; fn run()->u8{2}";
    let (hits, complete) = query.resolve([("Cargo.toml", PACKAGE), ("tests/check.rs", outer)]);
    assert!(!complete || hits.len() != 1, "{hits:?}");
    let (hits, complete) = query.resolve([
        ("Cargo.toml", PACKAGE),
        ("tests/check.rs", outer),
        ("tests/indirect/mod.rs", "pub fn unrelated(){}"),
    ]);
    assert!(complete);
    assert_eq!(hits[0].path, "tests/common.rs");
}

#[test]
fn relocated_modules_load_children_from_their_declared_physical_directory() {
    let source = "#[path=\"elsewhere/parent.rs\"] mod actual; fn check(){actual::child::run();}";
    let query = lookup("src/lib.rs", source, "run();").unwrap();
    let (hits, complete) = query.resolve([
        ("Cargo.toml", PACKAGE),
        ("src/elsewhere/parent.rs", "pub mod child;"),
        ("src/elsewhere/child.rs", "pub fn run(){}"),
        ("src/actual/child.rs", "pub fn run(){}"),
    ]);
    assert!(complete);
    assert_eq!(hits[0].path, "src/elsewhere/child.rs");
}

#[test]
fn conditional_path_override_can_attach_the_helper_to_another_target() {
    let source = "pub fn run()->u8{1} pub fn inspect()->u8{crate::run()}";
    let query = lookup("tests/common.rs", source, "run()}").unwrap();
    let root = r#"#[cfg_attr(feature="reuse",path="../tests/common.rs")] #[path="other.rs"] mod helper; fn run()->u8{2}"#;
    let (hits, complete) = query.resolve([
        ("Cargo.toml", PACKAGE),
        ("src/lib.rs", root),
        ("src/other.rs", "pub fn inspect()->u8{3}"),
    ]);
    assert!(!complete || hits.len() != 1, "{hits:?}");
}

#[test]
fn inline_directory_overrides_follow_physical_parents_at_each_level() {
    for root in [
        r#"#[path="alt"] mod routed {pub mod child;} fn inspect(){crate::routed::child::run();}"#,
        r#"mod enclosing {#[path="alt"] pub mod routed {pub mod child;}} fn inspect(){crate::enclosing::routed::child::run();}"#,
    ] {
        let prefix = if root.starts_with("mod enclosing") {
            "src/enclosing"
        } else {
            "src"
        };
        let actual = format!("{prefix}/alt/child.rs");
        let decoy = format!("{prefix}/routed/child.rs");
        let query = lookup("src/lib.rs", root, "run();").unwrap();
        let (hits, complete) = query.resolve([
            (actual.as_str(), "\npub fn run(){}"),
            (decoy.as_str(), "pub fn run(){}"),
        ]);
        assert!(complete, "{hits:?}");
        assert_eq!((&hits[0].path, hits[0].line), (&actual, 2));
    }
}

#[path = "fixtures/inner_module_path/mod.rs"]
mod inner_module_path;

#[test]
fn inner_module_path_selects_the_compiled_child() {
    assert_eq!(inner_module_path::selected(), 2);
    let source = include_str!("fixtures/inner_module_path/mod.rs");
    let alternate = include_str!("fixtures/inner_module_path/alternate/child.rs");
    let conventional = include_str!("fixtures/inner_module_path/api/child.rs");
    for (attribute, expected) in [
        (r#"#![path = "alternate"]"#, Some("alternate")),
        (
            r#"#![path="alternate"] #![path="second"]"#,
            Some("alternate"),
        ),
        (r#"#![cfg_attr(all(),path="alternate")]"#, Some("alternate")),
        (r#"#![cfg_attr(any(),path="alternate")]"#, Some("api")),
        (r#"#![cfg_attr(debug_assertions,path="alternate")]"#, None),
    ] {
        for outer in ["", r#"#[path="outer"]"#] {
            let root = format!(
                "{outer}{}",
                source.replace(r#"#![path = "alternate"]"#, attribute)
            );
            let (hits, complete) = lookup("src/lib.rs", &root, "pick()").unwrap().resolve([
                ("src/api/child.rs", conventional),
                ("src/alternate/child.rs", alternate),
                ("src/second/child.rs", conventional),
                ("src/outer/child.rs", conventional),
            ]);
            let target = if outer.is_empty() {
                expected
            } else {
                Some("outer")
            };
            let precise = (complete && hits.len() == 1).then(|| hits[0].path.as_str());
            let expected_path = target.map(|dir| format!("src/{dir}/child.rs"));
            assert_eq!(precise, expected_path.as_deref(), "{root}");
        }
    }
}

#[test]
fn out_of_line_inner_path_changes_the_directory_of_child_declarations() {
    for (path, outer, inner, expected) in [
        (
            "src/api.rs",
            "",
            r#"path="alternate/virtual.rs""#,
            Some("src/alternate/child.rs"),
        ),
        (
            "src/api/mod.rs",
            "",
            r#"path="alternate/virtual.rs""#,
            Some("src/alternate/child.rs"),
        ),
        (
            "src/api.rs",
            r#"#[path="api.rs"]"#,
            r#"path="alternate/virtual.rs""#,
            Some("src/child.rs"),
        ),
        (
            "src/api.rs",
            "",
            r#"cfg_attr(debug_assertions,path="alternate/virtual.rs")"#,
            None,
        ),
    ] {
        let root = format!("{outer} mod api; fn run(){{crate::api::child::pick();}}");
        for child in ["pub mod child;", r#"#[path="child.rs"] pub mod child;"#] {
            let module = format!("#![{inner}] {child}");
            let (hits, complete) = lookup("src/lib.rs", &root, "pick();").unwrap().resolve([
                (path, module.as_str()),
                ("src/api/child.rs", "pub fn pick(){}"),
                ("src/alternate/child.rs", "pub fn pick(){}"),
                ("src/child.rs", "pub fn pick(){}"),
            ]);
            let precise = (complete && hits.len() == 1).then(|| hits[0].path.as_str());
            assert_eq!(precise, expected, "{root} {path} {module}");
        }
    }
}

#[test]
fn unread_sibling_can_repeat_the_origin_in_the_same_target() {
    let source = "pub fn inspect()->u8{super::run()}";
    let query = lookup("src/common.rs", source, "run()}").unwrap();
    let root = "mod common; mod nested; pub fn run()->u8{1}";
    let mut plan = query.0.clone();
    let (hits, complete) = plan
        .resolve_round([("Cargo.toml", PACKAGE), ("src/lib.rs", root)])
        .unwrap();
    assert!(!complete, "{hits:?}");
    assert!(plan.paths.iter().any(|p| p == "src/nested.rs"));
    let (hits, complete) = query.resolve([
        ("src/lib.rs", root),
        (
            "src/nested.rs",
            r#"#[path="common.rs"] mod helper; pub fn run()->u8{2}"#,
        ),
    ]);
    assert!(!complete || hits.len() != 1, "{hits:?}");
    let (hits, complete) = query.resolve([
        ("src/lib.rs", root),
        ("src/nested.rs", "pub fn unrelated(){}"),
    ]);
    assert!(complete);
    assert_eq!(hits[0].path, "src/lib.rs");
}

#[test]
fn inherited_package_edition_preserves_explicit_and_proven_automatic_targets() {
    let lib = "pub fn run(){} fn inspect(){crate::run();}";
    let child = "pub fn go(){} fn inspect(){crate::go();}";
    let member = "[package]\nname='app'\nversion='1.0.0'\nedition.workspace=true\n[[bin]]\nname='explicit'\npath='entry.rs'";
    for (edition, automatic) in [("2015", false), ("2024", true)] {
        let workspace =
            format!("[workspace]\nmembers=['crates/*']\n[workspace.package]\nedition='{edition}'");
        let literal = member.replace("edition.workspace=true", &format!("edition='{edition}'"));
        for manifest in [member, literal.as_str()] {
            let files = [
                ("crates/app/Cargo.toml", manifest),
                ("Cargo.toml", workspace.as_str()),
                ("crates/app/entry.rs", "fn main(){}"),
            ];
            let resolve = |path, source, marker| {
                let mut query = lookup(path, source, marker).unwrap();
                let dirs = [analysis::blob::TreeEntry::Directory("crates/app".into())];
                query.0.member_paths(&files[..2], &dirs).unwrap();
                query.resolve(files)
            };
            let (hits, complete) = resolve("crates/app/src/lib.rs", lib, "run();");
            assert!(complete, "{hits:?}");
            let (hits, complete) = resolve("crates/app/src/bin/extra.rs", child, "go();");
            assert_eq!(complete && hits.len() == 1, automatic, "{hits:?}");
        }
    }
    let missing = [("crates/app/Cargo.toml", member)];
    assert!(
        lookup("crates/app/entry.rs", lib, "run();")
            .unwrap()
            .resolve(missing)
            .1
    );
    assert!(
        !lookup("crates/app/src/bin/extra.rs", child, "go();")
            .unwrap()
            .resolve(missing)
            .1
    );
}

#[test]
fn an_unrecognized_workspace_edition_cannot_create_an_automatic_target() {
    let source = "fn run(){} fn inspect(){crate::run();}";
    let query = lookup("member/src/bin/extra.rs", source, "run();").unwrap();
    let files = [
        (
            "member/Cargo.toml",
            "[package]\nname='app'\nversion='1.0.0'\nedition.workspace=true\n[[bin]]\nname='declared'\npath='entry.rs'",
        ),
        (
            "Cargo.toml",
            "[workspace]\nmembers=['member']\n[workspace.package]\nedition='unknown'",
        ),
        ("member/entry.rs", "fn main(){}"),
    ];
    let (hits, complete) = query.resolve(files);
    assert!(!complete || hits.len() != 1, "{hits:?}");
}

#[test]
fn build_scripts_share_sources_only_when_enabled_in_the_package() {
    let helper = "pub fn read()->u8{crate::value()}";
    let lib = "mod common; pub fn value()->u8{1}";
    for (setting, path, decl) in [
        (
            "",
            "build.rs",
            r#"#[path="src/common.rs"] mod helper; fn value()->u8{2}"#,
        ),
        (
            "build='tools/collect'",
            "tools/collect",
            r#"#[path="../src/common.rs"] mod helper; fn value()->u8{2}"#,
        ),
        (
            "build=false",
            "build.rs",
            r#"#[path="src/common.rs"] mod helper; fn value()->u8{2}"#,
        ),
    ] {
        let manifest = format!("{PACKAGE}{setting}");
        let (hits, complete) = lookup("src/common.rs", helper, "value()}")
            .unwrap()
            .resolve([
                ("Cargo.toml", manifest.as_str()),
                ("src/lib.rs", lib),
                (path, decl),
            ]);
        assert_eq!(
            complete && hits.len() == 1,
            setting == "build=false",
            "{hits:?}"
        );
    }
}

#[test]
fn hidden_files_and_directories_only_become_targets_when_explicit() {
    let source = "pub fn go(){} fn inspect(){crate::go();}";
    for path in [
        "tests/.hidden.rs",
        "tests/.hidden/main.rs",
        "examples/.case.rs",
        "src/bin/.cli.rs",
    ] {
        let query = lookup(path, source, "go();").unwrap();
        let (hits, complete) = query.resolve([("Cargo.toml", PACKAGE)]);
        assert!(!complete || hits.is_empty(), "{path}: {hits:?}");
        let listed = format!("{PACKAGE}[[bin]]\nname='explicit'\npath='{path}'");
        assert!(query.resolve([("Cargo.toml", listed.as_str())]).1);
    }
    assert!(
        lookup("tests/visible.rs", source, "go();")
            .unwrap()
            .resolve([])
            .1
    );
}

#[test]
fn evaluated_cfg_paths_retain_definitions_and_uncertain_choices() {
    for (condition, locations, exact) in [
        ("all()", vec!["src/alternative.rs"], true),
        ("all(all(),not(any()))", vec!["src/alternative.rs"], true),
        ("any()", vec!["src/helper.rs"], true),
        (
            "feature=\"x\"",
            vec!["src/alternative.rs", "src/helper.rs"],
            false,
        ),
    ] {
        let root = format!(
            "#[cfg_attr({condition},path=\"alternative.rs\")] mod helper; fn inspect(){{crate::helper::run();}}"
        );
        let (hits, complete) = lookup("src/lib.rs", &root, "run();").unwrap().resolve([
            ("src/alternative.rs", "\npub fn run(){}"),
            ("src/helper.rs", "pub fn run(){}"),
        ]);
        assert_eq!(
            hits.iter().map(|h| h.path.as_str()).collect::<Vec<_>>(),
            locations
        );
        assert_eq!(complete, exact);
        if condition == "all()" {
            assert_eq!(hits[0].line, 2);
        }
    }
    let root = r#"#[cfg_attr(feature="x",path="alternative.rs")] #[path="baseline.rs"] mod helper; fn inspect(){crate::helper::run();}"#;
    let (hits, complete) = lookup("src/lib.rs", root, "run();").unwrap().resolve([
        ("src/alternative.rs", "pub fn run(){}"),
        ("src/baseline.rs", "pub fn run(){}"),
    ]);
    assert!(!complete);
    assert_eq!(
        hits.iter().map(|h| h.path.as_str()).collect::<Vec<_>>(),
        ["src/alternative.rs", "src/baseline.rs"]
    );
}

#[test]
fn out_of_line_modules_in_executable_blocks_can_attach_another_target() {
    let source = "pub fn go()->u8{crate::pick()}";
    let query = lookup("src/shared.rs", source, "pick()}").unwrap();
    let lib = "pub mod shared; pub fn pick()->u8{1}";
    for second in [
        r#"fn main(){#[path="shared.rs"] mod other;}"#,
        r#"fn main(){if true {#[path="shared.rs"] mod other;}}"#,
        r#"const CHECK: () = {#[path="shared.rs"] mod other;}; fn main(){}"#,
        r#"#[path="shared.rs"] mod other; fn main(){}"#,
    ] {
        let main = format!("fn pick()->u8{{2}} {second}");
        let (hits, precise) = query.resolve([("src/lib.rs", lib), ("src/main.rs", main.as_str())]);
        assert!(!precise || hits.len() != 1, "{second}: {hits:?}");
    }
    for second in [
        r#"#[cfg(any())] fn unused(){#[path="shared.rs"] mod other;}"#,
        r#"fn main(){#[path="other.rs"] mod other;}"#,
    ] {
        let (hits, precise) = query.resolve([
            ("src/lib.rs", lib),
            ("src/main.rs", second),
            ("src/other.rs", "pub fn unrelated(){}"),
        ]);
        assert!(precise, "{second}: {hits:?}");
        assert_eq!(hits[0].path, "src/lib.rs");
    }
}

#[test]
fn ancestor_and_member_packages_must_agree_on_the_attached_source() {
    let root = format!("{PACKAGE}[workspace]\nmembers=['child','peer']");
    let docs = [
        ("Cargo.toml", root.as_str()),
        ("child/Cargo.toml", PACKAGE),
        ("child/src/lib.rs", "pub mod shared; pub mod api;"),
        ("child/src/api.rs", "pub fn pick()->u8{1}"),
        ("src/main.rs", "fn main(){}"),
        ("peer/src/main.rs", "fn main(){}"),
    ];
    let query = lookup(
        "child/src/shared.rs",
        "pub fn inspect()->u8{crate::api::pick()}",
        "pick()}",
    )
    .unwrap();
    assert!(!query.resolve(docs).1);
    let unknown = format!("{PACKAGE}workspace='../unread'");
    assert!(
        !query
            .resolve(
                docs.into_iter()
                    .chain([("peer/Cargo.toml", unknown.as_str())])
            )
            .1
    );
    for (target, child) in [
        ("src/lib.rs", "../child/src"),
        ("peer/src/lib.rs", "../../child/src"),
    ] {
        let shared = format!("#[path=\"{child}/shared.rs\"] mod shared;");
        let same_api = format!("{shared} #[path=\"{child}/api.rs\"] mod api;");
        let other_api = format!("{shared} mod api {{pub fn pick()->u8{{2}}}}");
        for (contents, exact) in [
            ("fn separate(){}", true),
            (same_api.as_str(), true),
            (other_api.as_str(), false),
        ] {
            let (hits, complete) = query.resolve(
                docs.into_iter()
                    .chain([("peer/Cargo.toml", PACKAGE), (target, contents)]),
            );
            assert_eq!(complete && hits.len() == 1, exact, "{target}: {hits:?}");
            if exact {
                assert_eq!(hits[0].path, "child/src/api.rs");
            }
        }
    }
}

#[test]
fn incomplete_workspace_keeps_the_attached_local_candidate_and_respects_exclusions() {
    let members = (0..13)
        .map(|i| format!("'peer{i}'"))
        .collect::<Vec<_>>()
        .join(",");
    let root = format!("{PACKAGE}[workspace]\nmembers=[{members}]");
    let call = "mod child; fn inspect(){crate::child::target();}";
    let target = "/// Child target.\npub fn target(){}";
    let q = lookup("src/lib.rs", call, "target();").unwrap();
    for (manifest, exact) in [
        (root, false),
        (format!("{PACKAGE}[workspace]\nexclude=[]"), true),
        (
            format!(
                "{PACKAGE}[workspace]\nexclude=['other']\n[dependencies]\nother={{path='other'}}"
            ),
            true,
        ),
    ] {
        let (found, precise) =
            q.resolve([("Cargo.toml", manifest.as_str()), ("src/child.rs", target)]);
        assert_eq!(found.len(), 1, "{manifest}: {found:?}");
        assert_eq!(found[0].documentation, "Child target.");
        assert_eq!(found[0].path, "src/child.rs");
        assert_eq!(precise, exact);
    }
}

#[test]
fn an_unread_peer_root_keeps_only_the_attached_candidate() {
    let workspace = "[workspace]\nmembers=['app','peer']";
    let origin = "app/src/worker.rs";
    let query = lookup(origin, "fn run(){crate::api::pick();}", "pick();").unwrap();
    for (root, expected) in [("mod worker; mod api;", 1), ("mod api;", 0)] {
        let (found, precise) = query.resolve([
            ("Cargo.toml", workspace),
            ("app/Cargo.toml", PACKAGE),
            ("peer/Cargo.toml", PACKAGE),
            ("app/src/lib.rs", root),
            ("app/src/api.rs", "pub fn pick(){}"),
        ]);
        assert!(!precise);
        assert_eq!(found.len(), expected, "{found:?}");
    }
}

#[test]
fn workspace_globs_skip_excluded_directories_and_keep_explicit_members() {
    let mut query = lookup(
        "src/lib.rs",
        "fn pick(){} fn run(){crate::pick();}",
        "pick();",
    )
    .unwrap();
    let dirs = ["team/skip", "team/keep"].map(|p| analysis::blob::TreeEntry::Directory(p.into()));
    for (members, expected) in [
        ("'team/*'", vec!["team/keep/Cargo.toml"]),
        (
            "'team/*','team/skip'",
            vec!["team/keep/Cargo.toml", "team/skip/Cargo.toml"],
        ),
    ] {
        let ws = format!("[workspace]\nmembers=[{members}]\nexclude=['team/skip']");
        assert_eq!(
            query
                .0
                .member_paths(&[("Cargo.toml", ws.as_str())], &dirs)
                .unwrap(),
            expected
        );
    }
}

#[test]
fn an_unread_transitive_workspace_dependency_cannot_certify_a_target() {
    let source = "pub fn inspect(){crate::pick();}";
    let query = lookup("a/src/shared.rs", source, "pick();").unwrap();
    let workspace = "[workspace]\nmembers=['a']\n[workspace.dependencies]\nb={path='b'}";
    let a =
        PACKAGE.replace("sample", "a") + "[target.'cfg(unix)'.dev-dependencies]\nb.workspace=true";
    let b = PACKAGE.replace("sample", "b");
    let with_c = format!("{b}[build-dependencies]\nc={{path='../c'}}");
    for (b, exact) in [(b.as_str(), true), (with_c.as_str(), false)] {
        let (found, complete) = query.resolve([
            ("Cargo.toml", workspace),
            ("a/Cargo.toml", &a),
            ("b/Cargo.toml", b),
            ("a/src/lib.rs", "mod shared; pub fn pick(){}"),
            ("b/src/lib.rs", ""),
        ]);
        assert_eq!(complete && found.len() == 1, exact, "{found:?}");
    }
}

#[test]
fn cargo_target_paths_accept_equivalent_current_directory_components() {
    let source = "pub fn pick(){} fn inspect(){crate::pick();}";
    for (manifest, origin) in [
        (
            format!("{PACKAGE}[lib]\npath='././src//lib.rs'"),
            "src/lib.rs",
        ),
        (
            format!("{PACKAGE}[[bin]]\nname='app'\npath='./bin//app.rs'"),
            "bin/app.rs",
        ),
        (format!("{PACKAGE}build='./tools//build.rs'"), "src/lib.rs"),
    ] {
        let (hits, precise) = lookup(origin, source, "pick();").unwrap().resolve([
            ("Cargo.toml", manifest.as_str()),
            ("tools/build.rs", "fn main(){}"),
        ]);
        assert!(precise, "{manifest}: {hits:?}");
        assert_eq!(hits[0].path, origin);
    }
    let manifest = format!("{PACKAGE}[lib]\npath='./../../escape.rs'");
    let (hits, precise) = lookup("src/lib.rs", source, "pick();")
        .unwrap()
        .resolve([("Cargo.toml", manifest.as_str())]);
    assert!(!precise || hits.is_empty());
}

#[test]
fn disabled_callable_shadows_leave_the_free_function_visible() {
    for shadow in ["let", "parameter"] {
        for (attr, expected) in [
            ("cfg(any())", true),
            ("cfg(all())", false),
            ("cfg(feature=\"x\")", false),
            ("cfg_attr(all(),cfg(any()))", true),
        ] {
            let code = if shadow == "let" {
                format!("fn pick(){{}}\nfn run(){{#[{attr}] let pick = || (); pick();}}")
            } else {
                format!("fn pick(){{}}\nfn run(#[{attr}] pick:fn()){{pick();}}")
            };
            let (hits, precise) = lookup("src/lib.rs", &code, "pick();")
                .map(|q| q.resolve([]))
                .unwrap_or_default();
            assert_eq!(precise && hits.len() == 1, expected, "{code}");
            if expected {
                assert_eq!(hits[0].line, 1);
            }
        }
    }
}

#[test]
fn qualified_callable_namespace_comes_from_the_declaration() {
    for (decl, call) in [
        ("mod API{pub fn pick(){}}", "crate::API::pick()"),
        ("struct api; impl api{fn pick(){}}", "api::pick()"),
        (
            "mod API{pub fn pick(){}} use self::API as api;",
            "api::pick()",
        ),
    ] {
        let s = format!("{decl}\nfn run(){{{call};}}");
        let (hits, precise) = lookup("src/lib.rs", &s, "pick();").unwrap().resolve([]);
        assert!(precise && hits.len() == 1, "{s}: {hits:?}");
        assert_eq!(hits[0].line, 1);
    }
    let s = "mod API; fn run(){crate::API::pick();}";
    let (hits, precise) = lookup("src/lib.rs", s, "pick();")
        .unwrap()
        .resolve([("src/API.rs", "pub fn pick(){}")]);
    assert!(precise && hits.len() == 1);
    assert_eq!(hits[0].path, "src/API.rs");
    for qualifier in ["api", "crate::api"] {
        let s = format!(
            r#"#[cfg(feature="x")] mod api{{pub fn pick(){{}}}} #[cfg(not(feature="x"))] struct api; #[cfg(not(feature="x"))] impl api{{fn pick(){{}}}} fn run(){{{qualifier}::pick();}}"#
        );
        let (hits, precise) = lookup("src/lib.rs", &s, "pick();")
            .map(|q| q.resolve([]))
            .unwrap_or_default();
        assert!(!precise || hits.len() != 1, "{s}: {hits:?}");
    }
}

#[test]
fn pattern_bindings_apply_only_at_visible_call_positions() {
    let signature = "mod pick { pub enum State { Ready } pub struct Wrap(pub fn()); pub struct Named { pub pick:fn() } } fn pick()->Option<fn()>{None}";
    for (stmts, exact) in [
        ("if let Some(pick) = pick() {}", true),
        ("if let Some(pick) = None::<fn()>{pick();}", false),
        ("if let Some(pick) = None::<fn()>{}else{pick();}", true),
        ("while let Some(pick) = pick() {break;}", true),
        ("if pick().is_some() && let Some(pick)=None::<fn()>{}", true),
        ("if let Some(pick)=None::<fn()->bool> && pick() {}", false),
        (
            "match pick::State::Ready { pick::State::Ready=>pick() };",
            true,
        ),
        ("let pick::State::Ready=pick::State::Ready; pick();", true),
        ("let pick::Wrap(pick)=todo!(); pick();", false),
        ("let pick::Named{pick:local}=todo!(); pick();", true),
        ("let pick::Named{pick}=todo!(); pick();", false),
        ("for pick in pick() {}", true),
        ("for pick in None::<fn()> {pick();}", false),
        ("let _=|#[cfg(any())] pick:fn()|pick();", true),
        ("let _=|#[cfg(feature=\"x\")] pick:fn()|pick();", false),
        ("let _=|_:fn()|pick();", true),
    ] {
        let src = format!("{signature}\nfn check(){{{stmts}}}");
        assert_eq!(precise_target(&src, "pick()").is_some(), exact, "{src}");
    }
}
