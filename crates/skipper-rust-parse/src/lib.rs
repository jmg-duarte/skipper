//! Rust source-file parsing utilities for skipper.
//!
//! Currently exposes a single capability: extracting
//! `(type_name, [derived_trait])` pairs from a `.rs` source string. This
//! powers `skipper-scip`'s derive-edge synthesis, which closes the gap left
//! by rust-analyzer's SCIP traversal (it doesn't visit derive-macro
//! expansions, so derive impls never become `impl#[X][T]` symbols).
//!
//! Kept separate from `skipper-scip` so the SCIP-ingest crate doesn't
//! depend on `syn` and so language-specific parsing has a single home —
//! future indexers for other languages could grow alongside.
//!
//! ## Example
//!
//! ```
//! use skipper_rust_parse::{derive_sites, derive_sites_with_cfg, CfgContext};
//!
//! let src = r#"
//!     #[derive(Debug, Clone)]
//!     pub struct Foo;
//!
//!     #[cfg_attr(feature = "serde", derive(Deserialize))]
//!     struct Bar;
//! "#;
//!
//! // Default: cfg_attr predicates evaluate permissively (max recall).
//! let sites = derive_sites(src);
//! assert!(sites.iter().any(|s| s.type_name == "Foo"));
//! assert!(sites.iter().any(|s| s.type_name == "Bar")); // permissive
//!
//! // Strict: only features in the active set count.
//! let ctx = CfgContext::with_features(["serde"]);
//! let sites = derive_sites_with_cfg(src, &ctx);
//! assert!(sites.iter().any(|s| s.type_name == "Bar"));
//! ```

use std::collections::HashSet;

use syn::ext::IdentExt;

/// One `#[derive(...)]` annotation on a `struct`, `enum`, or `union`.
///
/// `traits` carries the *last path segment* of each derived trait, since
/// downstream code resolves SCIP symbols by simple name. `crate::serde::Deserialize`
/// reduces to `"Deserialize"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeriveSite {
    /// The identifier of the `struct`/`enum`/`union` being derived on.
    pub type_name: String,
    /// Trait identifiers (last path segment), in source order. Stable
    /// across calls for the same source — useful for downstream dedup.
    pub traits: Vec<String>,
}

/// Scan a Rust source file's text for `#[derive(...)]` and
/// `#[cfg_attr(predicate, derive(...))]` annotations on type definitions.
///
/// The current context is taken from the process environment via
/// `CfgContext::from_env`; see that constructor for the env-var contract.
/// Use [`derive_sites_with_cfg`] when you need to pin behavior for tests
/// or when calling from a controlled environment.
///
/// Returns an empty `Vec` if the source fails to parse — the ingest
/// pipeline treats absence of derive edges as silent degradation. The
/// downstream SCIP comes from rust-analyzer, which won't emit symbols for
/// unparseable code, so the SCIP-ingest path stays consistent.
pub fn derive_sites(src: &str) -> Vec<DeriveSite> {
    derive_sites_with_cfg(src, &CfgContext::from_env())
}

/// Same as [`derive_sites`] but takes an explicit `CfgContext` for tests
/// or environments where the env var isn't available / desired.
pub fn derive_sites_with_cfg(src: &str, ctx: &CfgContext) -> Vec<DeriveSite> {
    let Ok(file) = syn::parse_file(src) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut visitor = DeriveVisitor { ctx, out: &mut out };
    syn::visit::Visit::visit_file(&mut visitor, &file);
    out
}

/// Configuration for evaluating `cfg_attr(predicate, ...)` predicates
/// during a derive scan.
///
/// Permissive mode (`feature = "x"` is always true) is the default,
/// matching the `--all-features` semantics most IDEs use for navigation.
/// Switch to strict mode by listing active features explicitly via
/// [`CfgContext::with_features`] or by populating the
/// `SKIPPER_CARGO_FEATURES` environment variable.
///
/// The env-var format mirrors what `skipper-indexers`'s ra-inproc indexer
/// reads:
///   - unset / empty / `"all"` → permissive (all `feature = "..."` checks
///     evaluate true; max-recall default).
///   - comma-separated list (e.g. `"alloc,std,serde"`) → strict;
///     `feature = "x"` matches only listed names. The literal `!default`
///     is parsed but does not affect evaluation (we don't see crate
///     metadata, so we can't model "default features" precisely).
///
/// Non-feature predicates always evaluate true regardless of mode:
/// `cfg(test)`, `cfg(unix)`, `target_os = "linux"`, etc. We don't know
/// the user's build target — defaulting to true favors edge recall,
/// which is the right call for a navigation tool.
#[derive(Debug, Clone)]
pub struct CfgContext {
    permissive_features: bool,
    features: HashSet<String>,
}

