//! Constructor inventory tripwire; dependency review and OS enforcement remain separate.
use quote::ToTokens;
use std::{collections::BTreeMap, path::Path};
use syn::visit::{self, Visit};

#[path = "../tools/complexity/src/test_attrs.rs"]
mod test_attrs;

fn walk(dir: &Path, files: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            walk(&path, files);
        } else if path.extension().is_some_and(|x| x == "rs") {
            files.push(path);
        }
    }
}

fn operational_sources(root: &Path) -> Vec<std::path::PathBuf> {
    let mut files = vec![
        root.join("tests/live/live_integration.rs"),
        root.join("tests/live/provider_preflight.rs"),
    ];
    for directory in [
        "src",
        "examples",
        "tests/live/runner",
        "tools/providers",
        "tools/diagnostics",
    ] {
        walk(&root.join(directory), &mut files);
    }
    files
}

fn is_test_source(relative: &Path) -> bool {
    matches!(
        relative.to_str(),
        Some(
            "src/rotation/store/test_support.rs"
                | "src/treasury/regtest.rs"
                | "src/rotation/store/test_vfs.rs"
        )
    ) || relative.iter().skip(1).any(|part| {
        let name = part.to_string_lossy();
        let stem = name.trim_end_matches(".rs");
        stem == "tests" || stem.ends_with("_tests")
    })
}

#[derive(Default)]
struct AstAudit {
    aliases: BTreeMap<String, Vec<String>>,
    globs: Vec<Vec<String>>,
    imports: Vec<Vec<String>>,
    expr_paths: Vec<Vec<String>>,
    type_paths: Vec<Vec<String>>,
    methods: Vec<String>,
    production_tokens: String,
    allow_input_manifest: bool,
    skipped_input_manifest: bool,
}

impl AstAudit {
    fn analyze(text: &str, allow_input_manifest: bool) -> Self {
        let file = syn::parse_file(text).expect("cannot parse audited Rust source");
        if test_attrs::test_attrs(&file.attrs) {
            return Self::default();
        }
        let mut audit = Self {
            allow_input_manifest,
            ..Default::default()
        };
        for item in &file.items {
            if !item_is_test(item) {
                audit.production_tokens.extend(
                    strip_item_attrs(item)
                        .to_token_stream()
                        .to_string()
                        .split_whitespace(),
                );
            }
        }
        audit.visit_items_scoped(&file.items);
        audit
    }

    fn visit_items_scoped(&mut self, items: &[syn::Item]) {
        let saved = self.aliases.clone();
        // Pre-scan all direct `use` items in this scope so forward `use`
        // declarations and chained aliases resolve regardless of item order.
        let uses: Vec<&syn::ItemUse> = items
            .iter()
            .filter(|item| !item_is_test(item))
            .filter_map(|item| match item {
                syn::Item::Use(item_use) => Some(item_use),
                _ => None,
            })
            .collect();
        self.register_uses(&uses);
        for item in items {
            if !item_is_test(item) && !matches!(item, syn::Item::Use(_)) {
                self.visit_item(item);
            }
        }
        self.aliases = saved;
    }

    fn register_uses(&mut self, uses: &[&syn::ItemUse]) {
        let mut scope_aliases: BTreeMap<String, (Vec<String>, bool)> = BTreeMap::new();
        let mut raw_imports: Vec<(Vec<String>, bool)> = Vec::new();
        let mut raw_globs: Vec<(Vec<String>, bool)> = Vec::new();
        for item_use in uses {
            let leading_colon = item_use.leading_colon.is_some();
            let mut prefix = Vec::new();
            collect_use_tree(
                &mut prefix,
                &item_use.tree,
                leading_colon,
                &mut scope_aliases,
                &mut raw_imports,
                &mut raw_globs,
            );
        }
        // Snapshot outer aliases before inserting this scope's bindings so an
        // inner shadow (e.g. `use crate::local::Dummy as reqwest;`) cannot
        // rewrite already-resolved outer aliases.
        let outer = self.aliases.clone();
        let expand = |raw: &[String], leading_colon: bool| -> Vec<String> {
            if leading_colon {
                return raw.to_vec();
            }
            let mut current = raw.to_vec();
            for _ in 0..8 {
                let Some(first) = current.first() else {
                    break;
                };
                if let Some((target, target_abs)) = scope_aliases.get(first) {
                    if target.first() == Some(first) && target.len() == 1 {
                        break;
                    }
                    let mut next = target.clone();
                    next.extend_from_slice(&current[1..]);
                    if next == current {
                        break;
                    }
                    current = next;
                    if *target_abs {
                        break;
                    }
                } else if let Some(target) = outer.get(first) {
                    let mut next = target.clone();
                    next.extend_from_slice(&current[1..]);
                    current = next;
                    break;
                } else {
                    break;
                }
            }
            current
        };
        let resolved_aliases: Vec<(String, Vec<String>)> = scope_aliases
            .iter()
            .map(|(local, (target, abs))| (local.clone(), expand(target, *abs)))
            .collect();
        for (import, abs) in raw_imports {
            self.imports.push(expand(&import, abs));
        }
        for (glob, abs) in raw_globs {
            self.globs.push(expand(&glob, abs));
        }
        for (local, resolved) in resolved_aliases {
            self.aliases.insert(local, resolved);
        }
    }

