//! Constructor inventory tripwire; dependency review and OS enforcement remain separate.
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

// Guard direct field access patterns that previously bypassed catalog
// labels. Behavioral tests cover aliases and formatting via helpers.
const DIAGNOSTIC_BYPASSES: &[&str] = &[
    "source=?self.prefix",
    ".or(cfg.prefix.as_deref())",
    ".or_else(||cfg.prefix.clone())",
    "tool=%self.tool.name",
    "tool=%tool.name",
    "method=%tool.method",
    "conflicts.join(",
    ",issue.method,",
    ",issue.path,",
];

#[derive(Default)]
struct AstAudit {
    aliases: BTreeMap<String, Vec<String>>,
    globs: Vec<Vec<String>>,
    imports: Vec<Vec<String>>,
    expr_paths: Vec<Vec<String>>,
    type_paths: Vec<Vec<String>>,
    methods: Vec<String>,
    method_turbofish: Vec<(String, Vec<Vec<String>>)>,
    diagnostic_bypasses: Vec<&'static str>,
}

impl AstAudit {
    fn analyze(text: &str) -> Self {
        let file = syn::parse_file(text).expect("cannot parse audited Rust source");
        if test_attrs::test_attrs(&file.attrs) {
            return Self::default();
        }
        let mut audit = Self::default();
        audit.visit_items_scoped(&file.items);
        audit
    }

    fn record_diagnostic_bypass(&mut self, pattern: &'static str) {
        if !self.diagnostic_bypasses.contains(&pattern) {
            self.diagnostic_bypasses.push(pattern);
        }
    }