impl CfgContext {
    /// Build a context from the `SKIPPER_CARGO_FEATURES` env var.
    /// See the `CfgContext` doc for the format.
    pub fn from_env() -> Self {
        let Ok(raw) = std::env::var("SKIPPER_CARGO_FEATURES") else {
            return Self::permissive();
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("all") {
            return Self::permissive();
        }
        let mut features = HashSet::new();
        for tok in trimmed.split(',').map(str::trim).filter(|t| !t.is_empty()) {
            if tok == "!default" {
                continue;
            }
            features.insert(tok.to_owned());
        }
        Self {
            permissive_features: false,
            features,
        }
    }

    /// Permissive context: every `feature = "x"` check evaluates true.
    pub fn permissive() -> Self {
        Self {
            permissive_features: true,
            features: HashSet::new(),
        }
    }

    /// Strict context configured with an explicit list of active features.
    /// Useful in tests; production code typically uses [`from_env`].
    pub fn with_features<I, S>(features: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            permissive_features: false,
            features: features.into_iter().map(Into::into).collect(),
        }
    }

    /// Evaluate a `cfg` predicate (the argument of `cfg(...)` or the
    /// first argument of `cfg_attr(...)`).
    ///
    /// Recognized forms:
    ///   - `path` (`test`, `unix`, …): true.
    ///   - `feature = "x"`: against the active feature set, or always
    ///     true in permissive mode.
    ///   - `target_os = "x"`, `target_arch = "x"`, …: true.
    ///   - `not(p)`, `all(p1, p2, …)`, `any(p1, p2, …)`: recurse.
    ///   - Anything else: true (permissive fallback).
    fn eval(&self, meta: &syn::Meta) -> bool {
        match meta {
            syn::Meta::Path(_) => true,
            syn::Meta::NameValue(nv) => {
                if !nv.path.is_ident("feature") {
                    return true;
                }
                if self.permissive_features {
                    return true;
                }
                if let syn::Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Str(s),
                    ..
                }) = &nv.value
                {
                    self.features.contains(&s.value())
                } else {
                    false
                }
            }
            syn::Meta::List(list) => {
                let Some(ident) = list.path.get_ident() else {
                    return true;
                };
                match ident.to_string().as_str() {
                    "not" => match list.parse_args::<syn::Meta>() {
                        Ok(inner) => !self.eval(&inner),
                        Err(_) => true,
                    },
                    "all" => match list.parse_args_with(
                        syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
                    ) {
                        Ok(metas) => metas.iter().all(|m| self.eval(m)),
                        Err(_) => true,
                    },
                    "any" => match list.parse_args_with(
                        syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
                    ) {
                        Ok(metas) => metas.iter().any(|m| self.eval(m)),
                        Err(_) => true,
                    },
                    _ => true,
                }
            }
        }
    }
}

/// `syn::visit::Visit` visitor that records one `DeriveSite` per
/// `struct`/`enum`/`union` it encounters. Walking via the trait's default
/// methods picks up everything: items in modules, function and method
/// bodies, trait bodies, `Item::Const`/`Item::Static` initializers, and
/// `ImplItem::Const` — places the older hand-rolled walker missed.
struct DeriveVisitor<'a> {
    ctx: &'a CfgContext,
    out: &'a mut Vec<DeriveSite>,
}

impl<'ast> syn::visit::Visit<'ast> for DeriveVisitor<'_> {
    fn visit_item_struct(&mut self, i: &'ast syn::ItemStruct) {
        push_if_derives(&i.ident.unraw().to_string(), &i.attrs, self.ctx, self.out);
        syn::visit::visit_item_struct(self, i);
    }
    fn visit_item_enum(&mut self, i: &'ast syn::ItemEnum) {
        push_if_derives(&i.ident.unraw().to_string(), &i.attrs, self.ctx, self.out);
        syn::visit::visit_item_enum(self, i);
    }
    fn visit_item_union(&mut self, i: &'ast syn::ItemUnion) {
        push_if_derives(&i.ident.unraw().to_string(), &i.attrs, self.ctx, self.out);
        syn::visit::visit_item_union(self, i);
    }
}