    fn resolve_path(&self, path: &syn::Path) -> Vec<String> {
        let raw: Vec<String> = path
            .segments
            .iter()
            .map(|seg| seg.ident.to_string())
            .collect();
        if path.leading_colon.is_none()
            && let Some(first) = raw.first()
            && let Some(expanded) = self.aliases.get(first)
        {
            let mut out = expanded.clone();
            out.extend_from_slice(&raw[1..]);
            return out;
        }
        raw
    }

    fn is_input_manifest_decode(&self, path: &syn::Path) -> bool {
        if !self.allow_input_manifest || self.skipped_input_manifest {
            return false;
        }
        let resolved = self.resolve_path(path);
        if resolved.last().map(String::as_str) != Some("from_slice")
            || !resolved.iter().any(|s| s == "serde_json")
        {
            return false;
        }
        let Some(last) = path.segments.last() else {
            return false;
        };
        let syn::PathArguments::AngleBracketed(args) = &last.arguments else {
            return false;
        };
        if args.args.len() != 1 {
            return false;
        }
        matches!(
            args.args.first(),
            Some(syn::GenericArgument::Type(syn::Type::Path(tp)))
                if tp.qself.is_none()
                    && tp.path.segments.len() == 1
                    && tp.path.segments[0].ident == "InputManifest"
        )
    }

    fn scan_macro_stream(&mut self, input: syn::parse::ParseStream<'_>) -> syn::Result<()> {
        use syn::parse::discouraged::Speculative;
        while !input.is_empty() {
            if input.peek(syn::token::Paren) {
                let inner;
                syn::parenthesized!(inner in input);
                self.scan_macro_stream(&inner)?;
            } else if input.peek(syn::token::Bracket) {
                let inner;
                syn::bracketed!(inner in input);
                self.scan_macro_stream(&inner)?;
            } else if input.peek(syn::token::Brace) {
                let inner;
                syn::braced!(inner in input);
                self.scan_macro_stream(&inner)?;
            } else if input.peek(syn::Token![...]) {
                let _ = input.parse::<syn::Token![...]>()?;
            } else if input.peek(syn::Token![..=]) {
                let _ = input.parse::<syn::Token![..=]>()?;
            } else if input.peek(syn::Token![..]) {
                let _ = input.parse::<syn::Token![..]>()?;
            } else if input.peek(syn::Token![.]) {
                let _ = input.parse::<syn::Token![.]>()?;
                if input.peek(syn::Ident) {
                    let method: syn::Ident = input.parse()?;
                    if input.peek(syn::Token![::]) && input.peek3(syn::Token![<]) {
                        let fork = input.fork();
                        if let Ok(args) =
                            syn::AngleBracketedGenericArguments::parse_turbofish(&fork)
                        {
                            input.advance_to(&fork);
                            self.visit_angle_bracketed_generic_arguments(&args);
                        }
                    }
                    if input.peek(syn::token::Paren) {
                        self.methods.push(method.to_string());
                    }
                }
            } else if input.peek(syn::Token![<]) {
                let fork = input.fork();
                if let Ok(ep) = fork.parse::<syn::ExprPath>()
                    && ep.qself.is_some()
                {
                    input.advance_to(&fork);
                    self.visit_expr_path(&ep);
                } else {
                    let _ = input.parse::<syn::Token![<]>()?;
                }
            } else if input.peek(syn::Token![::]) || input.peek(syn::Ident) {
                let fork = input.fork();
                if let Ok(ep) = fork.parse::<syn::ExprPath>() {
                    input.advance_to(&fork);
                    self.visit_expr_path(&ep);
                } else {
                    input.step(|cursor| {
                        Ok(((), cursor.token_tree().map_or(*cursor, |(_, next)| next)))
                    })?;
                }
            } else {
                input.step(|cursor| {
                    Ok(((), cursor.token_tree().map_or(*cursor, |(_, next)| next)))
                })?;
            }
        }
        Ok(())
    }
}