    fn check_call_args<'ast>(&mut self, args: impl IntoIterator<Item = &'ast syn::Expr>) {
        for arg in args {
            if expr_is_field(arg, "issue", "method") {
                self.record_diagnostic_bypass(",issue.method,");
            } else if expr_is_field(arg, "issue", "path") {
                self.record_diagnostic_bypass(",issue.path,");
            }
        }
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

    fn record_method_turbofish(
        &mut self,
        method: &str,
        args: &syn::AngleBracketedGenericArguments,
    ) {
        let mut types = Vec::new();
        for arg in &args.args {
            if let syn::GenericArgument::Type(ty) = arg {
                collect_type_paths(ty, &mut |path| types.push(self.resolve_path(path)));
            }
        }
        self.method_turbofish.push((method.to_owned(), types));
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
                    let method_name = method.to_string();
                    let mut parsed_turbofish = None;
                    if input.peek(syn::Token![::]) && input.peek3(syn::Token![<]) {
                        let fork = input.fork();
                        if let Ok(args) =
                            syn::AngleBracketedGenericArguments::parse_turbofish(&fork)
                        {
                            input.advance_to(&fork);
                            self.visit_angle_bracketed_generic_arguments(&args);
                            parsed_turbofish = Some(args);
                        }
                    }
                    if input.peek(syn::token::Paren) {
                        self.methods.push(method_name.clone());
                        if let Some(args) = parsed_turbofish {
                            self.record_method_turbofish(&method_name, &args);
                        }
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

fn collect_type_paths(ty: &syn::Type, out: &mut impl FnMut(&syn::Path)) {
    match ty {
        syn::Type::Path(tp) => {
            out(&tp.path);
            for seg in &tp.path.segments {
                if let syn::PathArguments::AngleBracketed(args) = &seg.arguments {
                    for arg in &args.args {
                        if let syn::GenericArgument::Type(inner) = arg {
                            collect_type_paths(inner, out);
                        }
                    }
                }
            }
        }
        syn::Type::Reference(r) => collect_type_paths(&r.elem, out),
        syn::Type::Slice(s) => collect_type_paths(&s.elem, out),
        syn::Type::Array(a) => collect_type_paths(&a.elem, out),
        syn::Type::Group(g) => collect_type_paths(&g.elem, out),
        syn::Type::Paren(p) => collect_type_paths(&p.elem, out),
        syn::Type::Tuple(t) => {
            for elem in &t.elems {
                collect_type_paths(elem, out);
            }
        }
        _ => {}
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

fn item_attrs(item: &syn::Item) -> Option<&[syn::Attribute]> {
    Some(match item {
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
        _ => return None,
    })
}

fn item_is_test(item: &syn::Item) -> bool {
    item_attrs(item).is_some_and(test_attrs::test_attrs)
}

fn stmt_is_test(stmt: &syn::Stmt) -> bool {
    match stmt {
        syn::Stmt::Item(item) => item_is_test(item),
        syn::Stmt::Local(local) => test_attrs::test_attrs(&local.attrs),
        syn::Stmt::Macro(mac) => test_attrs::test_attrs(&mac.attrs),
        syn::Stmt::Expr(expr, _) => expr_is_test(expr),
    }
}

fn unwrap_parens(mut expr: &syn::Expr) -> &syn::Expr {
    loop {
        match expr {
            syn::Expr::Paren(p) => expr = &p.expr,
            syn::Expr::Group(g) => expr = &g.expr,
            syn::Expr::Block(b) if b.attrs.is_empty() && b.label.is_none() => {
                if let [syn::Stmt::Expr(inner, None)] = b.block.stmts.as_slice() {
                    expr = inner;
                } else {
                    return expr;
                }
            }
            _ => return expr,
        }
    }
}

fn expr_is_ident(expr: &syn::Expr, name: &str) -> bool {
    matches!(
        unwrap_parens(expr),
        syn::Expr::Path(path) if path.qself.is_none() && path.path.is_ident(name)
    )
}

fn expr_is_field(expr: &syn::Expr, base: &str, member: &str) -> bool {
    matches!(
        unwrap_parens(expr),
        syn::Expr::Field(field)
            if expr_is_ident(&field.base, base)
                && matches!(&field.member, syn::Member::Named(ident) if ident == member)
    )
}

fn is_cfg_prefix_method(expr: &syn::Expr, method: &str) -> bool {
    matches!(
        unwrap_parens(expr),
        syn::Expr::MethodCall(call)
            if call.method == method
                && call.args.is_empty()
                && expr_is_field(&call.receiver, "cfg", "prefix")
    )
}

fn is_cfg_prefix_clone_closure(expr: &syn::Expr) -> bool {
    matches!(
        unwrap_parens(expr),
        syn::Expr::Closure(closure)
            if closure.inputs.is_empty() && is_cfg_prefix_method(&closure.body, "clone")
    )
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
        if let Some(last) = node.path.segments.last()
            && let syn::PathArguments::AngleBracketed(args) = &last.arguments
        {
            self.record_method_turbofish(&last.ident.to_string(), args);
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

    fn visit_stmt(&mut self, stmt: &'ast syn::Stmt) {
        if stmt_is_test(stmt) {
            return;
        }
        visit::visit_stmt(self, stmt);
    }

    fn visit_expr(&mut self, expr: &'ast syn::Expr) {
        if expr_is_test(expr) {
            return;
        }
        visit::visit_expr(self, expr);
    }

    fn visit_expr_call(&mut self, node: &'ast syn::ExprCall) {
        self.check_call_args(&node.args);
        visit::visit_expr_call(self, node);
    }

    fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
        let method = node.method.to_string();
        if let Some(turbofish) = &node.turbofish {
            self.record_method_turbofish(&method, turbofish);
        }
        if method == "join" && expr_is_ident(&node.receiver, "conflicts") {
            self.record_diagnostic_bypass("conflicts.join(");
        } else if method == "or"
            && node.args.len() == 1
            && is_cfg_prefix_method(&node.args[0], "as_deref")
        {
            self.record_diagnostic_bypass(".or(cfg.prefix.as_deref())");
        } else if method == "or_else"
            && node.args.len() == 1
            && is_cfg_prefix_clone_closure(&node.args[0])
        {
            self.record_diagnostic_bypass(".or_else(||cfg.prefix.clone())");
        }
        self.check_call_args(&node.args);
        self.methods.push(method);
        visit::visit_expr_method_call(self, node);
    }

    fn visit_macro(&mut self, node: &'ast syn::Macro) {
        use syn::parse::Parser;
        self.expr_paths.push(self.resolve_path(&node.path));
        let compact: String = node.tokens.to_string().split_whitespace().collect();
        for &raw in DIAGNOSTIC_BYPASSES {
            if compact.contains(raw)
                || raw
                    .strip_suffix(',')
                    .is_some_and(|trimmed| compact.ends_with(trimmed))
            {
                self.record_diagnostic_bypass(raw);
            }
        }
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

fn expr_is_test(expr: &syn::Expr) -> bool {
    let attrs: &[syn::Attribute] = match expr {
        syn::Expr::Block(x) => &x.attrs,
        syn::Expr::Call(x) => &x.attrs,
        syn::Expr::If(x) => &x.attrs,
        syn::Expr::Loop(x) => &x.attrs,
        syn::Expr::Macro(x) => &x.attrs,
        syn::Expr::Match(x) => &x.attrs,
        syn::Expr::MethodCall(x) => &x.attrs,
        _ => return false,
    };
    test_attrs::test_attrs(attrs)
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
            &["GrpcIndexer", "over_channel"][..],
            &["indexer_channel"][..],
            &["indexer_channel_over"][..],
            &["NetworkAccess", "start"][..],
            &["NymClient", "connect"][..],
            &["NymClient", "start"][..],
            &["NymClient", "new"][..],
            &["NymClient", "builder"][..],
            &["Transmitter", "new"][..],
            &["dns", "lookup"][..],
            &["dns", "lookup_through"][..],
            &["dns", "hyper_resolver"][..],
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
        if matches!(
            method.as_str(),
            "set_indexer_uri"
                | "set_indexer_uri_lazy"
                | "set_indexer_choice"
                | "set_nym"
                | "choose_indexer"
                | "go_online"
                | "go_online_over"
                | "to_socket_addrs"
        ) {
            violations.push(format!(".{method}()"));
        }
    }
    violations
}

fn path_in_crate(path: &[String], root: &str, suffix: &[&str]) -> bool {
    path.first().is_some_and(|first| first == root) && path_ends_with(path, suffix)
}

fn path_in_crate_contains(path: &[String], root: &str, ident: &str) -> bool {
    path.first().is_some_and(|first| first == root) && path.iter().any(|s| s == ident)
}

/// Narrow allowlist of operational files permitted to call
/// `serde_json::from_value` directly (MCP tool-argument decoders returning
/// structured serde diagnostics, OpenAPI metadata, and x402 challenge
/// decoders). All other operational modules must use `config_io::decode_json`
/// or `strict_json::decode_value`.
fn allows_from_value(relative: &Path) -> bool {
    matches!(
        relative.to_str(),
        Some(
            "src/catalog/credit_pricing.rs"
                | "src/catalog/input.rs"
                | "src/direct_swap/mod.rs"
                | "src/discovery/mod.rs"
                | "src/discovery/source_details.rs"
                | "src/payment/challenge.rs"
                | "src/server.rs"
        )
    )
}

struct BoundaryRule {
    owner: &'static str,
    label: &'static str,
    crate_root: Option<&'static str>,
    globs: &'static [&'static [&'static str]],
    starts: &'static [&'static [&'static str]],
    contains: &'static [&'static [&'static str]],
    crate_contains: &'static [&'static str],
    ends: &'static [&'static [&'static str]],
    crate_ends: &'static [&'static [&'static str]],
    crate_parse_targets: &'static [&'static str],
    forbid_try_into_turbofish: bool,
}

const BOUNDARY_RULES: &[BoundaryRule] = &[
    BoundaryRule {
        owner: "src/config_io.rs",
        label: "must use config_io",
        crate_root: Some("toml"),
        globs: &[&["toml"], &["toml", "de"], &["dotenvy"], &["std", "env"]],
        starts: &[&["dotenvy"]],
        contains: &[&["toml", "de", "Error"]],
        crate_contains: &["Deserializer", "ValueDeserializer"],
        ends: &[&["std", "env", "vars"], &["std", "env", "vars_os"]],
        crate_ends: &[
            &["from_str"],
            &["from_slice"],
            &["Table", "from_str"],
            &["Value", "from_str"],
            &["Value", "try_into"],
        ],
        crate_parse_targets: &["Table", "Value"],
        forbid_try_into_turbofish: true,
    },
    BoundaryRule {
        owner: "src/strict_json.rs",
        label: "bypasses strict JSON",
        crate_root: Some("serde_json"),
        globs: &[&["serde_json"]],
        starts: &[],
        contains: &[],
        crate_contains: &["Deserializer"],
        ends: &[],
        crate_ends: &[
            &["from_slice"],
            &["from_str"],
            &["from_reader"],
            &["Value", "from_str"],
            &["Number", "from_str"],
        ],
        crate_parse_targets: &["Value", "Number"],
        forbid_try_into_turbofish: false,
    },
    BoundaryRule {
        owner: "src/private_fs/sqlite.rs",
        label: "bypasses private SQLite",
        crate_root: None,
        globs: &[&["rusqlite"]],
        starts: &[],
        contains: &[],
        crate_contains: &[],
        ends: &[
            &["Connection", "open"],
            &["Connection", "open_with_flags"],
            &["Connection", "open_with_flags_and_vfs"],
            &["Connection", "open_in_memory"],
            &["Connection", "open_in_memory_with_flags"],
            &["Connection", "open_in_memory_with_flags_and_vfs"],
        ],
        crate_ends: &[],
        crate_parse_targets: &[],
        forbid_try_into_turbofish: false,
    },
];

fn check_boundary_rule(rule: &BoundaryRule, audit: &AstAudit, violations: &mut Vec<String>) {
    for glob in &audit.globs {
        if rule
            .globs
            .iter()
            .any(|prefix| path_starts_with(glob, prefix))
        {
            violations.push(format!("{} (glob {}::*)", rule.label, glob.join("::")));
        }
    }
    let all_paths = audit
        .imports
        .iter()
        .chain(&audit.expr_paths)
        .chain(&audit.type_paths);
    for path in all_paths {
        let crate_match = rule.crate_root.is_some_and(|root| {
            rule.crate_contains
                .iter()
                .any(|ident| path_in_crate_contains(path, root, ident))
                || rule
                    .crate_ends
                    .iter()
                    .any(|suffix| path_in_crate(path, root, suffix))
        });
        let matched = crate_match
            || rule.starts.iter().any(|p| path_starts_with(path, p))
            || rule.contains.iter().any(|p| path_contains(path, p))
            || rule.ends.iter().any(|p| path_ends_with(path, p));
        if matched {
            violations.push(format!("{} via {}", rule.label, path.join("::")));
        }
    }
    for (method, types) in &audit.method_turbofish {
        if method == "parse"
            && let Some(root) = rule.crate_root
            && types.iter().any(|ty| {
                rule.crate_parse_targets
                    .iter()
                    .any(|target| path_in_crate(ty, root, &[target]))
            })
        {
            violations.push(format!("{} via .parse::<...>()", rule.label));
        }
        if rule.forbid_try_into_turbofish && method == "try_into" {
            violations.push(format!("{} via .try_into::<...>()", rule.label));
        }
    }
}

fn check_storage_and_decoders(relative: &Path, audit: &AstAudit) -> Vec<String> {
    let mut violations = Vec::new();
    for raw in &audit.diagnostic_bypasses {
        violations.push(format!("bypasses catalog diagnostic labels with {raw}"));
    }
    for rule in BOUNDARY_RULES {
        if relative != Path::new(rule.owner) {
            check_boundary_rule(rule, audit, &mut violations);
        }
    }
    let all_paths = audit
        .imports
        .iter()
        .chain(&audit.expr_paths)
        .chain(&audit.type_paths);
    let allow_framed = matches!(
        relative.to_str(),
        Some("src/strict_json.rs" | "src/rotation/store/preparation.rs")
    );
    if !allow_framed {
        for glob in &audit.globs {
            if path_ends_with(glob, &["strict_json"]) {
                violations.push(format!(
                    "framed_decode restricted to preparation recovery (glob {}::*)",
                    glob.join("::")
                ));
            }
        }
    }
    let allow_from_value = allows_from_value(relative);
    for path in all_paths {
        if !allow_from_value && path_in_crate(path, "serde_json", &["from_value"]) {
            violations.push(format!(
                "bypasses redacted/named-record decoding via {}",
                path.join("::")
            ));
        }
        if !allow_framed && path_ends_with(path, &["framed_decode"]) {
            violations.push(format!(
                "framed_decode restricted to preparation recovery via {}",
                path.join("::")
            ));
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
        let audit = AstAudit::analyze(&text);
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
        "fn empty() { let _ = reqwest::Client::new(); }",
        r#"const FIXTURE: &str = "{//comment}";"#,
        "mod tests { fn fixture() { let _ = reqwest::Client::new(); } } /* tests */",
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
        let only_test = format!("#[cfg(test)]\n{fixture}\nfn live() {{}}");
        assert!(
            check_egress(&AstAudit::analyze(&only_test)).is_empty(),
            "test-only fixture leaked into audit: {fixture}"
        );
        let source =
            format!("#[cfg(test)]\n{fixture}\nfn live() {{ let _ = reqwest::Client::new(); }}");
        assert!(
            !check_egress(&AstAudit::analyze(&source)).is_empty(),
            "test fixture hid following production code: {fixture}"
        );
    }
}

#[test]
fn conditional_production_stays_in_the_audit() {
    let test_only = r#"
        #[cfg(all(unix, test))] fn fixture() { let _ = reqwest::Client::new(); }
        mod inner {
            #[cfg(test)] fn nested_fixture() { let _ = std::env::vars_os(); }
        }
        impl Foo {
            #[cfg(test)] fn test_only(&self) { tracing::warn!(source = ?self.prefix); }
            fn real(&self) {
                #[cfg(test)] fn block_test() { tracing::warn!(source = ?self.prefix); }
                #[cfg(test)] let _ = reqwest::Client::new();
                #[cfg(test)] tracing::warn!(tool = %self.tool.name);
                #[cfg(test)] { let _ = std::env::vars_os(); }
            }
        }
    "#;
    let audit = AstAudit::analyze(test_only);
    assert!(check_egress(&audit).is_empty());
    assert!(check_storage_and_decoders(Path::new("src/example.rs"), &audit).is_empty());

    for production in [
        "#[cfg(any(test, unix))] fn live() { let _ = reqwest::Client::new(); }",
        "#[cfg(not(test))] fn after() { let _ = reqwest::Client::new(); }",
        "mod inner { fn kept() { let _ = reqwest::Client::new(); } }",
    ] {
        assert!(
            !check_egress(&AstAudit::analyze(production)).is_empty(),
            "conditional production escaped egress audit: {production}"
        );
    }

    for diagnostic_bypass in [
        "fn f(&self) { tracing::warn!(source = ?self.prefix, \"x\"); }",
        "fn f(x: Option<&str>, cfg: C) { let _ = x.or(cfg.prefix.as_deref()); }",
        "fn f(x: Option<String>, cfg: C) { let _ = x.or_else(|| cfg.prefix.clone()); }",
        "fn f(&self) { tracing::warn!(tool = %self.tool.name, \"x\"); }",
        "fn f(tool: T) { tracing::warn!(tool = %tool.name, \"x\"); }",
        "fn f(tool: T) { tracing::warn!(method = %tool.method, \"x\"); }",
        "fn f(conflicts: &[String]) { let _ = conflicts.join(\", \"); }",
        "fn f(issue: I) { let _ = format!(\"{} {}\", issue.method, x); }",
        "fn f(issue: I) { let _ = format!(\"{} {}\", issue.path, x); }",
        "fn f(issue: I) { let _ = format!(\"{}\", issue.path); }",
        "fn f(issue: I) { report(issue.method); }",
        "fn f(issue: I) { report(issue.path); }",
    ] {
        let audit = AstAudit::analyze(diagnostic_bypass);
        assert!(
            !check_storage_and_decoders(Path::new("src/example.rs"), &audit).is_empty(),
            "diagnostic bypass escaped audit: {diagnostic_bypass}"
        );
    }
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
        let audit = AstAudit::analyze(sample);
        assert!(
            !check_egress(&audit).is_empty(),
            "egress audit missed: {sample}"
        );
    }

    for sample in [
        "use serde_json::{from_slice}; fn f(b: &[u8]) { let _ = from_slice::<()>(b); }",
        "use serde_json::*; fn f() {}",
        "use serde_json::Value; fn f(s: &str) { let _ = Value::from_str(s); }",
        "fn f(s: &str) { let _ = <serde_json::Value as std::str::FromStr>::from_str(s); }",
        "use serde_json::Number; fn f(s: &str) { let _ = Number::from_str(s); }",
        "fn f(s: &str) { let _ = s.parse::<serde_json::Value>(); }",
        "use serde_json::Value as V; fn f(s: &str) { let _ = dbg!(s.parse::<V>()); }",
        "fn f(s: &str) { let _ = s.parse::<serde_json::Number>(); }",
        "use toml::{from_str}; fn f(s: &str) { let _ = from_str::<()>(s); }",
        "fn f(b: &[u8]) { let _ = toml::from_slice::<()>(b); }",
        "fn f(s: &str) { let _ = toml::de::Deserializer::parse(s); }",
        "fn f(s: &str) { let _ = toml::de::ValueDeserializer::new(s); }",
        "fn f(s: &str) { let _ = <toml::Table as std::str::FromStr>::from_str(s); }",
        "fn f(s: &str) { let _ = <toml::Value as std::str::FromStr>::from_str(s); }",
        "use toml::Value; fn f(s: &str) { let _ = Value::from_str(s); }",
        "fn f(s: &str) { let _ = s.parse::<toml::Table>(); }",
        "fn f(s: &str) { let _ = s.parse::<toml::Value>(); }",
        "fn f(v: toml::Value) { let _ = toml::Value::try_into::<()>(v); }",
        "fn f(v: toml::Value) { let _ = v.try_into::<()>(); }",
        "fn f(v: toml::Value) { let _ = dbg!(v.try_into::<()>()); }",
        "fn f(e: &anyhow::Error) { let _ = e.downcast_ref::<toml::de::Error>(); }",
        "fn f() { let _ = std::env::vars_os(); }",
        "use rusqlite::Connection as Db; fn f() { let _ = Db::open(\"x\"); }",
        "fn f(fl: F) { let _ = rusqlite::Connection::open_with_flags_and_vfs(\"x\", fl, \"v\"); }",
        "fn f(fl: F) { let _ = rusqlite::Connection::open_in_memory_with_flags_and_vfs(fl, \"v\"); }",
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
        // framed_decode restricted to preparation recovery (including glob imports)
        "fn f(b: &[u8]) { let _ = crate::strict_json::framed_decode::<()>(b); }",
        "use crate::strict_json::*; fn f(b: &[u8]) { let _ = framed_decode::<()>(b); }",
        // Submodule re-export paths and UFCS str::parse
        "fn f(b: &[u8]) { let _ = serde_json::de::from_slice::<()>(b); }",
        "fn f(s: &str) { let _ = serde_json::de::Deserializer::from_str(s); }",
        "fn f(s: &str) { let _ = serde_json::value::Value::from_str(s); }",
        "fn f(s: &str) { let _ = s.parse::<serde_json::value::Value>(); }",
        "fn f(s: &str) { let _ = str::parse::<serde_json::Value>(s); }",
        "fn f(s: &str) { let _ = <str>::parse::<toml::Table>(s); }",
        "fn f(s: &str) { let _ = toml::de::from_str::<()>(s); }",
        "fn f(s: &str) { let _ = toml::Deserializer::parse(s); }",
        "fn f(v: toml::value::Value) { let _ = toml::value::Value::try_into::<()>(v); }",
        "fn f(s: &str) { let _ = s.parse::<toml::value::Table>(); }",
    ] {
        let audit = AstAudit::analyze(sample);
        assert!(
            !check_storage_and_decoders(Path::new("src/example.rs"), &audit).is_empty(),
            "storage/decoder audit missed: {sample}"
        );
    }

    // src/lib.rs no longer has a carveout for toml::de::Error.
    let lib_toml_err = AstAudit::analyze(
        "fn f(e: &anyhow::Error) { let _ = e.downcast_ref::<toml::de::Error>(); }",
    );
    assert!(!check_storage_and_decoders(Path::new("src/lib.rs"), &lib_toml_err).is_empty());

    // framed_decode is permitted only in strict_json.rs and preparation.rs.
    let framed =
        AstAudit::analyze("fn f(b: &[u8]) { let _ = crate::strict_json::framed_decode::<()>(b); }");
    assert!(
        check_storage_and_decoders(Path::new("src/rotation/store/preparation.rs"), &framed)
            .is_empty()
    );
    assert!(!check_storage_and_decoders(Path::new("src/rotation/store.rs"), &framed).is_empty());

    // from_value is default-deny across operational sources outside the narrow allowlist.
    for sample in [
        "fn f(v: serde_json::Value) { let _ = serde_json::from_value::<()>(v); }",
        "fn f(v: serde_json::Value) { let _ = serde_json::value::from_value::<()>(v); }",
        "use serde_json::from_value as decode; fn f(v: serde_json::Value) { let _ = decode::<()>(v); }",
    ] {
        let audit = AstAudit::analyze(sample);
        for denied in [
            "src/example.rs",
            "src/qualification/example.rs",
            "tests/live/runner/example.rs",
            "src/rotation/store/example.rs",
            "src/direct_swap/route.rs",
            "src/discovery/raw.rs",
        ] {
            assert!(
                !check_storage_and_decoders(Path::new(denied), &audit).is_empty(),
                "from_value audit missed {denied}: {sample}"
            );
        }
        assert!(check_storage_and_decoders(Path::new("src/direct_swap/mod.rs"), &audit).is_empty());
    }

    let test_only =
        "#[cfg(test)] fn f() { let _ = reqwest::Client::default(); let _ = std::env::vars_os(); }";
    let audit = AstAudit::analyze(test_only);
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
        let audit = AstAudit::analyze(&text);
        let violations = check_storage_and_decoders(relative, &audit);
        assert!(
            violations.is_empty(),
            "{} violates centralization audit: {violations:?}",
            relative.display()
        );
    }
}