/// If `attrs` contain any `#[derive(...)]` (or a `#[cfg_attr(p, derive(...))]`
/// whose predicate is true under `ctx`), push a `DeriveSite` into `out`.
fn push_if_derives(
    name: &str,
    attrs: &[syn::Attribute],
    ctx: &CfgContext,
    out: &mut Vec<DeriveSite>,
) {
    let mut traits = Vec::new();
    for attr in attrs {
        if attr.path().is_ident("derive") {
            collect_derive_paths(attr, &mut traits);
        } else if attr.path().is_ident("cfg_attr") {
            collect_cfg_attr_derives(attr, ctx, &mut traits);
        }
    }
    if !traits.is_empty() {
        out.push(DeriveSite {
            type_name: name.to_owned(),
            traits,
        });
    }
}

/// Append each trait path inside `#[derive(A, B::C, ...)]` to `traits`,
/// keeping only the last path segment (the trait's simple identifier).
///
/// `syn::Attribute::parse_nested_meta` does the comma-separated path
/// parsing. Errors on individual entries (very rare in real code) are
/// dropped silently — the remaining attributes still get their chance.
fn collect_derive_paths(attr: &syn::Attribute, traits: &mut Vec<String>) {
    let _ = attr.parse_nested_meta(|meta| {
        if let Some(seg) = meta.path.segments.last() {
            traits.push(seg.ident.unraw().to_string());
        }
        Ok(())
    });
}