fn collect_use_tree(
    prefix: &mut Vec<String>,
    tree: &syn::UseTree,
    leading_colon: bool,
    aliases: &mut BTreeMap<String, (Vec<String>, bool)>,
    imports: &mut Vec<(Vec<String>, bool)>,
    globs: &mut Vec<(Vec<String>, bool)>,
) {
    match tree {
        syn::UseTree::Path(path) => {
            prefix.push(path.ident.to_string());
            collect_use_tree(prefix, &path.tree, leading_colon, aliases, imports, globs);
            prefix.pop();
        }
        syn::UseTree::Name(name) => {
            let ident = name.ident.to_string();
            let mut full = prefix.clone();
            if ident != "self" {
                full.push(ident.clone());
                aliases.insert(ident, (full.clone(), leading_colon));
            } else if let Some(last) = full.last().cloned() {
                aliases.insert(last, (full.clone(), leading_colon));
            }
            imports.push((full, leading_colon));
        }
        syn::UseTree::Rename(rename) => {
            let mut full = prefix.clone();
            if rename.ident != "self" {
                full.push(rename.ident.to_string());
            }
            aliases.insert(rename.rename.to_string(), (full.clone(), leading_colon));
            imports.push((full, leading_colon));
        }
        syn::UseTree::Glob(_) => {
            globs.push((prefix.clone(), leading_colon));
        }
        syn::UseTree::Group(group) => {
            for item in &group.items {
                collect_use_tree(prefix, item, leading_colon, aliases, imports, globs);
            }
        }
    }
}

fn item_is_test(item: &syn::Item) -> bool {
    let attrs = match item {
        syn::Item::Const(x) => &x.attrs,
        syn::Item::Enum(x) => &x.attrs,
        syn::Item::ExternCrate(x) => &x.attrs,
        syn::Item::Fn(x) => &x.attrs,
        syn::Item::ForeignMod(x) => &x.attrs,
        syn::Item::Impl(x) => &x.attrs,
        syn::Item::Macro(x) => &x.attrs,
        syn::Item::Mod(x) => &x.attrs,
        syn::Item::Static(x) => &x.attrs,
        syn::Item::Struct(x) => &x.attrs,
        syn::Item::Trait(x) => &x.attrs,
        syn::Item::TraitAlias(x) => &x.attrs,
        syn::Item::Type(x) => &x.attrs,
        syn::Item::Union(x) => &x.attrs,
        syn::Item::Use(x) => &x.attrs,
        _ => return false,
    };
    test_attrs::test_attrs(attrs)
}

fn impl_item_is_test(item: &syn::ImplItem) -> bool {
    let attrs = match item {
        syn::ImplItem::Const(x) => &x.attrs,
        syn::ImplItem::Fn(x) => &x.attrs,
        syn::ImplItem::Type(x) => &x.attrs,
        syn::ImplItem::Macro(x) => &x.attrs,
        _ => return false,
    };
    test_attrs::test_attrs(attrs)
}

fn trait_item_is_test(item: &syn::TraitItem) -> bool {
    let attrs = match item {
        syn::TraitItem::Const(x) => &x.attrs,
        syn::TraitItem::Fn(x) => &x.attrs,
        syn::TraitItem::Type(x) => &x.attrs,
        syn::TraitItem::Macro(x) => &x.attrs,
        _ => return false,
    };
    test_attrs::test_attrs(attrs)
}

