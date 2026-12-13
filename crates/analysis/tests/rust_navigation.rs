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
            .resolve([]);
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
impl Wallet { #[cfg_attr(feature="trace", instrument)] fn open(){} }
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
    let (found, complete) = lookup("src/lib.rs", source, "open();").unwrap().resolve([]);
    assert!(complete);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].label, "B::open");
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