/// Handle `#[cfg_attr(predicate, attr1, attr2, ...)]`: if `predicate`
/// evaluates true under `ctx`, find each `derive(...)` among the
/// trailing meta items and append their trait names to `traits`.
///
/// Inner attributes that aren't `derive` (e.g. `cfg_attr(p, serde(...))`)
/// are ignored here — they're outside this scanner's remit.
fn collect_cfg_attr_derives(attr: &syn::Attribute, ctx: &CfgContext, traits: &mut Vec<String>) {
    let Ok(metas) = attr.parse_args_with(
        syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
    ) else {
        return;
    };
    let mut iter = metas.iter();
    let Some(pred) = iter.next() else { return };
    if !ctx.eval(pred) {
        return;
    }
    for inner in iter {
        if let syn::Meta::List(list) = inner
            && list.path.is_ident("derive")
        {
            let _ = list.parse_nested_meta(|m| {
                if let Some(seg) = m.path.segments.last() {
                    traits.push(seg.ident.unraw().to_string());
                }
                Ok(())
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(sites: &[DeriveSite]) -> Vec<&str> {
        sites.iter().map(|s| s.type_name.as_str()).collect()
    }

    #[test]
    fn simple_derive() {
        let src = r#"
            #[derive(Deserialize, Serialize)]
            pub struct Foo { x: u32 }
        "#;
        let got = derive_sites(src);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].type_name, "Foo");
        assert_eq!(got[0].traits, vec!["Deserialize", "Serialize"]);
    }

    #[test]
    fn multiline_and_path_stripping() {
        let src = r#"
            #[derive(
                Debug,
                Clone,
                ::serde::Deserialize,
            )]
            #[serde(rename_all = "kebab-case")]
            pub(crate) enum Color { Red, Green, Blue }
        "#;
        let got = derive_sites(src);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].type_name, "Color");
        assert_eq!(got[0].traits, vec!["Debug", "Clone", "Deserialize"]);
    }

    #[test]
    fn multiple_items() {
        let src = r#"
            #[derive(A)] struct One;
            #[derive(B, C)] enum Two { X }
            #[derive(D)] union Three { a: u32 }
        "#;
        let got = derive_sites(src);
        assert_eq!(got.len(), 3);
        assert_eq!(names(&got), vec!["One", "Two", "Three"]);
    }

    #[test]
    fn ignores_attrs_inside_strings() {
        let src = r##"
            const S: &str = "#[derive(Fake)] struct NotReal";
            #[derive(Real)]
            struct R;
        "##;
        let got = derive_sites(src);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].type_name, "R");
    }

    #[test]
    fn nested_block_comments() {
        let src = r#"
            /* outer /* inner */ still in outer */
            #[derive(Visible)]
            struct V;
        "#;
        let got = derive_sites(src);
        assert_eq!(names(&got), vec!["V"]);
    }

    #[test]
    fn walks_module_bodies() {
        let src = r#"
            mod inner {
                #[derive(Nested)]
                pub struct Buried;
            }
        "#;
        let got = derive_sites(src);
        assert_eq!(names(&got), vec!["Buried"]);
    }

    #[test]
    fn walks_trait_body_items() {
        // Item::Trait was missed by the previous hand-rolled walker.
        let src = r#"
            trait Foo {
                fn method(&self) {
                    #[derive(InTraitMethod)]
                    struct Hidden;
                }
            }
        "#;
        let got = derive_sites(src);
        assert_eq!(names(&got), vec!["Hidden"]);
    }

    #[test]
    fn walks_const_and_static_initializers() {
        // Item::Const and Item::Static initializers weren't visited either.
        let src = r#"
            const _: () = {
                #[derive(InConst)]
                struct CHidden;
            };

            static _S: () = {
                #[derive(InStatic)]
                struct SHidden;
                ()
            };
        "#;
        let got = derive_sites(src);
        let n = names(&got);
        assert!(n.contains(&"CHidden"));
        assert!(n.contains(&"SHidden"));
    }

    #[test]
    fn walks_impl_const_initializers() {
        // ImplItem::Const initializers — same gap.
        let src = r#"
            struct Outer;
            impl Outer {
                const _: () = {
                    #[derive(InImplConst)]
                    struct ICHidden;
                };
            }
        "#;
        let got = derive_sites(src);
        assert!(names(&got).contains(&"ICHidden"));
    }

    #[test]
    fn walks_function_bodies() {
        let src = r#"
            fn test_case() {
                #[derive(Deserialize)]
                struct Inner { x: u32 }
                let _: Inner = todo!();
            }
        "#;
        let got = derive_sites(src);
        assert_eq!(names(&got), vec!["Inner"]);
    }

    #[test]
    fn raw_idents_are_unraw_ed() {
        // Type and trait names declared as raw idents (`r#try`, `r#async`)
        // must lose their `r#` prefix so downstream string compares to bare
        // names land.
        let src = r#"
            #[derive(r#async, ::foo::r#try, Normal)]
            struct r#async;
        "#;
        let got = derive_sites(src);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].type_name, "async");
        assert_eq!(got[0].traits, vec!["async", "try", "Normal"]);
    }

    #[test]
    fn unparseable_returns_empty() {
        let got = derive_sites("fn broken( { struct Foo");
        assert!(got.is_empty());
    }

    #[test]
    fn cfg_attr_permissive_expands() {
        let ctx = CfgContext::permissive();
        let src = r#"
            #[cfg_attr(feature = "x", derive(Deserialize))]
            struct A;
        "#;
        let got = derive_sites_with_cfg(src, &ctx);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].traits, vec!["Deserialize"]);
    }

    #[test]
    fn cfg_attr_strict_gates_on_features() {
        let ctx_on = CfgContext::with_features(["x"]);
        let ctx_off = CfgContext::with_features::<_, String>([]);
        let src = r#"
            #[cfg_attr(feature = "x", derive(Deserialize))]
            struct A;
        "#;
        assert_eq!(derive_sites_with_cfg(src, &ctx_on).len(), 1);
        assert!(derive_sites_with_cfg(src, &ctx_off).is_empty());
    }

    #[test]
    fn cfg_attr_compound_predicates() {
        let ctx = CfgContext::with_features::<_, String>([]);
        let src = r#"
            #[cfg_attr(not(feature = "x"), derive(Deserialize))]
            struct A;

            #[cfg_attr(all(feature = "x", feature = "y"), derive(Serialize))]
            struct B;

            #[cfg_attr(any(feature = "x", feature = "y"), derive(Clone))]
            struct C;
        "#;
        let got = derive_sites_with_cfg(src, &ctx);
        let n = names(&got);
        assert!(n.contains(&"A"), "A should expand (not(x) is true)");
        assert!(!n.contains(&"B"));
        assert!(!n.contains(&"C"));
    }

    #[test]
    fn cfg_attr_non_derive_ignored() {
        let ctx = CfgContext::permissive();
        let src = r#"
            #[cfg_attr(feature = "x", serde(rename_all = "kebab"))]
            #[derive(Foo)]
            struct A;
        "#;
        let got = derive_sites_with_cfg(src, &ctx);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].traits, vec!["Foo"]);
    }
}