impl<'ast> Visit<'ast> for AstAudit {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        if item_is_test(item) {
            return;
        }
        visit::visit_item(self, item);
    }

    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        if let Some((_, items)) = &node.content {
            let saved = std::mem::take(&mut self.aliases);
            self.visit_items_scoped(items);
            self.aliases = saved;
        }
    }

    fn visit_block(&mut self, node: &'ast syn::Block) {
        let saved = self.aliases.clone();
        let uses: Vec<&syn::ItemUse> = node
            .stmts
            .iter()
            .filter_map(|stmt| match stmt {
                syn::Stmt::Item(syn::Item::Use(item_use))
                    if !test_attrs::test_attrs(&item_use.attrs) =>
                {
                    Some(item_use)
                }
                _ => None,
            })
            .collect();
        self.register_uses(&uses);
        for stmt in &node.stmts {
            if !matches!(stmt, syn::Stmt::Item(syn::Item::Use(_))) {
                self.visit_stmt(stmt);
            }
        }
        self.aliases = saved;
    }

    fn visit_item_use(&mut self, node: &'ast syn::ItemUse) {
        self.register_uses(&[node]);
    }

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        if impl_item_is_test(item) {
            return;
        }
        visit::visit_impl_item(self, item);
    }

    fn visit_trait_item(&mut self, item: &'ast syn::TraitItem) {
        if trait_item_is_test(item) {
            return;
        }
        visit::visit_trait_item(self, item);
    }

    fn visit_expr_path(&mut self, node: &'ast syn::ExprPath) {
        if node.qself.is_none() && self.is_input_manifest_decode(&node.path) {
            self.skipped_input_manifest = true;
            return;
        }
        if let Some(qself) = &node.qself
            && let syn::Type::Path(tp) = qself.ty.as_ref()
            && let Some(last) = node.path.segments.last()
        {
            let mut qualified = self.resolve_path(&tp.path);
            qualified.push(last.ident.to_string());
            self.expr_paths.push(qualified);
        }
        self.expr_paths.push(self.resolve_path(&node.path));
        visit::visit_expr_path(self, node);
    }

    fn visit_type_path(&mut self, node: &'ast syn::TypePath) {
        self.type_paths.push(self.resolve_path(&node.path));
        visit::visit_type_path(self, node);
    }

    fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
        self.methods.push(node.method.to_string());
        visit::visit_expr_method_call(self, node);
    }

    fn visit_macro(&mut self, node: &'ast syn::Macro) {
        use syn::parse::Parser;
        self.expr_paths.push(self.resolve_path(&node.path));
        let _ = (|input: syn::parse::ParseStream<'_>| self.scan_macro_stream(input))
            .parse2(node.tokens.clone());
    }
}

fn path_ends_with(path: &[String], suffix: &[&str]) -> bool {
    path.len() >= suffix.len()
        && path[path.len() - suffix.len()..]
            .iter()
            .zip(suffix)
            .all(|(a, b)| a == b)
}

fn path_contains(path: &[String], needle: &[&str]) -> bool {
    !needle.is_empty()
        && path
            .windows(needle.len())
            .any(|window| window.iter().zip(needle).all(|(a, b)| a == b))
}

fn strip_item_attrs(item: &syn::Item) -> syn::Item {
    let mut item = item.clone();
    match &mut item {
        syn::Item::Const(x) => x.attrs.clear(),
        syn::Item::Enum(x) => x.attrs.clear(),
        syn::Item::ExternCrate(x) => x.attrs.clear(),
        syn::Item::Fn(x) => x.attrs.clear(),
        syn::Item::ForeignMod(x) => x.attrs.clear(),
        syn::Item::Impl(x) => x.attrs.clear(),
        syn::Item::Macro(x) => x.attrs.clear(),
        syn::Item::Mod(x) => x.attrs.clear(),
        syn::Item::Static(x) => x.attrs.clear(),
        syn::Item::Struct(x) => x.attrs.clear(),
        syn::Item::Trait(x) => x.attrs.clear(),
        syn::Item::TraitAlias(x) => x.attrs.clear(),
        syn::Item::Type(x) => x.attrs.clear(),
        syn::Item::Union(x) => x.attrs.clear(),
        syn::Item::Use(x) => x.attrs.clear(),
        _ => {}
    }
    item
}

fn path_starts_with(path: &[String], prefix: &[&str]) -> bool {
    path.len() >= prefix.len() && path.iter().zip(prefix).all(|(a, b)| a == b)
}

