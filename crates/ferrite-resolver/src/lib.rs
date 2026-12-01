//! Module resolution (spec §15, §73).
//!
//! Handles relative/absolute imports, aliases, bare npm imports, package
//! `exports`/`imports`, conditions, directory indexes, symlinks, CSS/URL
//! imports, and virtual modules.

mod exports;
#[cfg(test)]
mod lock_tests;
#[cfg(test)]
mod map_tests;
mod node;
mod resolver;
mod side_effects;
mod specifier;
mod types;
mod util;

pub use exports::resolve_exports;
pub use node::file_probe_candidates;
pub use resolver::Resolver;
pub use types::{PackageJson, ResolveKind, ResolveRequest, ResolvedId, SideEffects};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exports::match_pattern;
    use crate::side_effects::glob_match;
    use crate::specifier::split_package;
    use ferrite_config::ResolveConfig;
    use ferrite_core::{EnvironmentKind, ModuleId};
    use std::path::PathBuf;

    fn test_resolver(root: PathBuf) -> Resolver {
        Resolver::new(
            root,
            &ResolveConfig {
                alias: [("@".to_string(), "/src".to_string())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
        )
    }

    #[test]
    fn unresolved_require_candidates_follow_require_export_conditions() {
        let temp = tempfile::tempdir().unwrap();
        let package = temp.path().join("node_modules/condpkg");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(
            package.join("package.json"),
            r#"{"name":"condpkg","exports":{".":{"import":"./esm.js","require":"./missing.cjs"}}}"#,
        )
        .unwrap();
        std::fs::write(package.join("esm.js"), "export default 1;").unwrap();
        let resolver = test_resolver(temp.path().to_path_buf());
        let candidates =
            resolver.unresolved_package_candidates("condpkg", &ModuleId::new("/src/importer.js"));
        assert!(
            candidates.contains(&package.join("missing.cjs")),
            "{candidates:?}"
        );
        assert!(
            !candidates.contains(&package.join("esm.js")),
            "{candidates:?}"
        );
    }

    #[test]
    fn unresolved_require_candidates_include_locked_entrypoints() {
        let temp = tempfile::tempdir().unwrap();
        let package_dir = temp.path().join(".ferrite/npm/packages/locked@1.0.0");
        std::fs::create_dir_all(&package_dir).unwrap();
        std::fs::write(
            package_dir.join("package.json"),
            r#"{"name":"locked","version":"1.0.0","main":"missing-entry.js"}"#,
        )
        .unwrap();
        let package = ferrite_npm::LockedPackage {
            name: "locked".into(),
            version: "1.0.0".into(),
            source: "npm".into(),
            ..Default::default()
        };
        let lock = ferrite_npm::Lockfile {
            importers: [(
                ".".into(),
                ferrite_npm::LockedImporter {
                    optional_dependencies: Vec::new(),
                    specifiers: [("locked".into(), "1.0.0".into())].into(),
                    dependencies: [("locked".into(), package.id())].into(),
                },
            )]
            .into(),
            package: vec![package],
            ..Default::default()
        };
        lock.write(&temp.path().join("ferrite.lock")).unwrap();
        let resolver = test_resolver(temp.path().to_path_buf());
        let candidates =
            resolver.unresolved_package_candidates("locked", &ModuleId::new("/src/importer.js"));
        assert!(
            candidates.contains(&package_dir.join("missing-entry.js")),
            "{candidates:?}"
        );
    }

    #[test]
    fn unresolved_require_candidates_bound_self_expanding_aliases() {
        let temp = tempfile::tempdir().unwrap();
        let resolver = Resolver::new(
            temp.path().to_path_buf(),
            &ResolveConfig {
                alias: [("pkg".to_string(), "pkg/compat".to_string())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
        );
        assert!(resolver
            .unresolved_package_candidates("pkg", &ModuleId::new("/src/importer.js"))
            .is_empty());
    }

    #[test]
    fn unresolved_require_candidates_follow_package_aliases() {
        let temp = tempfile::tempdir().unwrap();
        let package = temp.path().join("node_modules/actual-pkg");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(
            package.join("package.json"),
            r#"{"name":"actual-pkg","main":"missing-alias-entry.js"}"#,
        )
        .unwrap();
        let resolver = Resolver::new(
            temp.path().to_path_buf(),
            &ResolveConfig {
                alias: [("alias".to_string(), "actual-pkg".to_string())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
        );
        let candidates =
            resolver.unresolved_package_candidates("alias", &ModuleId::new("/src/importer.js"));
        assert!(
            candidates.contains(&package.join("missing-alias-entry.js")),
            "{candidates:?}"
        );
        assert!(
            !candidates
                .iter()
                .any(|path| path.ends_with("node_modules/alias/package.json")),
            "{candidates:?}"
        );
    }

    #[test]
    fn package_split() {
        assert_eq!(split_package("react"), ("react".to_string(), String::new()));
        assert_eq!(
            split_package("pkg/sub/path.js"),
            ("pkg".to_string(), "/sub/path.js".to_string())
        );
        assert_eq!(
            split_package("@scope/name/deep"),
            ("@scope/name".to_string(), "/deep".to_string())
        );
    }

    #[test]
    fn exports_string() {
        let exports = serde_json::json!("./index.js");
        assert_eq!(
            resolve_exports(&exports, ".", &["import".to_string()]),
            Some("./index.js".to_string())
        );
        assert_eq!(resolve_exports(&exports, "./other", &[]), None);
    }

    #[test]
    fn exports_conditional() {
        let exports = serde_json::json!({
            ".": {
                "browser": "./browser.js",
                "import": "./esm.js",
                "default": "./cjs.js"
            }
        });
        assert_eq!(
            resolve_exports(&exports, ".", &["browser".to_string()]),
            Some("./browser.js".to_string())
        );
        assert_eq!(
            resolve_exports(&exports, ".", &["import".to_string()]),
            Some("./esm.js".to_string())
        );
    }

    #[test]
    fn exports_pattern() {
        let exports = serde_json::json!({
            "./features/*.js": "./src/features/*.js"
        });
        assert_eq!(
            resolve_exports(&exports, "./features/a.js", &[]),
            Some("./src/features/a.js".to_string())
        );
    }

    #[test]
    fn virtual_passthrough() {
        let resolver = test_resolver(PathBuf::from("/tmp/x"));
        let request = ResolveRequest {
            specifier: "virtual:ferrite/env",
            importer: None,
            environment: EnvironmentKind::Client,
            kind: ResolveKind::Import,
        };
        let resolved = resolver.resolve(&request).unwrap();
        assert_eq!(resolved.id.0, "\0virtual:ferrite/env");
    }

    #[test]
    fn node_builtin_external() {
        let resolver = test_resolver(PathBuf::from("/tmp/x"));
        let request = ResolveRequest {
            specifier: "node:path",
            importer: None,
            environment: EnvironmentKind::Client,
            kind: ResolveKind::Import,
        };
        let resolved = resolver.resolve(&request).unwrap();
        assert!(resolved.external);
    }

    #[test]
    fn relative_file_resolution() {
        let dir = std::env::temp_dir().join(format!("ferrite-resolve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/a.ts"), "export const a = 1;").unwrap();
        std::fs::write(dir.join("src/b.ts"), "export const b = 1;").unwrap();
        let resolver = test_resolver(dir.clone());
        let importer = ModuleId::new("/src/a.ts");
        let request = ResolveRequest {
            specifier: "./b.ts",
            importer: Some(&importer),
            environment: EnvironmentKind::Client,
            kind: ResolveKind::Import,
        };
        let resolved = resolver.resolve(&request).unwrap();
        assert_eq!(resolved.id.0, "/src/b.ts");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn glob_matching() {
        assert!(glob_match("*.css", "style.css"));
        assert!(glob_match("./src/**", "src/a/b.ts"));
        assert!(!glob_match("*.css", "style.ts"));
    }

    #[test]
    fn pattern_overlap_does_not_panic() {
        // `abc` both starts with `abc` and ends with `abc`; the capture
        // range would be `3..0` without the overlap guard.
        assert_eq!(match_pattern("abc*abc", "abc"), None);
        assert_eq!(
            match_pattern("./features/*.js", "./features/a.js"),
            Some("a".to_string())
        );
    }

    #[test]
    fn package_imports_stop_at_nearest_package_scope() {
        let dir = std::env::temp_dir().join(format!("ferrite-imports-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("nested")).unwrap();
        std::fs::write(
            dir.join("package.json"),
            r##"{"imports": {"#dep": "./dep.js"}}"##,
        )
        .unwrap();
        std::fs::write(dir.join("nested/package.json"), r#"{"name": "inner"}"#).unwrap();
        std::fs::write(dir.join("dep.js"), "export const x = 1;").unwrap();
        std::fs::write(dir.join("nested/a.js"), "import '#dep';").unwrap();
        let resolver = test_resolver(dir.clone());
        let importer = ModuleId::new("/nested/a.js");
        let request = ResolveRequest {
            specifier: "#dep",
            importer: Some(&importer),
            environment: EnvironmentKind::Client,
            kind: ResolveKind::Import,
        };
        assert!(resolver.resolve(&request).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod missing_candidate_tests {
    #[test]
    fn candidates_share_file_probe_order_aliases_and_query_handling() {
        let root = std::path::PathBuf::from("/project");
        let mut config = ferrite_config::ResolveConfig {
            extensions: vec![".js".into(), ".ts".into()],
            ..Default::default()
        };
        config.alias.insert("@child".into(), "./src/child".into());
        let resolver = super::Resolver::new(root.clone(), &config);
        let importer = ferrite_core::ModuleId::new("/src/entry.js");
        let expected: Vec<_> = [
            "src/child",
            "src/child.js",
            "src/child.ts",
            "src/child/index.js",
            "src/child/index.ts",
            "src/child/main.js",
            "src/child/main.ts",
        ]
        .into_iter()
        .map(|path| root.join(path))
        .collect();
        for specifier in ["./child?raw", "@child", "/src/child"] {
            assert_eq!(
                resolver.unresolved_file_candidates(specifier, &importer),
                expected
            );
        }
        for specifier in [
            "react",
            "node:fs",
            "https://example.com/a.js",
            "virtual:test",
            "../../../outside",
        ] {
            assert!(resolver
                .unresolved_file_candidates(specifier, &importer)
                .is_empty());
        }
    }
}
