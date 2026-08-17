//! Turns nix store paths and flake attribute paths into names that are
//! guaranteed to be legal buck2 target names.

use std::path::Path;

/// Buck2 target names accept alnum plus a handful of punctuation chars in
/// practice; nix store path basenames (`<hash>-<pname>-<version>`) already
/// stick to a very similar charset, so this is mostly a safety net for the
/// rare package name with an unusual character (e.g. `@`, `~` combos from
/// scoped npm-style names pulled into nixpkgs).
fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// The buck2 target name used for a given `/nix/store/<hash>-<name>` path.
/// Store path basenames are unique (the hash is a content/input hash), so
/// sanitizing the basename alone is enough to avoid collisions across the
/// whole closure.
pub fn target_name_for_store_path(store_path: &str) -> String {
    let basename = Path::new(store_path)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| store_path.to_string());
    sanitize(&basename)
}

/// The buck2 alias name used for a requested flake output, e.g. turns
/// `.#hello` into `hello` and `github:NixOS/nixpkgs#legacyPackages.x86_64-linux.hello`
/// into `hello`.
pub fn alias_name_for_attr(flake_ref: &str) -> String {
    let attr = flake_ref.split('#').nth(1).unwrap_or("default");
    let last_segment = attr.rsplit('.').next().unwrap_or(attr);
    sanitize(last_segment)
}