fn check_egress(audit: &AstAudit) -> Vec<String> {
    let mut violations = Vec::new();
    for glob in &audit.globs {
        for forbidden in [
            &["reqwest"][..],
            &["tonic", "transport"][..],
            &["std", "net"][..],
            &["tokio", "net"][..],
            &["std", "os", "unix", "net"][..],
            &["hyper"][..],
            &["hyper_util"][..],
        ] {
            if path_starts_with(glob, forbidden) {
                violations.push(format!("glob import {}::*", glob.join("::")));
            }
        }
    }
    for import in &audit.imports {
        for forbidden in [
            &["reqwest", "get"][..],
            &["ToSocketAddrs"][..],
            &["lookup_host"][..],
        ] {
            if path_ends_with(import, forbidden) {
                violations.push(format!("import {}", import.join("::")));
            }
        }
    }
    for path in audit.expr_paths.iter().chain(audit.type_paths.iter()) {
        if path_contains(path, &["ToSocketAddrs"]) {
            violations.push(path.join("::"));
            continue;
        }
        for forbidden in [
            &["reqwest", "Client", "new"][..],
            &["reqwest", "Client", "default"][..],
            &["reqwest", "Client", "builder"][..],
            &["reqwest", "ClientBuilder", "new"][..],
            &["reqwest", "ClientBuilder", "default"][..],
            &["reqwest", "get"][..],
            &["GrpcIndexer", "new"][..],
            &["GrpcIndexer", "new_lazy"][..],
            &["CompactTxStreamerClient", "new"][..],
            &["CompactTxStreamerClient", "connect"][..],
            &["CompactTxStreamerClient", "with_origin"][..],
            &["CompactTxStreamerClient", "with_interceptor"][..],
            &["tonic", "transport", "Endpoint", "from_shared"][..],
            &["tonic", "transport", "Endpoint", "new"][..],
            &["tonic", "transport", "Endpoint", "from_static"][..],
            &["tonic", "transport", "Endpoint", "try_from"][..],
            &["tonic", "transport", "Channel", "from_shared"][..],
            &["tonic", "transport", "Channel", "from_static"][..],
            &["tonic", "transport", "Channel", "builder"][..],
            &["Endpoint", "from_shared"][..],
            &["Endpoint", "new"][..],
            &["Endpoint", "from_static"][..],
            &["Endpoint", "try_from"][..],
            &["Channel", "from_shared"][..],
            &["Channel", "from_static"][..],
            &["Channel", "builder"][..],
            &["TcpStream", "connect"][..],
            &["TcpStream", "connect_timeout"][..],
            &["TcpSocket", "new_v4"][..],
            &["TcpSocket", "new_v6"][..],
            &["TcpSocket", "connect"][..],
            &["HttpConnector", "new"][..],
            &["HttpConnector", "default"][..],
            &["HttpConnector", "new_with_resolver"][..],
            &["hyper_util", "client", "legacy", "Client", "builder"][..],
            &["hyper_util", "client", "legacy", "Builder", "new"][..],
            &["hyper", "client", "conn", "http1", "handshake"][..],
            &["hyper", "client", "conn", "http1", "Builder", "new"][..],
            &["hyper", "client", "conn", "http2", "handshake"][..],
            &["hyper", "client", "conn", "http2", "Builder", "new"][..],
            &["UnixStream", "connect"][..],
            &["UdpSocket", "bind"][..],
            &["lookup_host"][..],
        ] {
            if path_ends_with(path, forbidden) {
                violations.push(path.join("::"));
            }
        }
    }
    for method in &audit.methods {
        if matches!(method.as_str(), "set_indexer_uri" | "to_socket_addrs") {
            violations.push(format!(".{method}()"));
        }
    }
    violations
}

/// Modules where untrusted, credential-bearing, or evidence JSON must flow
/// through `config_io::decode_json` or `qualification::records::decode` rather
/// than raw `serde_json::from_value`. Narrow MCP tool-argument decoders that
/// intentionally return structured serde field diagnostics remain outside this
/// scope.
fn forbids_from_value(relative: &Path) -> bool {
    relative.starts_with("src/qualification")
        || relative.starts_with("tests/live/runner")
        || relative.starts_with("src/rotation/store")
        || matches!(
            relative.to_str(),
            Some(
                "src/qualification.rs"
                    | "src/rotation/store.rs"
                    | "src/direct_swap/refresh.rs"
                    | "src/direct_swap/route.rs"
                    | "src/discovery/raw.rs"
            )
        )
}

