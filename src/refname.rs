//! Ref-path construction for retained commits.
//!
//! Retention namespaces are caller-chosen and may be hierarchical
//! (`"proj-a/pr-3"`), while the ref a namespace anchors ends in a raw hex
//! sha. Both would otherwise occupy the same ref-path address space, and
//! git refuses a ref that is a prefix of another ref (a directory/file
//! conflict), so a namespace able to name a sha could block or collide
//! with the ref that sha needs.
//!
//! Every namespace component is therefore terminated with `,`, escaping
//! any literal `,` by doubling it. A hex sha can never contain `,`, so an
//! encoded component and a sha leaf are drawn from disjoint sets and no
//! ref path can be a prefix of another — at any depth, so namespaces stay
//! freely recursive. Encoding is injective, so a namespace round-trips.
//!
//! A component is also refused when git cannot put it in a ref name
//! (contains `..` or `@{`, starts with `.`, ends with `.lock`, or contains
//! a space or one of `~^:?*[\` or an ASCII control character), since
//! producing a legal ref path is this module's entire job.

use std::io;

pub(crate) const WIP_PREFIX: &str = "refs/retained/wip/";
pub(crate) const MERGED_PREFIX: &str = "refs/retained/merged/";

/// Reject a component git cannot put in a ref name.
fn check_legal_component(namespace: &str, component: &str) -> Result<(), io::Error> {
    let illegal = component.contains("..")
        || component.contains("@{")
        || component.starts_with('.')
        || component.ends_with(".lock")
        || component.chars().any(|c| {
            c.is_ascii_control() || matches!(c, ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\')
        });
    if illegal {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("namespace {namespace:?} has an illegal component {component:?}"),
        ));
    }
    Ok(())
}

/// Encode a caller namespace into ref-path components, each terminated
/// with `,`. Trailing separator included: the result is a path prefix.
pub(crate) fn encode_namespace(namespace: &str) -> Result<String, io::Error> {
    if namespace.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "namespace must not be empty",
        ));
    }
    let mut out = String::with_capacity(namespace.len() + 8);
    for component in namespace.split('/') {
        if component.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("namespace {namespace:?} has an empty component"),
            ));
        }
        check_legal_component(namespace, component)?;
        out.push_str(&component.replace(',', ",,"));
        out.push(',');
        out.push('/');
    }
    out.pop();
    Ok(out)
}

/// The ref anchoring `sha` under `namespace`.
pub(crate) fn wip_ref(namespace: &str, sha: &str) -> Result<String, io::Error> {
    Ok(format!("{}{}", wip_prefix(namespace)?, sha))
}

/// Every ref under `namespace`, as a ref-path prefix ending in `/`.
pub(crate) fn wip_prefix(namespace: &str) -> Result<String, io::Error> {
    Ok(format!("{WIP_PREFIX}{}/", encode_namespace(namespace)?))
}

/// The durable ledger entry for `sha`.
pub(crate) fn merged_ref(sha: &str) -> String {
    format!("{MERGED_PREFIX}{sha}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_namespace_component_can_never_equal_a_sha_leaf() {
        // The collision: namespace "proj-a" retaining sha X writes
        // .../proj-a,/X, and a namespace that embeds X as its own
        // component writes .../proj-a,/X,/Y — distinct, because the
        // encoded component keeps its terminator and the sha never has one.
        let sha_x = "aaaa1111111111111111111111111111111111aa";
        let sha_y = "bbbb2222222222222222222222222222222222bb";
        let victim = wip_ref("proj-a", sha_x).unwrap();
        let attacker = wip_ref(&format!("proj-a/{sha_x}"), sha_y).unwrap();
        assert!(
            !attacker.starts_with(&format!("{victim}/")),
            "{attacker} must not extend past {victim}"
        );
    }

    #[test]
    fn encoding_is_injective_across_component_boundaries() {
        // One component containing a comma must not collide with two components.
        assert_ne!(
            encode_namespace("a,b").unwrap(),
            encode_namespace("a/b").unwrap()
        );
        assert_eq!(encode_namespace("a,b").unwrap(), "a,,b,");
        assert_eq!(encode_namespace("a/b").unwrap(), "a,/b,");
    }

    #[test]
    fn a_namespace_can_never_reach_the_merged_ledger() {
        for ns in ["merged", "merged/pr-1"] {
            let r = wip_ref(ns, "cccc3333333333333333333333333333333333cc").unwrap();
            assert!(r.starts_with(WIP_PREFIX), "{r}");
            assert!(!r.starts_with(MERGED_PREFIX), "{r}");
        }
        assert!(
            wip_ref("../merged", "cccc3333333333333333333333333333333333cc").is_err(),
            "a namespace component containing .. must be refused"
        );
    }

    #[test]
    fn empty_namespaces_and_empty_components_are_refused() {
        for ns in ["", "a//b", "/a", "a/"] {
            assert!(encode_namespace(ns).is_err(), "{ns:?} must be refused");
        }
    }

    #[test]
    fn prefix_is_the_ref_path_minus_the_sha() {
        let sha = "dddd4444444444444444444444444444444444dd";
        let r = wip_ref("proj-a/pr-3", sha).unwrap();
        let p = wip_prefix("proj-a/pr-3").unwrap();
        assert_eq!(r, format!("{p}{sha}"));
    }

    #[test]
    fn illegal_ref_components_are_refused() {
        for ns in [
            "..",
            "a/../b",
            ".hidden",
            "a/.hidden",
            "lock.lock",
            "a/b.lock",
            "a b",
            "a~b",
            "a^b",
            "a:b",
            "a?b",
            "a*b",
            "a[b",
            "a\\b",
            "a\tb",
            "feature@{0}",
        ] {
            assert!(encode_namespace(ns).is_err(), "{ns:?} must be refused");
        }
    }
}
