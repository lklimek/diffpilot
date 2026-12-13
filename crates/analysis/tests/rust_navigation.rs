//! Resolve only source-confirmed callable names at byte coordinates in the reviewed tree.
use analysis::tech::plugin_for;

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

fn lookup(path: &str, source: &str, marker: &str) -> Option<analysis::tech::SymbolLookup> {
    let byte = source.rfind(marker)?;
    let before = &source[..byte];
    let line = before.bytes().filter(|b| *b == b'\n').count() as u32 + 1;
    let column = before.rsplit('\n').next()?.len() as u32;
    plugin_for(path).symbol_lookup(path, source, line, column)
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
    let mut names = q.local.into_iter().map(|d| d.label).collect::<Vec<_>>();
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
fn a_receivers_type_uses_imports_at_its_declaration() {
    let source = r#"
mod a { pub struct Wallet; impl Wallet { /// From a.
pub fn open(&self) -> u8 { 1 } } }
mod b { pub struct Wallet; impl Wallet { /// From b.
pub fn open(&self) -> u8 { 2 } } }
use crate::a::Wallet;
fn inspect(w: Wallet) -> u8 { use crate::b::Wallet; let _ = Wallet; w.open() }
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