fn check_storage_and_decoders(relative: &Path, audit: &AstAudit) -> Vec<String> {
    let mut violations = Vec::new();
    // Guard direct field access patterns that previously bypassed catalog
    // labels. Behavioral tests cover aliases and formatting via helpers.
    for raw in [
        "source=?self.prefix",
        ".or(cfg.prefix.as_deref())",
        ".or_else(||cfg.prefix.clone())",
        "tool=%self.tool.name",
        "tool=%tool.name",
        "method=%tool.method",
        "conflicts.join(",
        ",issue.method,",
        ",issue.path,",
    ] {
        if audit.production_tokens.contains(raw) {
            violations.push(format!("bypasses catalog diagnostic labels with {raw}"));
        }
    }
    if relative != Path::new("src/config_io.rs") {
        for glob in &audit.globs {
            for forbidden in [
                &["toml"][..],
                &["toml", "de"][..],
                &["dotenvy"][..],
                &["std", "env"][..],
            ] {
                if path_starts_with(glob, forbidden) {
                    violations.push(format!("must use config_io (glob {}::*)", glob.join("::")));
                }
            }
        }
        for path in audit
            .imports
            .iter()
            .chain(audit.expr_paths.iter())
            .chain(audit.type_paths.iter())
        {
            if path_starts_with(path, &["dotenvy"])
                || path_ends_with(path, &["toml", "from_str"])
                || path_contains(path, &["toml", "de", "Deserializer"])
                || path_contains(path, &["toml", "de", "ValueDeserializer"])
                || path_ends_with(path, &["toml", "Table", "from_str"])
                || path_ends_with(path, &["std", "env", "vars"])
                || path_ends_with(path, &["std", "env", "vars_os"])
                || (relative != Path::new("src/lib.rs")
                    && path_contains(path, &["toml", "de", "Error"]))
            {
                violations.push(format!("must use config_io for {}", path.join("::")));
            }
        }
    }
    if relative != Path::new("src/strict_json.rs") {
        for glob in &audit.globs {
            if path_starts_with(glob, &["serde_json"]) {
                violations.push(format!(
                    "bypasses strict JSON (glob {}::*)",
                    glob.join("::")
                ));
            }
        }
        for path in audit
            .imports
            .iter()
            .chain(audit.expr_paths.iter())
            .chain(audit.type_paths.iter())
        {
            if path_contains(path, &["serde_json", "Deserializer"]) {
                violations.push(format!("bypasses strict JSON via {}", path.join("::")));
                continue;
            }
            for forbidden in [
                &["serde_json", "from_slice"][..],
                &["serde_json", "from_str"][..],
                &["serde_json", "from_reader"][..],
            ] {
                if path_ends_with(path, forbidden) {
                    violations.push(format!("bypasses strict JSON via {}", path.join("::")));
                }
            }
            if forbids_from_value(relative) && path_ends_with(path, &["serde_json", "from_value"]) {
                violations.push(format!(
                    "bypasses redacted/named-record decoding via {}",
                    path.join("::")
                ));
            }
        }
    }
    if relative != Path::new("src/private_fs/sqlite.rs") {
        for glob in &audit.globs {
            if path_starts_with(glob, &["rusqlite"]) {
                violations.push(format!(
                    "bypasses private SQLite (glob {}::*)",
                    glob.join("::")
                ));
            }
        }
        for path in audit.expr_paths.iter().chain(audit.imports.iter()) {
            for forbidden in [
                &["Connection", "open"][..],
                &["Connection", "open_with_flags"][..],
                &["Connection", "open_in_memory"][..],
                &["Connection", "open_in_memory_with_flags"][..],
            ] {
                if path_ends_with(path, forbidden) {
                    violations.push(format!("bypasses private SQLite via {}", path.join("::")));
                }
            }
        }
    }
    violations
}

#[test]
fn relocated_operational_sources_remain_in_constructor_inventory() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let files = operational_sources(root);
    for name in [
        "tests/live/live_integration.rs",
        "tests/live/provider_preflight.rs",
        "tests/live/runner/driver.rs",
        "tests/live/runner/tor/archive.rs",
        "tools/providers/snapshot_spec.rs",
        "tools/providers/snapshot_agentutility.rs",
        "tools/diagnostics/diagnose_credit.rs",
        "tools/diagnostics/quote_near.rs",
    ] {
        assert!(files.contains(&root.join(name)), "missing {name}");
    }
}

#[test]
fn runtime_egress_constructors_are_centralized() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for path in operational_sources(root) {
        let relative = path.strip_prefix(root).unwrap();
        // The consensus harness controls disposable nodes independently of the app.
        if relative == Path::new("src/network.rs")
            || relative == Path::new("src/treasury/regtest.rs")
            || is_test_source(relative)
        {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let audit = AstAudit::analyze(&text, false);
        let violations = check_egress(&audit);
        assert!(
            violations.is_empty(),
            "{} bypasses network factory: {violations:?}",
            relative.display()
        );
    }
}

#[test]
fn multiline_fixtures_do_not_hide_following_production() {
    for fixture in [
        "fn empty() {}",
        r#"const FIXTURE: &str = "{//comment}";"#,
        "mod tests { fn fixture() {} } /* tests */",
        "fn test() {} #[cfg(test)] fn another() {}",
        "type Hook =\n    Box<dyn Fn()>; // fixture",
        "mod tests { // helpers\n    fn fixture() {}\n} // tests",
        "const ORIGIN: &str = \"https://example.invalid\";",
        "const ORIGIN: &str = \"https://example.invalid\"; // fixture",
        "mod tests {\n    fn run() {\n        if ready() {}\n    }\n    fn second() {}\n}",
        "const ITEMS: &[Item] = &[\n    Item {\n        x: 1,\n    },\n];",
        "type Hook =\n    Box<dyn Fn()>;",
        "const NAME: &str =\n    \"{\";",
        "use crate::{\n    A, B,\n};",
        "mod tests {\n    fn run() {\n        let _ = { 1 };\n        call();\n    }\n}",
    ] {
        let source = format!("#[cfg(test)]\n{fixture}\nfn live() {{ inspect(); }}");
        assert_eq!(
            AstAudit::analyze(&source, false).production_tokens,
            "fnlive(){inspect();}"
        );
    }
}

