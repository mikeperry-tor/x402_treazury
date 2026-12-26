use syn::{Meta, Token, parse::Parser, punctuated::Punctuated};

// Evaluate cfg with test=false and every other predicate unknown. Only a
// definitely false expression proves an item is unavailable outside test builds.
fn cfg_without_test(meta: &Meta) -> Option<bool> {
    match meta {
        Meta::Path(p) if p.is_ident("test") => Some(false),
        Meta::List(l) => {
            let children = Punctuated::<Meta, Token![,]>::parse_terminated
                .parse2(l.tokens.clone())
                .ok()?;
            let values: Vec<_> = children.iter().map(cfg_without_test).collect();
            if l.path.is_ident("all") {
                if values.contains(&Some(false)) {
                    Some(false)
                } else if values.iter().all(|v| *v == Some(true)) {
                    Some(true)
                } else {
                    None
                }
            } else if l.path.is_ident("any") {
                if values.contains(&Some(true)) {
                    Some(true)
                } else if values.iter().all(|v| *v == Some(false)) {
                    Some(false)
                } else {
                    None
                }
            } else if l.path.is_ident("not") && values.len() == 1 {
                values[0].map(|v| !v)
            } else {
                None
            }
        }
        _ => None,
    }
}
pub(crate) fn test_attrs(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|a| {
        a.path().segments.last().is_some_and(|p| p.ident == "test")
            || (a.path().is_ident("cfg")
                && a.parse_args::<Meta>()
                    .ok()
                    .is_some_and(|m| cfg_without_test(&m) == Some(false)))
    })
}
