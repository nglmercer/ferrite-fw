//! Specifier splitting.

/// Split a specifier before its URL suffix. The returned suffix retains its
/// leading `?` or `#` so fragments remain distinguishable from queries.
pub(crate) fn split_query(specifier: &str) -> (&str, Option<&str>) {
    let start = usize::from(specifier.starts_with('#'));
    let index = specifier
        .char_indices()
        .skip(start)
        .find(|(_, ch)| matches!(ch, '?' | '#'))
        .map(|(index, _)| index);
    match index {
        Some(index) => (&specifier[..index], Some(&specifier[index..])),
        None => (specifier, None),
    }
}

/// Re-attach a canonical URL suffix (`?query`, `#fragment` or `?query#fragment`).
pub(crate) fn attach_query(id: &str, suffix: Option<&str>) -> String {
    match suffix {
        Some(suffix) => format!("{id}{suffix}"),
        None => id.to_string(),
    }
}

/// Split a bare specifier into `(package_name, /subpath)`.
pub(crate) fn split_package(specifier: &str) -> (String, String) {
    if let Some(rest) = specifier.strip_prefix('@') {
        // Scoped: `@scope/name/...`.
        let mut parts = rest.splitn(3, '/');
        let scope = parts.next().unwrap_or("");
        let name = parts.next().unwrap_or("");
        let tail = parts.next().unwrap_or("");
        let package = format!("@{scope}/{name}");
        if tail.is_empty() {
            (package, String::new())
        } else {
            (package, format!("/{tail}"))
        }
    } else {
        match specifier.split_once('/') {
            Some((name, tail)) => (name.to_string(), format!("/{tail}")),
            None => (specifier.to_string(), String::new()),
        }
    }
}