#[test]
fn conditional_production_stays_in_the_audit() {
    let input = r#"
        #[cfg(all(unix, test))] fn fixture() { ignored(); }
        #[cfg(any(test, unix))] fn live() { inspect(); }
        #[cfg(not(test))] fn after() { inspect(); }
    "#;
    assert_eq!(
        AstAudit::analyze(input, false).production_tokens,
        "fnlive(){inspect();}fnafter(){inspect();}"
    );
}

#[test]
fn ast_audit_catches_aliased_braced_glob_macro_and_scoped_bypasses() {
    for sample in [
        "use reqwest::Client as Http; fn f() { let _ = Http::default(); }",
        "use reqwest::ClientBuilder; fn f() { let _ = ClientBuilder::new(); }",
        "fn f() { let _ = reqwest::ClientBuilder::default(); }",
        "fn f() { let _ = <reqwest::Client as Default>::default(); }",
        "fn f() { let _ = <reqwest::ClientBuilder as Default>::default(); }",
        "fn f() { let _ = <tonic::transport::Endpoint as TryFrom<&str>>::try_from(\"https://x\"); }",
        "fn f() { let _ = reqwest::Client::builder\n(); }",
        "fn f() { let _ = std::net::TcpStream::connect_timeout(&addr, dur); }",
        "use std::net::ToSocketAddrs; fn f(s: &str) { let _ = s.to_socket_addrs(); }",
        "fn f(s: &str) { let _ = s.to_socket_addrs(); }",
        "use tonic::transport::Endpoint as Ep; fn f() { let _ = Ep::from_static(\"https://x\"); }",
        "fn f() { let _ = tonic::transport::Channel::from_shared(\"https://x\"); }",
        "fn f(u: http::Uri) { let _ = tonic::transport::Channel::builder(u); }",
        "fn f() { let _ = tokio::net::TcpSocket::new_v4(); }",
        "fn f() { let _ = hyper_util::client::legacy::connect::HttpConnector::new(); }",
        "fn f() { let _ = hyper_util::client::legacy::connect::HttpConnector::default(); }",
        "fn f() { let _ = <hyper_util::client::legacy::connect::HttpConnector as Default>::default(); }",
        "fn f(e: E) { let _ = hyper_util::client::legacy::Client::builder(e); }",
        "fn f(e: E) { let _ = hyper_util::client::legacy::Builder::new(e); }",
        "async fn f(e: E, io: Io) { let _ = hyper::client::conn::http2::handshake(e, io).await; }",
        "use hyper::*; async fn f(e: E, io: Io) { let _ = client::conn::http2::handshake(e, io).await; }",
        "use hyper_util::*; fn f(e: E) { let _ = client::legacy::Client::builder(e); }",
        "use reqwest::*; fn f() {}",
        // Macro bodies, range prefixes, QSelf, and turbofish
        "async fn f(a: &str) { tokio::select! { _ = tokio::net::TcpStream::connect(a) => {} } }",
        "fn f() { let _ = dbg!(reqwest::Client::new()); }",
        "fn f(s: &str) { let _ = dbg!(s.to_socket_addrs()); }",
        "fn f() { let _ = dbg!(..reqwest::Client::new()); }",
        "fn f(a: &str) { let _ = dbg!(..lookup_host(a)); }",
        "fn f() { let _ = dbg!(<reqwest::Client as Default>::default()); }",
        "fn f(ch: C) { let _ = dbg!(CompactTxStreamerClient::<C>::new(ch)); }",
        "fn f(s: &str) { let _ = std::net::ToSocketAddrs::to_socket_addrs(s); }",
        "fn f(s: &str) { let _ = <&str as std::net::ToSocketAddrs>::to_socket_addrs(&s); }",
        // Forward use, inner shadowing, submodule isolation, absolute use, and chained aliases
        "fn f() { let _ = Client::new(); } use reqwest::Client;",
        "use reqwest::Client; fn a() { use crate::local::Client; } fn b() { let _ = Client::new(); }",
        "use reqwest::Client as Http; fn f() { use crate::local::Dummy as reqwest; let _ = Http::new(); }",
        "use crate::local::Dummy as reqwest; mod inner { fn f() { let _ = reqwest::Client::new(); } }",
        "use crate::local::Dummy as reqwest; use ::reqwest::Client; fn f() { let _ = Client::new(); }",
        "use reqwest as r; use r::Client as C; fn f() { let _ = C::new(); }",
    ] {
        let audit = AstAudit::analyze(sample, false);
        assert!(
            !check_egress(&audit).is_empty(),
            "egress audit missed: {sample}"
        );
    }

    for sample in [
        "use serde_json::{from_slice}; fn f(b: &[u8]) { let _ = from_slice::<()>(b); }",
        "use serde_json::*; fn f() {}",
        "use toml::{from_str}; fn f(s: &str) { let _ = from_str::<()>(s); }",
        "fn f(s: &str) { let _ = toml::de::Deserializer::parse(s); }",
        "fn f(s: &str) { let _ = toml::de::ValueDeserializer::new(s); }",
        "fn f(s: &str) { let _ = <toml::Table as std::str::FromStr>::from_str(s); }",
        "fn f() { let _ = std::env::vars_os(); }",
        "use rusqlite::Connection as Db; fn f() { let _ = Db::open(\"x\"); }",
        // Macro bodies, range prefixes, QSelf, and method turbofish
        "fn f(b: &[u8]) { let _ = vec![serde_json::from_slice::<serde_json::Value>(b)]; }",
        "fn f() { let _ = format!(\"{:?}\", std::env::vars()); }",
        "fn f() { let _ = format!(\"{:?}\", 0..std::env::vars().count()); }",
        "fn f(b: &[u8]) { let _ = dbg!(Foo { ..serde_json::from_slice(b).unwrap() }); }",
        "fn f(s: &str) { let _ = dbg!(<toml::Table as std::str::FromStr>::from_str(s)); }",
        "fn f() { let _ = dbg!(<rusqlite::Connection>::open(\"x\")); }",
        "fn f(x: X) { let _ = dbg!(x.foo::<serde_json::Deserializer<()>>()); }",
        // Forward use, inner shadowing, and chained aliases
        "fn f() { let _ = Db::open(\"x\"); } use rusqlite::Connection as Db;",
        "use rusqlite::Connection as Db; fn a() { use crate::local::Db; } fn b() { let _ = Db::open(\"x\"); }",
        "use serde_json as j; use j::from_slice as parse; fn f(b: &[u8]) { let _ = parse::<()>(b); }",
        // Tightened InputManifest carveout rejects wrappers
        "fn f(b: &[u8]) { let _ = serde_json::from_slice::<Wrapper<InputManifest>>(b); }",
    ] {
        let audit = AstAudit::analyze(sample, true);
        assert!(
            !check_storage_and_decoders(Path::new("src/example.rs"), &audit).is_empty(),
            "storage/decoder audit missed: {sample}"
        );
    }

    for sample in [
        "fn f(v: serde_json::Value) { let _ = serde_json::from_value::<()>(v); }",
        "use serde_json::from_value as decode; fn f(v: serde_json::Value) { let _ = decode::<()>(v); }",
    ] {
        let audit = AstAudit::analyze(sample, false);
        for scoped in [
            "src/qualification/example.rs",
            "tests/live/runner/example.rs",
            "src/rotation/store/example.rs",
            "src/direct_swap/route.rs",
            "src/discovery/raw.rs",
        ] {
            assert!(
                !check_storage_and_decoders(Path::new(scoped), &audit).is_empty(),
                "from_value audit missed {scoped}: {sample}"
            );
        }
        assert!(check_storage_and_decoders(Path::new("src/direct_swap/mod.rs"), &audit).is_empty());
    }

    let test_only =
        "#[cfg(test)] fn f() { let _ = reqwest::Client::default(); let _ = std::env::vars_os(); }";
    let audit = AstAudit::analyze(test_only, false);
    assert!(check_egress(&audit).is_empty());
    assert!(check_storage_and_decoders(Path::new("src/example.rs"), &audit).is_empty());
}

#[test]
fn private_storage_and_untrusted_decoders_are_centralized() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for path in operational_sources(root) {
        let relative = path.strip_prefix(root).unwrap();
        if is_test_source(relative) {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        // Exclusion recovery frames borrowed entries and validates each
        // separately so a damaged entry cannot hide a known note.
        let allow_input_manifest = relative == Path::new("src/rotation/store/preparation.rs");
        let audit = AstAudit::analyze(&text, allow_input_manifest);
        let violations = check_storage_and_decoders(relative, &audit);
        assert!(
            violations.is_empty(),
            "{} violates centralization audit: {violations:?}",
            relative.display()
        );
    }
}
