//! Actual generated-app CLI acceptance. Explicitly execute; never skip missing tools.
use ferrite_e2e::{Browser, BrowserKind, LaunchOptions};
use std::path::{Path, PathBuf};
use std::time::Duration;

fn cli() -> PathBuf {
    std::env::var_os("FERRITE_CLI_PATH")
        .map(PathBuf::from)
        .expect("set FERRITE_CLI_PATH to the freshly built Ferrite CLI")
        .canonicalize()
        .unwrap()
}
async fn command(binary: &Path, root: &Path, args: &[&str], node_enabled: bool) -> String {
    let output = tokio::process::Command::new(binary)
        .args(args)
        .current_dir(root)
        .env(
            "PATH",
            if node_enabled {
                std::env::var_os("PATH").unwrap_or_default()
            } else {
                std::ffi::OsString::new()
            },
        )
        .kill_on_drop(true)
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{args:?}: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[tokio::test]
#[ignore = "requires freshly built CLI and registry packages"]
async fn configured_react_selection_matches_inspect_and_transform() {
    let binary = cli();
    let project = ferrite_test::TempProject::new(&[]);
    let destination = project.root.join("app");
    command(
        &binary,
        &project.root,
        &[
            "create",
            destination.to_str().unwrap(),
            "--framework",
            "react",
            "--language",
            "js",
        ],
        false,
    )
    .await;
    let config_path = destination.join("ferrite.toml");
    let config = std::fs::read_to_string(&config_path).unwrap();
    let inspected: serde_json::Value =
        serde_json::from_str(&command(&binary, &destination, &["inspect", "--json"], false).await)
            .unwrap();
    let names = inspected["plugins"].as_array().unwrap();
    assert_eq!(
        names
            .iter()
            .filter(|name| **name == "ferrite:react-refresh")
            .count(),
        1
    );
    assert!(!names.iter().any(|name| *name == "ferrite:react"));
    assert_eq!(inspected["jsxOwnership"][0]["status"], "selected");
    assert_eq!(
        inspected["jsxOwnership"][0]["selection"],
        "explicit-framework"
    );
    let transformed = command(&binary, &destination, &["transform", "src/App.jsx"], false).await;
    assert_eq!(
        transformed
            .matches("createSignatureFunctionForTransform")
            .count(),
        1,
        "configured React must run one instrumentation pass"
    );
    std::fs::write(
        &config_path,
        config.replace("refresh = true", "refresh = false"),
    )
    .unwrap();
    let report: serde_json::Value =
        serde_json::from_str(&command(&binary, &destination, &["doctor", "--json"], false).await)
            .unwrap();
    let react = report["frameworks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["framework"] == "react")
        .unwrap();
    assert_eq!(react["updates"], "full-reload");
    assert_eq!(report["jsx_ownership"][0]["status"], "selected");
    let transformed = command(&binary, &destination, &["transform", "src/App.jsx"], false).await;
    assert!(!transformed.contains("createSignatureFunctionForTransform"));
    std::fs::write(
        &config_path,
        config.replace("enabled = [\"react\"]", "enabled = []"),
    )
    .unwrap();
    let inspected: serde_json::Value =
        serde_json::from_str(&command(&binary, &destination, &["inspect", "--json"], false).await)
            .unwrap();
    assert!(!inspected["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .any(|name| *name == "ferrite:react-refresh"));
    assert_eq!(inspected["jsxOwnership"][0]["status"], "unowned");
    let output = tokio::process::Command::new(&binary)
        .args(["transform", "src/App.jsx"])
        .current_dir(&destination)
        .env("PATH", "")
        .output()
        .await
        .unwrap();
    assert!(!output.status.success());
    let diagnostic = String::from_utf8(output.stderr).unwrap();
    assert!(
        diagnostic.contains("JSX has no enabled framework owner"),
        "{diagnostic}"
    );
}

struct FixtureRegistry(tokio::task::JoinHandle<()>);
impl Drop for FixtureRegistry {
    fn drop(&mut self) {
        self.0.abort();
    }
}
async fn fixture_registry(directory: &str) -> (FixtureRegistry, String) {
    use axum::{body::Body, response::Response, Router};
    let root = std::fs::canonicalize(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(directory),
    )
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = Router::new().fallback(move |uri: axum::http::Uri| {
        let root = root.clone();
        async move {
            let mut path = root.clone();
            let mut valid = true;
            for component in Path::new(uri.path().trim_start_matches('/')).components() {
                match component {
                    std::path::Component::Normal(part) => path.push(part),
                    std::path::Component::CurDir => {}
                    _ => valid = false,
                }
            }
            if valid {
                if let Ok(canonical) = tokio::fs::canonicalize(&path).await {
                    if canonical.starts_with(&root) {
                        if let Ok(bytes) = tokio::fs::read(&canonical).await {
                            return Response::new(Body::from(bytes));
                        }
                    }
                }
            }
            Response::builder().status(404).body(Body::empty()).unwrap()
        }
    });
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (FixtureRegistry(server), format!("http://127.0.0.1:{port}"))
}

#[tokio::test]
#[ignore = "requires freshly built FERRITE_CLI_PATH and real Chromium"]
async fn chromium_react_offline_fixture_build_and_preview() {
    let binary = cli();
    let (_registry, registry) = fixture_registry("react-registry").await;
    let project = ferrite_test::TempProject::new(&[]);
    let destination = project.root.join("app");
    command(
        &binary,
        &project.root,
        &[
            "create",
            destination.to_str().unwrap(),
            "--framework",
            "react",
            "--language",
            "ts",
            "--rendering",
            "client",
            "--compiler-host",
            "native",
            "--no-install",
        ],
        false,
    )
    .await;
    let lock = include_str!("fixtures/react.lock").replace("https://registry.npmjs.org", &registry);
    std::fs::write(destination.join("ferrite.lock"), lock).unwrap();
    command(
        &binary,
        &destination,
        &["install", "--frozen-lockfile"],
        false,
    )
    .await;
    let inspected: serde_json::Value =
        serde_json::from_str(&command(&binary, &destination, &["inspect", "--json"], false).await)
            .unwrap();
    assert_eq!(inspected["compilerHosts"][0]["framework"], "react");
    assert_eq!(inspected["compilerHosts"][0]["execution"], "rust");
    assert_eq!(inspected["compilerHosts"][0]["externalNodeRequired"], false);
    command(&binary, &destination, &["build"], false).await;
    let executable =
        ferrite_e2e::find_chromium(None).expect("offline React acceptance requires real Chromium");
    let browser = Browser::launch(
        LaunchOptions::default()
            .browser(BrowserKind::Chromium)
            .executable(executable),
    )
    .await
    .unwrap();
    let (mut preview, url) = server(&binary, &destination, "preview", false).await;
    let page = browser.new_page().await.unwrap();
    page.goto(&url).await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'count: 0'",
        Duration::from_secs(10),
    )
    .await
    .unwrap_or_else(|error| {
        panic!(
            "offline React preview: {error}; {:?}; {:?}",
            page.page_errors(),
            page.console_messages()
        )
    });
    page.locator("#counter").click().await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'count: 1'",
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    preview.kill().await.unwrap();
    preview.wait().await.unwrap();
    browser.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires freshly built FERRITE_CLI_PATH and real Chromium"]
async fn chromium_react_offline_fixture_dev_refresh_preserves_state() {
    let binary = cli();
    let (_registry, registry) = fixture_registry("react-registry").await;
    let project = ferrite_test::TempProject::new(&[]);
    let destination = project.root.join("app");
    command(
        &binary,
        &project.root,
        &[
            "create",
            destination.to_str().unwrap(),
            "--framework",
            "react",
            "--language",
            "ts",
            "--rendering",
            "client",
            "--no-install",
        ],
        false,
    )
    .await;
    let lock = include_str!("fixtures/react.lock").replace("https://registry.npmjs.org", &registry);
    std::fs::write(destination.join("ferrite.lock"), lock).unwrap();
    command(
        &binary,
        &destination,
        &["install", "--frozen-lockfile"],
        false,
    )
    .await;

    let executable = ferrite_e2e::find_chromium(None)
        .expect("offline React refresh acceptance requires real Chromium");
    let browser = Browser::launch(
        LaunchOptions::default()
            .browser(BrowserKind::Chromium)
            .executable(executable),
    )
    .await
    .unwrap();
    let (mut dev, url) = server(&binary, &destination, "dev", false).await;
    let page = browser.new_page().await.unwrap();
    page.goto(&url).await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'count: 0'",
        Duration::from_secs(15),
    )
    .await
    .unwrap_or_else(|error| {
        panic!(
            "offline React dev initial render: {error}; {:?}; {:?}",
            page.page_errors(),
            page.console_messages()
        )
    });
    page.locator("#counter").click().await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'count: 1'",
        Duration::from_secs(10),
    )
    .await
    .unwrap();

    let component = destination.join("src/App.tsx");
    let source = std::fs::read_to_string(&component).unwrap();
    let changed = source
        .replace("setCount(count + 1)", "setCount(count + 2)")
        .replace("count: {count}", "edited count: {count}");
    assert_ne!(changed, source);
    std::fs::write(&component, &changed).unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'edited count: 1'",
        Duration::from_secs(15),
    )
    .await
    .unwrap_or_else(|error| {
        panic!(
            "offline React refresh did not preserve state: {error}; {:?}; {:?}",
            page.page_errors(),
            page.console_messages()
        )
    });
    page.locator("#counter").click().await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'edited count: 3'",
        Duration::from_secs(10),
    )
    .await
    .unwrap();

    let hook_changed = changed
        .replace(
            "import { useState } from 'react';",
            "import { useEffect, useState } from 'react';",
        )
        .replace(
            "const [count, setCount] = useState<number>(0);",
            "const [count, setCount] = useState<number>(0);\n  useEffect(() => {}, [count]);",
        );
    assert_ne!(hook_changed, changed);
    page.evaluate::<bool>("window.__refresh_marker = true")
        .await
        .unwrap();
    std::fs::write(&component, &hook_changed).unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'edited count: 0' && window.__refresh_marker === true",
        Duration::from_secs(15),
    )
    .await
    .unwrap_or_else(|error| {
        panic!(
            "offline React hook-signature refresh did not reset in place: {error}; {:?}; {:?}",
            page.page_errors(),
            page.console_messages()
        )
    });
    page.locator("#counter").click().await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'edited count: 2'",
        Duration::from_secs(10),
    )
    .await
    .unwrap();

    std::fs::write(
        &component,
        format!("{hook_changed}\nexport const answer = 42;\n"),
    )
    .unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'edited count: 0' && window.__refresh_marker === undefined",
        Duration::from_secs(15),
    )
    .await
    .unwrap_or_else(|error| {
        panic!(
            "offline React unsafe export boundary did not reload: {error}; {:?}; {:?}",
            page.page_errors(),
            page.console_messages()
        )
    });
    assert!(page.page_errors().is_empty(), "{:?}", page.page_errors());

    dev.kill().await.unwrap();
    dev.wait().await.unwrap();
    browser.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires freshly built FERRITE_CLI_PATH and real Chromium"]
async fn chromium_react_offline_fixture_ssr_build_and_preview() {
    let binary = cli();
    let (_registry, registry) = fixture_registry("react-registry").await;
    let project = ferrite_test::TempProject::new(&[]);
    let destination = project.root.join("app");
    command(
        &binary,
        &project.root,
        &[
            "create",
            destination.to_str().unwrap(),
            "--framework",
            "react",
            "--language",
            "ts",
            "--rendering",
            "ssr",
            "--ssr-runtime",
            "rquickjs",
            "--no-install",
        ],
        false,
    )
    .await;
    let lock = include_str!("fixtures/react.lock").replace("https://registry.npmjs.org", &registry);
    std::fs::write(destination.join("ferrite.lock"), lock).unwrap();
    command(
        &binary,
        &destination,
        &["install", "--frozen-lockfile"],
        false,
    )
    .await;
    let inspected: serde_json::Value =
        serde_json::from_str(&command(&binary, &destination, &["inspect", "--json"], false).await)
            .unwrap();
    assert_eq!(inspected["compilerHosts"][0]["framework"], "react");
    assert_eq!(inspected["compilerHosts"][0]["execution"], "rust");
    assert_eq!(inspected["compilerHosts"][0]["externalNodeRequired"], false);
    command(&binary, &destination, &["build"], false).await;
    assert!(destination.join("dist/server/renderer.json").exists());
    assert!(std::fs::read_dir(destination.join("dist/server/assets"))
        .unwrap()
        .any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("entry-server-")));

    let executable = ferrite_e2e::find_chromium(None)
        .expect("offline React SSR acceptance requires real Chromium");
    let browser = Browser::launch(
        LaunchOptions::default()
            .browser(BrowserKind::Chromium)
            .executable(executable),
    )
    .await
    .unwrap();
    let (mut preview, url) = server(&binary, &destination, "preview", false).await;
    let page = browser.new_page().await.unwrap();
    page.goto(&url).await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'count: 0' && getComputedStyle(document.querySelector('#counter')).color === 'rgb(128, 0, 0)'",
        Duration::from_secs(15),
    )
    .await
    .unwrap_or_else(|error| {
        panic!(
            "offline React SSR preview: {error}; {:?}; {:?}",
            page.page_errors(),
            page.console_messages()
        )
    });
    page.locator("#counter").click().await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'count: 1'",
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    assert!(page.page_errors().is_empty(), "{:?}", page.page_errors());
    preview.kill().await.unwrap();
    preview.wait().await.unwrap();
    browser.close().await.unwrap();
}
#[tokio::test]
#[ignore = "requires freshly built FERRITE_CLI_PATH and real Chromium"]
async fn chromium_react_offline_fixture_streaming_ssr_build_and_preview() {
    let binary = cli();
    let (_registry, registry) = fixture_registry("react-registry").await;
    let project = ferrite_test::TempProject::new(&[]);
    let destination = project.root.join("app");
    command(
        &binary,
        &project.root,
        &[
            "create",
            destination.to_str().unwrap(),
            "--framework",
            "react",
            "--language",
            "ts",
            "--rendering",
            "ssr",
            "--ssr-runtime",
            "rquickjs",
            "--no-install",
        ],
        false,
    )
    .await;
    let lock = include_str!("fixtures/react.lock").replace("https://registry.npmjs.org", &registry);
    std::fs::write(destination.join("ferrite.lock"), lock).unwrap();
    command(
        &binary,
        &destination,
        &["install", "--frozen-lockfile"],
        false,
    )
    .await;
    std::fs::write(
        destination.join("src/entry-server.tsx"),
        "import { renderToReadableStream } from 'react-dom/server.edge';\nimport App from './App';\nexport function render() { return renderToReadableStream(<App />); }\n",
    )
    .unwrap();
    let config_path = destination.join("ferrite.toml");
    let old_config = std::fs::read_to_string(&config_path).unwrap();
    let config = old_config.replace("[ssr]\nentry", "[ssr]\nstreaming = true\nentry");
    assert_ne!(config, old_config);
    std::fs::write(config_path, config).unwrap();
    let inspected: serde_json::Value =
        serde_json::from_str(&command(&binary, &destination, &["inspect", "--json"], false).await)
            .unwrap();
    assert_eq!(inspected["compilerHosts"][0]["framework"], "react");
    assert_eq!(inspected["compilerHosts"][0]["execution"], "rust");
    assert_eq!(inspected["compilerHosts"][0]["externalNodeRequired"], false);
    command(&binary, &destination, &["build"], false).await;
    assert!(destination.join("dist/server/renderer.json").exists());
    assert!(std::fs::read_dir(destination.join("dist/server/assets"))
        .unwrap()
        .any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("entry-server-")));

    let executable = ferrite_e2e::find_chromium(None)
        .expect("offline React SSR acceptance requires real Chromium");
    let browser = Browser::launch(
        LaunchOptions::default()
            .browser(BrowserKind::Chromium)
            .executable(executable),
    )
    .await
    .unwrap();
    let (mut preview, url) = server(&binary, &destination, "preview", false).await;
    let page = browser.new_page().await.unwrap();
    page.goto(&url).await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'count: 0' && getComputedStyle(document.querySelector('#counter')).color === 'rgb(128, 0, 0)'",
        Duration::from_secs(15),
    )
    .await
    .unwrap_or_else(|error| {
        panic!(
            "offline React SSR preview: {error}; {:?}; {:?}",
            page.page_errors(),
            page.console_messages()
        )
    });
    page.locator("#counter").click().await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'count: 1'",
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    assert!(page.page_errors().is_empty(), "{:?}", page.page_errors());
    preview.kill().await.unwrap();
    preview.wait().await.unwrap();
    browser.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires freshly built FERRITE_CLI_PATH and real Chromium"]
async fn chromium_vue_embedded_offline_fixture_ssr_build_and_preview() {
    let binary = cli();
    let (_registry, registry) = fixture_registry("vue-registry").await;
    let project = ferrite_test::TempProject::new(&[]);
    let destination = project.root.join("app");
    command(
        &binary,
        &project.root,
        &[
            "create",
            destination.to_str().unwrap(),
            "--framework",
            "vue",
            "--language",
            "ts",
            "--rendering",
            "ssr",
            "--ssr-runtime",
            "rquickjs",
            "--no-install",
        ],
        false,
    )
    .await;
    assert!(std::fs::read_to_string(destination.join("ferrite.toml"))
        .unwrap()
        .contains("compiler_host = \"embedded\""));
    let component_path = destination.join("src/App.vue");
    let component = std::fs::read_to_string(&component_path).unwrap();
    std::fs::write(
        &component_path,
        component
            .replace("import { ref }", "import { ref, useCssModule }")
            .replace(
                "</script>",
                "const classes = useCssModule('accents');\n</script>",
            )
            .replace("id=\"counter\"", "id=\"counter\" :class=\"[classes.accent, classes.café]\"")
            + "\n<style module=\"accents\">.accent { background-color: rgb(0, 128, 0); } .café { border-style: solid; } [data-x=\\[] .café { border-width: 1px; } .accent::before { content: \"\\2192\"; }</style>\n<style>.escaped\\{literal { visibility: visible; }</style>\n",
    )
    .unwrap();
    let lock = include_str!("fixtures/vue.lock").replace("https://registry.npmjs.org", &registry);
    std::fs::write(destination.join("ferrite.lock"), lock).unwrap();
    command(
        &binary,
        &destination,
        &["install", "--frozen-lockfile"],
        false,
    )
    .await;
    std::fs::remove_file(
        destination.join(
            ".ferrite/npm/packages/@vue/compiler-sfc@3.5.22/dist/compiler-sfc.esm-browser.js",
        ),
    )
    .unwrap();
    let inspected: serde_json::Value =
        serde_json::from_str(&command(&binary, &destination, &["inspect", "--json"], false).await)
            .unwrap();
    assert_eq!(inspected["compilerHosts"][0]["framework"], "vue");
    assert_eq!(
        inspected["compilerHosts"][0]["execution"],
        "embedded-rquickjs"
    );
    assert_eq!(inspected["compilerHosts"][0]["externalNodeRequired"], false);
    command(&binary, &destination, &["build"], false).await;
    assert!(destination.join("dist/server/renderer.json").exists());
    assert!(std::fs::read_dir(destination.join("dist/server/assets"))
        .unwrap()
        .any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("entry-server-")));
    let assets = std::fs::read_dir(destination.join("dist/assets")).unwrap();
    assert!(assets.flatten().any(|entry| {
        entry
            .file_type()
            .map(|kind| kind.is_file())
            .unwrap_or(false)
            && entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "js")
            && std::fs::read_to_string(entry.path()).is_ok_and(|code| code.contains("_café_"))
    }));
    let executable =
        ferrite_e2e::find_chromium(None).expect("offline Vue acceptance requires real Chromium");
    let browser = Browser::launch(
        LaunchOptions::default()
            .browser(BrowserKind::Chromium)
            .executable(executable),
    )
    .await
    .unwrap();
    let (mut preview, url) = server(&binary, &destination, "preview", false).await;
    let page = browser.new_page().await.unwrap();
    page.goto(&url).await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'count: 0' && getComputedStyle(document.querySelector('#counter')).backgroundColor === 'rgb(0, 128, 0)'",
        Duration::from_secs(10),
    )
    .await
    .unwrap_or_else(|error| {
        panic!(
            "offline embedded Vue preview: {error}; {:?}; {:?}",
            page.page_errors(),
            page.console_messages()
        )
    });
    page.locator("#counter").click().await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'count: 1'",
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    preview.kill().await.unwrap();
    preview.wait().await.unwrap();
    browser.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires freshly built FERRITE_CLI_PATH and real Chromium"]
async fn chromium_vue_native_offline_fixture_ssr_build_and_preview() {
    let binary = cli();
    let (_registry, registry) = fixture_registry("vue-registry").await;
    let project = ferrite_test::TempProject::new(&[]);
    let destination = project.root.join("app");
    command(
        &binary,
        &project.root,
        &[
            "create",
            destination.to_str().unwrap(),
            "--framework",
            "vue",
            "--language",
            "ts",
            "--compiler-host",
            "rust",
            "--rendering",
            "ssr",
            "--ssr-runtime",
            "rquickjs",
            "--no-install",
        ],
        false,
    )
    .await;
    assert!(std::fs::read_to_string(destination.join("ferrite.toml"))
        .unwrap()
        .contains("compiler_host = \"rust\""));
    let component_path = destination.join("src/App.vue");
    let component = std::fs::read_to_string(&component_path).unwrap();
    std::fs::write(
        &component_path,
        component
            .replace("import { ref }", "import { ref, useCssModule }")
            .replace(
                "</script>",
                "const classes = useCssModule('accents');\n</script>",
            )
            .replace("id=\"counter\"", "id=\"counter\" :class=\"[classes.accent, classes.café]\"")
            + "\n<style module=\"accents\">.accent { background-color: rgb(0, 128, 0); } .café { border-style: solid; } [data-x=\\[] .café { border-width: 1px; } .accent::before { content: \"\\2192\"; }</style>\n<style>.escaped\\{literal { visibility: visible; }</style>\n",
    )
    .unwrap();
    let lock = include_str!("fixtures/vue.lock").replace("https://registry.npmjs.org", &registry);
    std::fs::write(destination.join("ferrite.lock"), lock).unwrap();
    command(
        &binary,
        &destination,
        &["install", "--frozen-lockfile"],
        false,
    )
    .await;
    std::fs::remove_file(
        destination.join(
            ".ferrite/npm/packages/@vue/compiler-sfc@3.5.22/dist/compiler-sfc.esm-browser.js",
        ),
    )
    .unwrap();
    let inspected: serde_json::Value =
        serde_json::from_str(&command(&binary, &destination, &["inspect", "--json"], false).await)
            .unwrap();
    assert_eq!(inspected["compilerHosts"][0]["framework"], "vue");
    assert_eq!(inspected["compilerHosts"][0]["execution"], "rust");
    assert_eq!(inspected["compilerHosts"][0]["externalNodeRequired"], false);
    command(&binary, &destination, &["build"], false).await;
    assert!(destination.join("dist/server/renderer.json").exists());
    assert!(std::fs::read_dir(destination.join("dist/server/assets"))
        .unwrap()
        .any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("entry-server-")));
    let assets = std::fs::read_dir(destination.join("dist/assets")).unwrap();
    assert!(assets.flatten().any(|entry| {
        entry
            .file_type()
            .map(|kind| kind.is_file())
            .unwrap_or(false)
            && entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "js")
            && std::fs::read_to_string(entry.path()).is_ok_and(|code| code.contains("café_"))
    }));
    let executable =
        ferrite_e2e::find_chromium(None).expect("offline Vue acceptance requires real Chromium");
    let browser = Browser::launch(
        LaunchOptions::default()
            .browser(BrowserKind::Chromium)
            .executable(executable),
    )
    .await
    .unwrap();
    let (mut preview, url) = server(&binary, &destination, "preview", false).await;
    let page = browser.new_page().await.unwrap();
    page.goto(&url).await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'count: 0' && getComputedStyle(document.querySelector('#counter')).backgroundColor === 'rgb(0, 128, 0)'",
        Duration::from_secs(10),
    )
    .await
    .unwrap_or_else(|error| {
        panic!(
            "offline native Vue preview: {error}; {:?}; {:?}",
            page.page_errors(),
            page.console_messages()
        )
    });
    page.locator("#counter").click().await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'count: 1'",
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    preview.kill().await.unwrap();
    preview.wait().await.unwrap();
    browser.close().await.unwrap();
}
#[tokio::test]
#[ignore = "requires freshly built FERRITE_CLI_PATH and real Chromium"]
async fn chromium_vue_embedded_offline_fixture_streaming_ssr_build_and_preview() {
    let binary = cli();
    let (_registry, registry) = fixture_registry("vue-registry").await;
    let project = ferrite_test::TempProject::new(&[]);
    let destination = project.root.join("app");
    command(
        &binary,
        &project.root,
        &[
            "create",
            destination.to_str().unwrap(),
            "--framework",
            "vue",
            "--language",
            "ts",
            "--rendering",
            "ssr",
            "--ssr-runtime",
            "rquickjs",
            "--no-install",
        ],
        false,
    )
    .await;
    assert!(std::fs::read_to_string(destination.join("ferrite.toml"))
        .unwrap()
        .contains("compiler_host = \"embedded\""));
    let component_path = destination.join("src/App.vue");
    let component = std::fs::read_to_string(&component_path).unwrap();
    std::fs::write(
        &component_path,
        component
            .replace("import { ref }", "import { ref, useCssModule }")
            .replace(
                "</script>",
                "const classes = useCssModule('accents');\n</script>",
            )
            .replace("id=\"counter\"", "id=\"counter\" :class=\"[classes.accent, classes.café]\"")
            + "\n<style module=\"accents\">.accent { background-color: rgb(0, 128, 0); } .café { border-style: solid; } [data-x=\\[] .café { border-width: 1px; } .accent::before { content: \"\\2192\"; }</style>\n<style>.escaped\\{literal { visibility: visible; }</style>\n",
    )
    .unwrap();
    let lock = include_str!("fixtures/vue.lock").replace("https://registry.npmjs.org", &registry);
    std::fs::write(destination.join("ferrite.lock"), lock).unwrap();
    command(
        &binary,
        &destination,
        &["install", "--frozen-lockfile"],
        false,
    )
    .await;
    std::fs::remove_file(
        destination.join(
            ".ferrite/npm/packages/@vue/compiler-sfc@3.5.22/dist/compiler-sfc.esm-browser.js",
        ),
    )
    .unwrap();
    std::fs::write(
        destination.join("src/entry-server.ts"),
        "import { createSSRApp } from 'vue';\nimport { renderToWebStream } from 'vue/server-renderer';\nimport App from './App.vue';\nexport function render() { return renderToWebStream(createSSRApp(App)); }\n",
    )
    .unwrap();
    let config_path = destination.join("ferrite.toml");
    let old_config = std::fs::read_to_string(&config_path).unwrap();
    let config = old_config.replace("[ssr]\nentry", "[ssr]\nstreaming = true\nentry");
    assert_ne!(config, old_config);
    std::fs::write(config_path, config).unwrap();
    let inspected: serde_json::Value =
        serde_json::from_str(&command(&binary, &destination, &["inspect", "--json"], false).await)
            .unwrap();
    assert_eq!(inspected["compilerHosts"][0]["framework"], "vue");
    assert_eq!(
        inspected["compilerHosts"][0]["execution"],
        "embedded-rquickjs"
    );
    assert_eq!(inspected["compilerHosts"][0]["externalNodeRequired"], false);
    command(&binary, &destination, &["build"], false).await;
    assert!(destination.join("dist/server/renderer.json").exists());
    assert!(std::fs::read_dir(destination.join("dist/server/assets"))
        .unwrap()
        .any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("entry-server-")));
    let assets = std::fs::read_dir(destination.join("dist/assets")).unwrap();
    assert!(assets.flatten().any(|entry| {
        entry
            .file_type()
            .map(|kind| kind.is_file())
            .unwrap_or(false)
            && entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "js")
            && std::fs::read_to_string(entry.path()).is_ok_and(|code| code.contains("_café_"))
    }));
    let executable =
        ferrite_e2e::find_chromium(None).expect("offline Vue acceptance requires real Chromium");
    let browser = Browser::launch(
        LaunchOptions::default()
            .browser(BrowserKind::Chromium)
            .executable(executable),
    )
    .await
    .unwrap();
    let (mut preview, url) = server(&binary, &destination, "preview", false).await;
    let page = browser.new_page().await.unwrap();
    page.goto(&url).await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'count: 0' && getComputedStyle(document.querySelector('#counter')).backgroundColor === 'rgb(0, 128, 0)'",
        Duration::from_secs(10),
    )
    .await
    .unwrap_or_else(|error| {
        panic!(
            "offline embedded Vue preview: {error}; {:?}; {:?}",
            page.page_errors(),
            page.console_messages()
        )
    });
    page.locator("#counter").click().await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'count: 1'",
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    preview.kill().await.unwrap();
    preview.wait().await.unwrap();
    browser.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires freshly built FERRITE_CLI_PATH and real Chromium"]
async fn chromium_svelte_embedded_offline_fixture_dev_hmr() {
    let binary = cli();
    let (_registry, registry) = fixture_registry("svelte-registry").await;
    let project = ferrite_test::TempProject::new(&[]);
    let destination = project.root.join("app");
    command(
        &binary,
        &project.root,
        &[
            "create",
            destination.to_str().unwrap(),
            "--framework",
            "svelte",
            "--language",
            "ts",
            "--rendering",
            "client",
            "--no-install",
        ],
        false,
    )
    .await;
    let lock =
        include_str!("fixtures/svelte.lock").replace("https://registry.npmjs.org", &registry);
    std::fs::write(destination.join("ferrite.lock"), lock).unwrap();
    command(
        &binary,
        &destination,
        &["install", "--frozen-lockfile"],
        false,
    )
    .await;

    let executable = ferrite_e2e::find_chromium(None)
        .expect("offline Svelte dev acceptance requires real Chromium");
    let browser = Browser::launch(
        LaunchOptions::default()
            .browser(BrowserKind::Chromium)
            .executable(executable),
    )
    .await
    .unwrap();
    let (mut dev, url) = server(&binary, &destination, "dev", false).await;
    let page = browser.new_page().await.unwrap();
    page.goto(&url).await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'count: 0' && getComputedStyle(document.querySelector('#counter')).color === 'rgb(128, 0, 0)'",
        Duration::from_secs(30),
    )
    .await
    .unwrap_or_else(|error| {
        panic!(
            "offline embedded Svelte dev initial render: {error}; {:?}; {:?}",
            page.page_errors(),
            page.console_messages()
        )
    });
    page.locator("#counter").click().await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'count: 1'",
        Duration::from_secs(10),
    )
    .await
    .unwrap();

    let component = destination.join("src/App.svelte");
    let source = std::fs::read_to_string(&component).unwrap();
    let changed = source
        .replace("count += 1", "count += 2")
        .replace("count: {count}", "edited count: {count}")
        .replace("rgb(128, 0, 0)", "rgb(0, 0, 128)");
    assert_ne!(changed, source);
    std::fs::write(&component, &changed).unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'edited count: 0' && getComputedStyle(document.querySelector('#counter')).color === 'rgb(0, 0, 128)'",
        Duration::from_secs(30),
    )
    .await
    .unwrap_or_else(|error| {
        panic!(
            "offline embedded Svelte HMR update: {error}; {:?}; {:?}",
            page.page_errors(),
            page.console_messages()
        )
    });
    page.locator("#counter").click().await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'edited count: 2'",
        Duration::from_secs(10),
    )
    .await
    .unwrap();

    std::fs::write(
        &component,
        "<script lang='ts'>const broken: number = ;</script><button>broken</button>",
    )
    .unwrap();
    page.wait_for_function(
        "document.querySelector('#ferrite-error-overlay')?.textContent.length > 0",
        Duration::from_secs(30),
    )
    .await
    .unwrap_or_else(|error| {
        panic!(
            "offline embedded Svelte error overlay: {error}; {:?}; {:?}",
            page.page_errors(),
            page.console_messages()
        )
    });
    let overlay: String = page
        .evaluate("document.querySelector('#ferrite-error-overlay').textContent")
        .await
        .unwrap();
    assert!(overlay.contains("App.svelte"), "{overlay}");

    let recovered = changed.replace("<button", "<button data-recovered=\"yes\"");
    std::fs::write(&component, recovered).unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.dataset.recovered === 'yes' && document.querySelector('#counter')?.textContent === 'edited count: 0'",
        Duration::from_secs(30),
    )
    .await
    .unwrap_or_else(|error| {
        panic!(
            "offline embedded Svelte HMR recovery: {error}; {:?}; {:?}",
            page.page_errors(),
            page.console_messages()
        )
    });

    dev.kill().await.unwrap();
    dev.wait().await.unwrap();
    browser.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires freshly built FERRITE_CLI_PATH and real Chromium"]
async fn chromium_svelte_embedded_offline_fixture_ssr_build_and_preview() {
    let binary = cli();
    let (_registry, registry) = fixture_registry("svelte-registry").await;
    let project = ferrite_test::TempProject::new(&[]);
    let destination = project.root.join("app");
    command(
        &binary,
        &project.root,
        &[
            "create",
            destination.to_str().unwrap(),
            "--framework",
            "svelte",
            "--language",
            "ts",
            "--rendering",
            "ssr",
            "--ssr-runtime",
            "rquickjs",
            "--no-install",
        ],
        false,
    )
    .await;
    assert!(std::fs::read_to_string(destination.join("ferrite.toml"))
        .unwrap()
        .contains("compiler_host = \"embedded\""));
    let lock =
        include_str!("fixtures/svelte.lock").replace("https://registry.npmjs.org", &registry);
    std::fs::write(destination.join("ferrite.lock"), lock).unwrap();
    command(
        &binary,
        &destination,
        &["install", "--frozen-lockfile"],
        false,
    )
    .await;
    std::fs::remove_file(destination.join(".ferrite/npm/packages/svelte@5.39.6/compiler/index.js"))
        .unwrap();
    let inspected: serde_json::Value =
        serde_json::from_str(&command(&binary, &destination, &["inspect", "--json"], false).await)
            .unwrap();
    assert_eq!(inspected["compilerHosts"][0]["framework"], "svelte");
    assert_eq!(
        inspected["compilerHosts"][0]["execution"],
        "embedded-rquickjs"
    );
    assert_eq!(inspected["compilerHosts"][0]["externalNodeRequired"], false);
    command(&binary, &destination, &["build"], false).await;
    assert!(destination.join("dist/server/renderer.json").exists());
    assert!(std::fs::read_dir(destination.join("dist/server/assets"))
        .unwrap()
        .any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("entry-server-")));
    let executable =
        ferrite_e2e::find_chromium(None).expect("offline Svelte acceptance requires real Chromium");
    let browser = Browser::launch(
        LaunchOptions::default()
            .browser(BrowserKind::Chromium)
            .executable(executable),
    )
    .await
    .unwrap();
    let (mut preview, url) = server(&binary, &destination, "preview", false).await;
    let page = browser.new_page().await.unwrap();
    page.goto(&url).await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'count: 0' && getComputedStyle(document.querySelector('#counter')).color === 'rgb(128, 0, 0)'",
        Duration::from_secs(10),
    )
    .await
    .unwrap_or_else(|error| {
        panic!(
            "offline embedded Svelte preview: {error}; {:?}; {:?}",
            page.page_errors(),
            page.console_messages()
        )
    });
    page.locator("#counter").click().await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'count: 1'",
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    preview.kill().await.unwrap();
    preview.wait().await.unwrap();
    browser.close().await.unwrap();
}
#[tokio::test]
#[ignore = "requires freshly built FERRITE_CLI_PATH and real Chromium"]
async fn chromium_svelte_embedded_offline_fixture_streamed_output_ssr_build_and_preview() {
    let binary = cli();
    let (_registry, registry) = fixture_registry("svelte-registry").await;
    let project = ferrite_test::TempProject::new(&[]);
    let destination = project.root.join("app");
    command(
        &binary,
        &project.root,
        &[
            "create",
            destination.to_str().unwrap(),
            "--framework",
            "svelte",
            "--language",
            "ts",
            "--rendering",
            "ssr",
            "--ssr-runtime",
            "rquickjs",
            "--no-install",
        ],
        false,
    )
    .await;
    assert!(std::fs::read_to_string(destination.join("ferrite.toml"))
        .unwrap()
        .contains("compiler_host = \"embedded\""));
    let lock =
        include_str!("fixtures/svelte.lock").replace("https://registry.npmjs.org", &registry);
    std::fs::write(destination.join("ferrite.lock"), lock).unwrap();
    command(
        &binary,
        &destination,
        &["install", "--frozen-lockfile"],
        false,
    )
    .await;
    std::fs::remove_file(destination.join(".ferrite/npm/packages/svelte@5.39.6/compiler/index.js"))
        .unwrap();
    // Svelte 5.39.6 has asynchronous SSR but no public progressive stream API.
    // Exercise Ferrite's streaming transport with the completed framework output.
    std::fs::write(
        destination.join("src/entry-server.ts"),
        "import { render as renderComponent } from 'svelte/server';\nimport App from './App.svelte';\nasync function* body() { yield renderComponent(App).body; }\nexport function render() { return body(); }\n",
    )
    .unwrap();
    let config_path = destination.join("ferrite.toml");
    let old_config = std::fs::read_to_string(&config_path).unwrap();
    let config = old_config.replace("[ssr]\nentry", "[ssr]\nstreaming = true\nentry");
    assert_ne!(config, old_config);
    std::fs::write(config_path, config).unwrap();
    let inspected: serde_json::Value =
        serde_json::from_str(&command(&binary, &destination, &["inspect", "--json"], false).await)
            .unwrap();
    assert_eq!(inspected["compilerHosts"][0]["framework"], "svelte");
    assert_eq!(
        inspected["compilerHosts"][0]["execution"],
        "embedded-rquickjs"
    );
    assert_eq!(inspected["compilerHosts"][0]["externalNodeRequired"], false);
    command(&binary, &destination, &["build"], false).await;
    assert!(destination.join("dist/server/renderer.json").exists());
    assert!(std::fs::read_dir(destination.join("dist/server/assets"))
        .unwrap()
        .any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("entry-server-")));
    let executable =
        ferrite_e2e::find_chromium(None).expect("offline Svelte acceptance requires real Chromium");
    let browser = Browser::launch(
        LaunchOptions::default()
            .browser(BrowserKind::Chromium)
            .executable(executable),
    )
    .await
    .unwrap();
    let (mut preview, url) = server(&binary, &destination, "preview", false).await;
    let page = browser.new_page().await.unwrap();
    page.goto(&url).await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'count: 0' && getComputedStyle(document.querySelector('#counter')).color === 'rgb(128, 0, 0)'",
        Duration::from_secs(10),
    )
    .await
    .unwrap_or_else(|error| {
        panic!(
            "offline embedded Svelte preview: {error}; {:?}; {:?}",
            page.page_errors(),
            page.console_messages()
        )
    });
    page.locator("#counter").click().await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'count: 1'",
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    preview.kill().await.unwrap();
    preview.wait().await.unwrap();
    browser.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires freshly built FERRITE_CLI_PATH"]
async fn rust_only_inspect_reports_compiler_hosts() {
    let binary = cli();
    let project = ferrite_test::TempProject::new(&[]);
    async fn inspect(binary: &Path, project: &Path) -> serde_json::Value {
        serde_json::from_str::<serde_json::Value>(
            &command(binary, project, &["inspect", "--json"], false).await,
        )
        .unwrap()
    }
    let vanilla = inspect(&binary, &project.root).await;
    assert_eq!(vanilla["compilerHosts"][0]["framework"], "vanilla");
    assert_eq!(vanilla["compilerHosts"][0]["execution"], "rust");
    assert_eq!(vanilla["compilerHosts"][0]["externalNodeRequired"], false);

    std::fs::write(
        project.root.join("ferrite.toml"),
        "[framework]
enabled = ['react']
compiler_host = 'native'
",
    )
    .unwrap();
    let react = inspect(&binary, &project.root).await;
    assert_eq!(react["compilerHosts"][0]["framework"], "react");
    assert_eq!(react["compilerHosts"][0]["execution"], "rust");
    assert_eq!(react["compilerHosts"][0]["externalNodeRequired"], false);

    std::fs::write(
        project.root.join("ferrite.toml"),
        "[framework]
enabled = ['vue']
compiler_host = 'node'
",
    )
    .unwrap();
    let vue = inspect(&binary, &project.root).await;
    assert_eq!(vue["compilerHosts"][0]["framework"], "vue");
    assert_eq!(
        vue["compilerHosts"][0]["execution"],
        "external-node-process"
    );
    assert_eq!(vue["compilerHosts"][0]["externalNodeRequired"], true);
}

#[tokio::test]
#[ignore = "requires freshly built FERRITE_CLI_PATH"]
async fn jsx_ownership_cli_reports_package_conflicts() {
    let binary = cli();
    let project = ferrite_test::TempProject::new(&[
        (
            "package.json",
            r#"{"dependencies":{"react":"19","solid-js":"1"}}"#,
        ),
        (
            "ferrite.toml",
            "[react]\nruntime = 'classic'\nrefresh = false\n",
        ),
        ("src/App.jsx", "export const App = () => <div />;"),
        (
            "packages/widget/package.json",
            r#"{"peerDependencies":{"preact":"10"}}"#,
        ),
        (
            "packages/widget/view.tsx",
            "export const View = () => <div />;",
        ),
    ]);
    let inspected: serde_json::Value =
        serde_json::from_str(&command(&binary, &project.root, &["inspect", "--json"], false).await)
            .unwrap();
    assert_eq!(inspected["frameworkRegistrySchema"], 5);
    let rows = inspected["jsxOwnership"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().any(|row| row["status"] == "ambiguous"
        && row["declared_owners"] == serde_json::json!(["react", "solid-js"])));
    assert!(rows.iter().any(|row| row["status"] == "unavailable"
        && row["declared_owners"] == serde_json::json!(["preact"])));
    let output = tokio::process::Command::new(&binary)
        .args(["doctor", "--json"])
        .current_dir(&project.root)
        .env("PATH", "")
        .output()
        .await
        .unwrap();
    assert!(!output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["schema_version"], 5);
    assert_eq!(report["jsx_ownership"], inspected["jsxOwnership"]);
    assert!(report["issues"]
        .as_array()
        .unwrap()
        .iter()
        .any(|issue| issue["severity"] == "error"
            && issue["message"]
                .as_str()
                .unwrap()
                .contains("ambiguous native JSX ownership")));
    for (file, expected) in [
        ("src/App.jsx", "ambiguous"),
        ("packages/widget/view.tsx", "unavailable"),
    ] {
        let output = tokio::process::Command::new(&binary)
            .args(["transform", file])
            .current_dir(&project.root)
            .env("PATH", "")
            .output()
            .await
            .unwrap();
        assert!(!output.status.success());
        let diagnostic = String::from_utf8(output.stderr).unwrap();
        assert!(diagnostic.contains(expected), "{diagnostic}");
    }
    std::fs::write(project.root.join("ferrite.toml"), "[framework]\nenabled = ['react']\ncompiler_host = 'native'\n[react]\nruntime = 'classic'\nrefresh = false\n").unwrap();
    let inspected: serde_json::Value =
        serde_json::from_str(&command(&binary, &project.root, &["inspect", "--json"], false).await)
            .unwrap();
    assert!(inspected["jsxOwnership"]
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row["status"] == "selected" && row["selection"] == "explicit-framework"));
}
async fn server(
    binary: &Path,
    root: &Path,
    mode: &str,
    node_enabled: bool,
) -> (tokio::process::Child, String) {
    let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = socket.local_addr().unwrap().port().to_string();
    drop(socket);
    let child = tokio::process::Command::new(binary)
        .args([mode, "--port", &port])
        .current_dir(root)
        .env(
            "PATH",
            if node_enabled {
                std::env::var_os("PATH").unwrap_or_default()
            } else {
                std::ffi::OsString::new()
            },
        )
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let url = format!("http://127.0.0.1:{port}");
    ferrite_e2e::wait_for_url(&url, Duration::from_secs(15))
        .await
        .unwrap();
    (child, url)
}
async fn acceptance(kind: BrowserKind, frameworks: &[&str]) {
    let binary = cli();
    let executable = match kind {
        BrowserKind::Chromium => ferrite_e2e::find_chromium(None),
        BrowserKind::Firefox => ferrite_e2e::find_firefox(None),
    }
    .expect("generated-app acceptance requires the selected real browser");
    let browser = Browser::launch(
        LaunchOptions::default()
            .browser(kind)
            .executable(executable),
    )
    .await
    .unwrap();
    for framework in frameworks {
        let node_enabled = matches!(*framework, "vue" | "svelte");
        let react = *framework == "react";
        for language in ["js", "ts"] {
            let project = ferrite_test::TempProject::new(&[]);
            let destination = project.root.join("app");
            command(
                &binary,
                &project.root,
                &[
                    "create",
                    destination.to_str().unwrap(),
                    "--framework",
                    framework,
                    "--language",
                    language,
                    "--rendering",
                    "client",
                    "--compiler-host",
                    if node_enabled { "node" } else { "native" },
                ],
                node_enabled,
            )
            .await;
            // Exercise a non-default lock across installer, compiler host,
            // resolver and production pipeline, with no fallback lock present.
            let lock_path = destination.join(if node_enabled && language == "ts" {
                let config = destination.join("ferrite.toml");
                let mut source = std::fs::read_to_string(&config).unwrap();
                source.push_str("\n[npm]\nlockfile = 'selected.lock'\n");
                std::fs::write(config, source).unwrap();
                std::fs::rename(
                    destination.join("ferrite.lock"),
                    destination.join("selected.lock"),
                )
                .unwrap();
                "selected.lock"
            } else {
                "ferrite.lock"
            });
            let lock = std::fs::read(&lock_path).unwrap();
            assert_eq!(
                std::fs::read_link(destination.join("node_modules")).unwrap(),
                PathBuf::from(".ferrite/npm/node_modules")
            );
            if *framework != "vanilla" {
                let graph = ferrite::npm::Lockfile::read(&lock_path).unwrap();
                let identity = &graph.importers["."].dependencies[*framework];
                let actual = destination
                    .join("node_modules")
                    .join(framework)
                    .canonicalize()
                    .unwrap();
                assert_eq!(
                    actual,
                    destination
                        .join(".ferrite/npm/packages")
                        .join(identity)
                        .canonicalize()
                        .unwrap(),
                    "editor resolution must use the same concrete importer edge before dev starts"
                );
            }

            command(
                &binary,
                &destination,
                &["install", "--frozen-lockfile"],
                node_enabled,
            )
            .await;
            assert_eq!(std::fs::read(&lock_path).unwrap(), lock);
            let (mut dev, url) = server(&binary, &destination, "dev", node_enabled).await;
            let page = browser.new_page().await.unwrap();
            page.goto(&url).await.unwrap();
            page.wait_for_function(
                "document.querySelector('#counter')?.textContent === 'count: 0' && getComputedStyle(document.querySelector('#counter')).backgroundColor === 'rgb(0, 128, 0)'",
                Duration::from_secs(15),
            )
            .await
            .unwrap_or_else(|error| {
                panic!(
                    "{framework}/{language}: {error}; {:?}; {:?}",
                    page.page_errors(),
                    page.console_messages()
                )
            });
            page.locator("#counter").click().await.unwrap();
            page.wait_for_function(
                "document.querySelector('#counter')?.textContent === 'count: 1'",
                Duration::from_secs(10),
            )
            .await
            .unwrap();
            if node_enabled {
                let color: String = page
                    .evaluate("getComputedStyle(document.querySelector('#counter')).color")
                    .await
                    .unwrap();
                assert_eq!(color, "rgb(128, 0, 0)", "initial generated scoped CSS");
            }
            let main = destination.join(if react {
                format!("src/App.{}", if language == "ts" { "tsx" } else { "jsx" })
            } else if node_enabled {
                format!("src/App.{framework}")
            } else {
                format!("src/main.{language}")
            });
            let source = std::fs::read_to_string(&main).unwrap();
            let invalid = match *framework {
                "vue" => "<script setup>const broken = ;</script><template><button>broken</button></template>",
                "svelte" => "<script>const broken = ;</script><button>broken</button>",
                _ => "const broken = ;",
            };
            std::fs::write(&main, invalid).unwrap();
            page.wait_for_function(
                "document.querySelector('#ferrite-error-overlay')?.textContent.length > 0",
                Duration::from_secs(15),
            )
            .await
            .unwrap_or_else(|error| {
                panic!(
                    "{framework}/{language}: {error}; errors={:?}; console={:?}",
                    page.page_errors(),
                    page.console_messages()
                )
            });
            let overlay: String = page
                .evaluate("document.querySelector('#ferrite-error-overlay').textContent")
                .await
                .unwrap();
            assert!(
                overlay.contains(main.file_name().unwrap().to_str().unwrap()),
                "{overlay}"
            );
            assert_eq!(
                page.evaluate::<String>("document.querySelector('#counter').textContent")
                    .await
                    .unwrap(),
                "count: 1",
                "invalid source must keep the running application"
            );

            let changed = source
                .replace("count += 1", "count += 2")
                .replace("setCount(count + 1)", "setCount(count + 2)");
            let changed = if node_enabled {
                changed
                    .replace(">count: ", ">edited count: ")
                    .replace("rgb(128, 0, 0)", "rgb(0, 0, 128)")
            } else if react {
                changed.replace(">count: ", ">edited count: ")
            } else {
                format!("{changed}\ndocument.body.dataset.revision = 'edited';\n")
            };
            std::fs::write(&main, changed).unwrap();
            let prefix = if node_enabled || react {
                "edited count"
            } else {
                "count"
            };
            page.wait_for_function(
                &format!(
                    "document.querySelector('#counter')?.textContent === '{prefix}: {}'",
                    if react { 1 } else { 0 }
                ),
                Duration::from_secs(15),
            )
            .await
            .unwrap();
            page.locator("#counter").click().await.unwrap();
            page.wait_for_function(
                &format!(
                    "document.querySelector('#counter')?.textContent === '{prefix}: {}'",
                    if react { 3 } else { 2 }
                ),
                Duration::from_secs(10),
            )
            .await
            .unwrap();
            assert!(page.page_errors().is_empty(), "{:?}", page.page_errors());
            assert!(
                page.console_messages()
                    .iter()
                    .all(|message| message.kind != "error"),
                "{:?}",
                page.console_messages()
            );
            if node_enabled {
                let color: String = page
                    .evaluate("getComputedStyle(document.querySelector('#counter')).color")
                    .await
                    .unwrap();
                assert_eq!(color, "rgb(0, 0, 128)", "updated generated scoped CSS");
            }
            dev.kill().await.unwrap();
            dev.wait().await.unwrap();
            let extension = match (react, language) {
                (true, "ts") => "tsx",
                (true, _) => "jsx",
                (_, "ts") => "ts",
                _ => "js",
            };
            let entry = destination.join(format!("src/main.{extension}"));
            let mut source = std::fs::read_to_string(&entry).unwrap();
            source.push_str("\nObject.assign(globalThis, {__ferrite_build_profile__: {mode: import.meta.env.MODE, prod: import.meta.env.PROD, dev: import.meta.env.DEV, value: import.meta.env.FERRITE_BUILD_PROFILE}});\n");
            std::fs::write(&entry, source).unwrap();
            std::fs::write(
                destination.join(".env.staging"),
                "FERRITE_BUILD_PROFILE=staging-env\n",
            )
            .unwrap();
            command(
                &binary,
                &destination,
                &["--mode", "staging", "build", "--scope-hoist"],
                node_enabled,
            )
            .await;
            assert!(destination.join("dist/index.html").exists());
            for asset in std::fs::read_dir(destination.join("dist/assets")).unwrap() {
                let asset = asset.unwrap().path();
                if asset.extension().is_some_and(|extension| extension == "js") {
                    let code = std::fs::read_to_string(asset).unwrap();
                    assert!(!code.contains("/@ferrite/client"));
                    assert!(!code.contains("__ferrite_create_hot__"));
                    assert!(!code.contains("react-refresh/runtime"));
                }
            }

            // Built client artifacts need no compiler host, including Vue/Svelte.
            let (mut preview, url) = server(&binary, &destination, "preview", false).await;
            let page = browser.new_page().await.unwrap();
            page.goto(&url).await.unwrap();
            page.wait_for_function(
                &format!("document.querySelector('#counter')?.textContent === '{prefix}: 0'"),
                Duration::from_secs(10),
            )
            .await
            .unwrap();
            let profile: serde_json::Value = page
                .evaluate("globalThis.__ferrite_build_profile__")
                .await
                .unwrap();
            assert_eq!(
                profile,
                serde_json::json!({"mode":"staging", "prod":true, "dev":false, "value":"staging-env"})
            );
            page.locator("#counter").click().await.unwrap();
            page.wait_for_function(
                &format!("document.querySelector('#counter')?.textContent === '{prefix}: 2'"),
                Duration::from_secs(10),
            )
            .await
            .unwrap();
            assert!(page.page_errors().is_empty(), "{:?}", page.page_errors());
            assert!(
                page.console_messages()
                    .iter()
                    .all(|message| message.kind != "error"),
                "{:?}",
                page.console_messages()
            );
            if node_enabled {
                let color: String = page
                    .evaluate("getComputedStyle(document.querySelector('#counter')).color")
                    .await
                    .unwrap();
                assert_eq!(color, "rgb(0, 0, 128)", "production extracted scoped CSS");
            }
            preview.kill().await.unwrap();
            preview.wait().await.unwrap();
            eprintln!("{kind:?}: {framework}/{language}/client complete (Node compiler enabled: {node_enabled})");
        }
    }
    browser.close().await.unwrap();
}
#[tokio::test]
#[ignore = "requires freshly built FERRITE_CLI_PATH and real Chromium"]
async fn chromium_generated_profiles() {
    acceptance(BrowserKind::Chromium, &["vanilla"]).await;
}
#[tokio::test]
#[ignore = "requires freshly built FERRITE_CLI_PATH and real Firefox"]
async fn firefox_generated_profiles() {
    acceptance(BrowserKind::Firefox, &["vanilla"]).await;
}

#[tokio::test]
#[ignore = "requires freshly built CLI, Node and real Chromium"]
async fn chromium_generated_components() {
    acceptance(BrowserKind::Chromium, &["svelte", "vue"]).await;
}
#[tokio::test]
#[ignore = "requires freshly built CLI, Node and real Firefox"]
async fn firefox_generated_components() {
    acceptance(BrowserKind::Firefox, &["svelte", "vue"]).await;
}

async fn dependency_acceptance(kind: BrowserKind) {
    let binary = cli();
    let project = ferrite_test::TempProject::new(&[
        ("index.html", "<html><head><link rel='icon' href='data:,'></head><body><button id='counter'>loading</button><span id='other'></span><script type='module' src='/main.js'></script></body></html>"),
        ("dep.js", "export const step = 1; if (import.meta.hot) import.meta.hot.dispose(() => { globalThis.disposals = (globalThis.disposals || 0) + 1; });"),
        ("main.js", "import {step} from './dep.js'; import './other.js'; globalThis.parentRuns = (globalThis.parentRuns || 0) + 1; globalThis.session = Math.random(); let increment = step; let count = 0; const button = document.querySelector('#counter'); const render = () => button.textContent = `count: ${count}, step: ${increment}`; render(); button.onclick = () => { count += increment; render(); }; if (import.meta.hot) { import.meta.hot.accept(['./dep.js'], ([next]) => { increment = next.step; render(); }); import.meta.hot.dispose(() => { throw new Error('accepting parent was disposed'); }); }"),
        ("other.js", "import {step} from './dep.js'; globalThis.otherRuns = (globalThis.otherRuns || 0) + 1; document.querySelector('#other').textContent = `other: ${step}`; if (import.meta.hot) import.meta.hot.accept('./dep.js', next => { document.querySelector('#other').textContent = `other: ${next.step}`; globalThis.otherCallbacks = (globalThis.otherCallbacks || 0) + 1; });"),
    ]);
    let executable = match kind {
        BrowserKind::Chromium => ferrite_e2e::find_chromium(None),
        BrowserKind::Firefox => ferrite_e2e::find_firefox(None),
    }
    .expect("dependency acceptance requires a real browser");
    let browser = Browser::launch(
        LaunchOptions::default()
            .browser(kind)
            .executable(executable),
    )
    .await
    .unwrap();
    let (mut dev, url) = server(&binary, &project.root, "dev", false).await;
    let page = browser.new_page().await.unwrap();
    page.goto(&url).await.unwrap();
    page.wait_for_function("document.querySelector('#counter')?.textContent === 'count: 0, step: 1' && document.querySelector('#other')?.textContent === 'other: 1'", Duration::from_secs(10)).await.unwrap_or_else(|error| panic!("{error}: errors={:?}; console={:?}", page.page_errors(), page.console_messages()));
    let session: f64 = page.evaluate("globalThis.session").await.unwrap();
    page.locator("#counter").click().await.unwrap();
    let mut count = 1;
    std::fs::write(project.root.join("dep.js"), "export const step = ;").unwrap();
    page.wait_for_function(
        "document.querySelector('#ferrite-error-overlay')?.textContent.includes('/dep.js')",
        Duration::from_secs(10),
    )
    .await
    .unwrap_or_else(|error| {
        panic!(
            "{error}; errors={:?}; console={:?}",
            page.page_errors(),
            page.console_messages()
        )
    });
    assert_eq!(
        page.evaluate::<f64>("globalThis.session").await.unwrap(),
        session
    );
    assert_eq!(
        page.evaluate::<u32>("globalThis.disposals || 0")
            .await
            .unwrap(),
        0,
        "invalid compilation must not dispose live modules"
    );
    assert_eq!(
        page.evaluate::<String>("document.querySelector('#counter').textContent")
            .await
            .unwrap(),
        "count: 1, step: 1"
    );

    for step in [2, 3] {
        std::fs::write(project.root.join("dep.js"), format!("export const step = {step}; if (import.meta.hot) import.meta.hot.dispose(() => {{ globalThis.disposals = (globalThis.disposals || 0) + 1; }});")).unwrap();
        page.wait_for_function(&format!("document.querySelector('#counter')?.textContent === 'count: {count}, step: {step}' && document.querySelector('#other')?.textContent === 'other: {step}'"), Duration::from_secs(10)).await.unwrap_or_else(|error| panic!("{error}: errors={:?}; console={:?}", page.page_errors(), page.console_messages()));
        assert!(page
            .evaluate::<bool>("!document.querySelector('#ferrite-error-overlay')")
            .await
            .unwrap());
        assert_eq!(
            page.evaluate::<f64>("globalThis.session").await.unwrap(),
            session,
            "document must not reload"
        );
        assert_eq!(
            page.evaluate::<u32>("globalThis.parentRuns").await.unwrap(),
            1
        );
        assert_eq!(
            page.evaluate::<u32>("globalThis.otherRuns").await.unwrap(),
            1
        );
        assert_eq!(
            page.evaluate::<u32>("globalThis.disposals").await.unwrap(),
            step - 1,
            "shared dependency is disposed once"
        );
        assert_eq!(
            page.evaluate::<u32>("globalThis.otherCallbacks")
                .await
                .unwrap(),
            step - 1
        );
        page.locator("#counter").click().await.unwrap();
        count += step;
        page.wait_for_function(&format!("document.querySelector('#counter')?.textContent === 'count: {count}, step: {step}'"), Duration::from_secs(5)).await.unwrap();
    }
    assert!(page.page_errors().is_empty(), "{:?}", page.page_errors());
    assert!(
        page.console_messages()
            .iter()
            .all(|message| message.kind != "error"),
        "{:?}",
        page.console_messages()
    );
    dev.kill().await.unwrap();
    dev.wait().await.unwrap();
    browser.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires freshly built CLI and real Chromium"]
async fn chromium_dependency_acceptance() {
    dependency_acceptance(BrowserKind::Chromium).await;
}
#[tokio::test]
#[ignore = "requires freshly built CLI and real Firefox"]
async fn firefox_dependency_acceptance() {
    dependency_acceptance(BrowserKind::Firefox).await;
}

async fn transitive_self_acceptance(kind: BrowserKind) {
    let binary = cli();
    let project = ferrite_test::TempProject::new(&[
        ("ferrite.toml", "[npm]\ndev_strategy = 'import-map'\n[resolve.alias]\nleaf = './leaf.js'\n"),
        ("index.html", "<html><head><link rel='icon' href='data:,'></head><body><button id='counter'>loading</button><span id='factor'></span><script type='module' src='/main.js'></script></body></html>"),
        ("leaf.js", "import './mid.js'; export const step = 1; globalThis.leafRuns = (globalThis.leafRuns || 0) + 1;"),
        ("mid.js", "export {step} from 'leaf'; globalThis.midRuns = (globalThis.midRuns || 0) + 1;"),
        ("boundary.js", "import {step} from './mid.js'; export const factor = step; globalThis.factor = factor; document.querySelector('#factor').textContent = `step: ${factor}`; globalThis.boundaryRuns = (globalThis.boundaryRuns || 0) + 1; if (import.meta.hot) { import.meta.hot.accept(next => { globalThis.factor = next.factor; globalThis.callbacks = (globalThis.callbacks || 0) + 1; }); import.meta.hot.dispose(() => { globalThis.disposals = (globalThis.disposals || 0) + 1; }); }"),
        ("main.js", "import './boundary.js'; globalThis.mainRuns = (globalThis.mainRuns || 0) + 1; globalThis.session = Math.random(); let count = 0; const button = document.querySelector('#counter'); button.textContent = `count: ${count}`; button.onclick = () => { count += globalThis.factor; button.textContent = `count: ${count}`; };"),
    ]);
    let executable = match kind {
        BrowserKind::Chromium => ferrite_e2e::find_chromium(None),
        BrowserKind::Firefox => ferrite_e2e::find_firefox(None),
    }
    .expect("transitive acceptance requires a real browser");
    let browser = Browser::launch(
        LaunchOptions::default()
            .browser(kind)
            .executable(executable),
    )
    .await
    .unwrap();
    let (mut dev, url) = server(&binary, &project.root, "dev", false).await;
    let page = browser.new_page().await.unwrap();
    page.goto(&url).await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'count: 0' && globalThis.factor === 1",
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    let session: f64 = page.evaluate("globalThis.session").await.unwrap();
    page.locator("#counter").click().await.unwrap();
    let mut count = 1;
    std::fs::write(project.root.join("leaf.js"), "export const step = ;").unwrap();
    page.wait_for_function(
        "document.querySelector('#ferrite-error-overlay')?.textContent.includes('/leaf.js')",
        Duration::from_secs(10),
    )
    .await
    .unwrap_or_else(|error| {
        panic!(
            "{error}; errors={:?}; console={:?}",
            page.page_errors(),
            page.console_messages()
        )
    });
    assert_eq!(
        page.evaluate::<f64>("globalThis.session").await.unwrap(),
        session
    );
    assert_eq!(
        page.evaluate::<u32>("globalThis.disposals || 0")
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        page.evaluate::<String>("document.querySelector('#counter').textContent")
            .await
            .unwrap(),
        "count: 1"
    );

    for step in [2, 3] {
        std::fs::write(
            project.root.join("leaf.js"),
            format!(
                "export const step = {step}; globalThis.leafRuns = (globalThis.leafRuns || 0) + 1;"
            ),
        )
        .unwrap();
        page.wait_for_function(&format!("globalThis.factor === {step} && globalThis.callbacks === {} && document.querySelector('#factor')?.textContent === 'step: {step}'", step - 1), Duration::from_secs(10)).await.unwrap_or_else(|error| panic!("{error}; errors={:?}; console={:?}", page.page_errors(), page.console_messages()));
        assert!(page
            .evaluate::<bool>("!document.querySelector('#ferrite-error-overlay')")
            .await
            .unwrap());
        assert_eq!(
            page.evaluate::<f64>("globalThis.session").await.unwrap(),
            session
        );
        assert_eq!(
            page.evaluate::<u32>("globalThis.mainRuns").await.unwrap(),
            1
        );
        for runs in ["leafRuns", "midRuns", "boundaryRuns"] {
            assert_eq!(
                page.evaluate::<u32>(&format!("globalThis.{runs}"))
                    .await
                    .unwrap(),
                step
            );
        }
        assert_eq!(
            page.evaluate::<u32>("globalThis.disposals").await.unwrap(),
            step - 1
        );
        assert_eq!(
            page.evaluate::<String>("document.querySelector('#counter').textContent")
                .await
                .unwrap(),
            format!("count: {count}")
        );
        page.locator("#counter").click().await.unwrap();
        count += step;
        page.wait_for_function(
            &format!("document.querySelector('#counter')?.textContent === 'count: {count}'"),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    }
    assert!(page.page_errors().is_empty(), "{:?}", page.page_errors());
    assert!(
        page.console_messages()
            .iter()
            .all(|message| message.kind != "error"),
        "{:?}",
        page.console_messages()
    );
    dev.kill().await.unwrap();
    dev.wait().await.unwrap();
    browser.close().await.unwrap();
}
#[tokio::test]
#[ignore = "requires freshly built CLI and real Chromium"]
async fn chromium_transitive_self_acceptance() {
    transitive_self_acceptance(BrowserKind::Chromium).await;
}
#[tokio::test]
#[ignore = "requires freshly built CLI and real Firefox"]
async fn firefox_transitive_self_acceptance() {
    transitive_self_acceptance(BrowserKind::Firefox).await;
}

async fn initial_load_recovery(kind: BrowserKind) {
    let binary = cli();
    let executable = match kind {
        BrowserKind::Chromium => ferrite_e2e::find_chromium(None),
        BrowserKind::Firefox => ferrite_e2e::find_firefox(None),
    }
    .expect("initial recovery requires a real browser");
    let browser = Browser::launch(
        LaunchOptions::default()
            .browser(kind)
            .executable(executable),
    )
    .await
    .unwrap();
    for scenario in [
        "invalid-entry",
        "missing-entry",
        "missing-import",
        "alias-index",
    ] {
        let project = ferrite_test::TempProject::new(&[("index.html", "<html><head><link rel='icon' href='data:,'></head><body><button id='counter'>loading</button><script type='module' src='/main.js'></script></body></html>")]);
        let main = project.root.join("main.js");
        let repaired_entry = "export const ready = true; let count = 0; const button = document.querySelector('#counter'); button.textContent = 'count: 0'; button.onclick = () => {count++; button.textContent = `count: ${count}`;};";
        let repair = match scenario {
            "invalid-entry" => {
                std::fs::write(&main, "export const count = ;").unwrap();
                main.clone()
            }
            "missing-entry" => main.clone(),
            "missing-import" => {
                std::fs::write(&main, format!("import './child'; {repaired_entry}")).unwrap();
                project.root.join("child.js")
            }
            "alias-index" => {
                std::fs::create_dir(project.root.join("folder")).unwrap();
                std::fs::write(
                    project.root.join("ferrite.toml"),
                    "[resolve.alias]\n'@child' = './folder'\n",
                )
                .unwrap();
                std::fs::write(&main, format!("import '@child'; {repaired_entry}")).unwrap();
                project.root.join("folder/index.js")
            }
            _ => unreachable!(),
        };
        let (mut dev, url) = server(&binary, &project.root, "dev", false).await;
        // Fail a module request before any HMR socket exists, then connect
        // through the actual document to require diagnostic replay.
        let failed_request = browser.new_page().await.unwrap();
        failed_request
            .goto(&format!("{url}/main.js"))
            .await
            .unwrap();
        failed_request
            .wait_for_function(
                "document.body.textContent.includes('error')",
                std::time::Duration::from_secs(10),
            )
            .await
            .unwrap();
        let page = browser.new_page().await.unwrap();
        page.goto(&url).await.unwrap();
        page.wait_for_function("document.readyState === 'complete' && document.querySelector('#ferrite-error-overlay')?.textContent.includes('/main.js')", Duration::from_secs(10)).await.unwrap_or_else(|error| panic!("{error}; errors={:?}; console={:?}", page.page_errors(), page.console_messages()));
        assert_eq!(
            page.evaluate::<String>("document.querySelector('#counter').textContent")
                .await
                .unwrap(),
            "loading"
        );
        let original_entry = std::fs::read(&main).ok();
        std::fs::write(
            &repair,
            if repair == main {
                repaired_entry
            } else {
                "export const repairedDependency = true;"
            },
        )
        .unwrap();
        if repair != main {
            assert_eq!(
                std::fs::read(&main).ok(),
                original_entry,
                "dependency creation alone must recover the importer"
            );
        }
        page.wait_for_function("!document.querySelector('#ferrite-error-overlay') && document.querySelector('#counter')?.textContent === 'count: 0'", Duration::from_secs(10)).await.unwrap();
        page.locator("#counter").click().await.unwrap();
        page.wait_for_function(
            "document.querySelector('#counter')?.textContent === 'count: 1'",
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        // Initial failing requests intentionally have browser network errors.
        // A fresh document must receive neither stale diagnostics nor errors.
        let clean = browser.new_page().await.unwrap();
        clean.goto(&url).await.unwrap();
        clean
            .wait_for_function(
                "document.querySelector('#counter')?.textContent === 'count: 0'",
                Duration::from_secs(10),
            )
            .await
            .unwrap();
        clean.locator("#counter").click().await.unwrap();
        clean
            .wait_for_function(
                "document.querySelector('#counter')?.textContent === 'count: 1'",
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert!(clean
            .evaluate::<bool>("!document.querySelector('#ferrite-error-overlay')")
            .await
            .unwrap());
        assert!(clean.page_errors().is_empty(), "{:?}", clean.page_errors());
        assert!(
            clean
                .console_messages()
                .iter()
                .all(|message| message.kind != "error"),
            "{:?}",
            clean.console_messages()
        );
        dev.kill().await.unwrap();
        dev.wait().await.unwrap();
    }
    browser.close().await.unwrap();
}
#[tokio::test]
#[ignore = "requires freshly built CLI and real Chromium"]
async fn chromium_initial_load_recovery() {
    initial_load_recovery(BrowserKind::Chromium).await;
}
#[tokio::test]
#[ignore = "requires freshly built CLI and real Firefox"]
async fn firefox_initial_load_recovery() {
    initial_load_recovery(BrowserKind::Firefox).await;
}

async fn configured_foreign_hook_acceptance(kind: BrowserKind) {
    let binary = cli();
    let executable = match kind {
        BrowserKind::Chromium => ferrite_e2e::find_chromium(None),
        BrowserKind::Firefox => ferrite_e2e::find_firefox(None),
    }
    .expect("foreign-hook acceptance requires the selected real browser");
    let browser = Browser::launch(
        LaunchOptions::default()
            .browser(kind)
            .executable(executable),
    )
    .await
    .unwrap();
    let project = ferrite_test::TempProject::new(&[]);
    std::fs::write(project.root.join("ferrite.toml"), "[[foreign_plugins]]\nname = 'configured'\nentry = 'plugin.mjs'\nhost = 'node'\n[foreign_plugins.options]\nvalue = 'compiled-label'\n").unwrap();
    std::fs::write(project.root.join("plugin.mjs"), "export default options => ({transform(code, id, context) { if (!id.endsWith('/entry.js')) return null; if(context.ssr !== false) throw new Error('incorrect target'); return {code: code.replace('original-label', options.value)}; }});").unwrap();
    std::fs::write(project.root.join("index.html"), "<html><head><link rel='icon' href='data:,'></head><body><button id='counter'>loading</button><script type='module' src='/entry.js'></script></body></html>").unwrap();
    let source = "let count = 0; const button = document.querySelector('#counter'); const label = 'original-label'; const render = () => button.textContent = label + ': ' + count; button.onclick = () => { count += 1; render(); }; render();";
    std::fs::write(project.root.join("entry.js"), source).unwrap();
    let (mut dev, url) = server(&binary, &project.root, "dev", true).await;
    let page = browser.new_page().await.unwrap();
    page.goto(&url).await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'compiled-label: 0'",
        Duration::from_secs(15),
    )
    .await
    .unwrap();
    page.locator("#counter").click().await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'compiled-label: 1'",
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    std::fs::write(
        project.root.join("entry.js"),
        source.replace("count += 1", "count += 2"),
    )
    .unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'compiled-label: 0'",
        Duration::from_secs(15),
    )
    .await
    .unwrap();
    page.locator("#counter").click().await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'compiled-label: 2'",
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    assert!(page.page_errors().is_empty(), "{:?}", page.page_errors());
    assert!(
        page.console_messages()
            .iter()
            .all(|message| message.kind != "error"),
        "{:?}",
        page.console_messages()
    );
    dev.kill().await.unwrap();
    dev.wait().await.unwrap();
    command(&binary, &project.root, &["build", "--scope-hoist"], true).await;
    let (mut preview, url) = server(&binary, &project.root, "preview", true).await;
    let page = browser.new_page().await.unwrap();
    page.goto(&url).await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'compiled-label: 0'",
        Duration::from_secs(15),
    )
    .await
    .unwrap();
    page.locator("#counter").click().await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'compiled-label: 2'",
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    assert!(page.page_errors().is_empty(), "{:?}", page.page_errors());
    assert!(
        page.console_messages()
            .iter()
            .all(|message| message.kind != "error"),
        "{:?}",
        page.console_messages()
    );
    preview.kill().await.unwrap();
    preview.wait().await.unwrap();
    browser.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires real CLI, explicit Node hook profile and Chromium"]
async fn chromium_configured_foreign_hooks() {
    configured_foreign_hook_acceptance(BrowserKind::Chromium).await;
}

#[tokio::test]
#[ignore = "requires real CLI, explicit Node hook profile and Firefox"]
async fn firefox_configured_foreign_hooks() {
    configured_foreign_hook_acceptance(BrowserKind::Firefox).await;
}

#[derive(Clone, Copy)]
enum ReactFixture {
    Plain,
    Memo,
    ImportedHook,
    HookBarrel,
    NamedDefault,
    AnonymousMemoDefault,
    MixedExports,
}

async fn react_refresh_dom_acceptance(kind: BrowserKind, fixture: ReactFixture) {
    let wrapped = matches!(
        fixture,
        ReactFixture::Memo
            | ReactFixture::ImportedHook
            | ReactFixture::HookBarrel
            | ReactFixture::AnonymousMemoDefault
    );
    let imported_hook = matches!(
        fixture,
        ReactFixture::ImportedHook | ReactFixture::HookBarrel
    );
    let barrel = matches!(fixture, ReactFixture::HookBarrel);
    let binary = cli();
    let project = ferrite_test::TempProject::new(&[
        ("package.json", r#"{"private":true,"dependencies":{"react":"19.2.0","react-dom":"19.2.0","react-refresh":"0.17.0"},"devDependencies":{"@types/react":"19.2.0","@types/react-dom":"19.2.0"}}"#),
        ("index.html", "<html><head><link rel='icon' href='data:,'></head><body><div id='root'></div><script type='module' src='/main.jsx'></script></body></html>"),
        ("main.jsx", "import {createRoot} from 'react-dom/client'; import {App} from './App.jsx'; globalThis.session = Math.random(); createRoot(document.querySelector('#root')).render(<App/>);"),
    ]);
    std::fs::write(project.root.join("hooks.ts"), "import {useState} from 'react'; export function useCounter(): [number, (value: number) => void] { return useState(0); }").unwrap();
    let source = if imported_hook {
        "import {memo} from 'react'; import {useCounter} from './hooks.ts'; export const App = memo(function Counter() { const [count, setCount] = useCounter(); return <button id='counter' onClick={() => setCount(count + 1)}>first: {count}</button>; });"
    } else if wrapped {
        "import {useState, memo} from 'react'; function useCounter() { return useState(0); } export const App = memo(function Counter() { const [count, setCount] = useCounter(); return <button id='counter' onClick={() => setCount(count + 1)}>first: {count}</button>; });"
    } else {
        "import {useState} from 'react'; export function App() { const [count, setCount] = useState(0); return <button id='counter' onClick={() => setCount(count + 1)}>first: {count}</button>; }"
    };
    std::fs::write(
        project.root.join("hooks-alias.ts"),
        "export {useCounter as useCount} from './hooks.ts';",
    )
    .unwrap();
    std::fs::write(
        project.root.join("hooks-barrel.ts"),
        "export * from './hooks-alias.ts';",
    )
    .unwrap();
    let source_variant = if barrel {
        source.replace(
            "{useCounter} from './hooks.ts'",
            "{useCount as useCounter} from './hooks-barrel.ts'",
        )
    } else {
        source.to_string()
    };
    let source_variant = match fixture {
        ReactFixture::NamedDefault => {
            source_variant.replace("export function App", "export default function App")
        }
        ReactFixture::AnonymousMemoDefault => source_variant.replace(
            "export const App = memo(function Counter()",
            "export default memo(function()",
        ),
        ReactFixture::MixedExports => format!("{source_variant}\nexport const step = 1;"),
        _ => source_variant,
    };
    if matches!(
        fixture,
        ReactFixture::NamedDefault | ReactFixture::AnonymousMemoDefault
    ) {
        let main = std::fs::read_to_string(project.root.join("main.jsx"))
            .unwrap()
            .replace("import {App}", "import App");
        std::fs::write(project.root.join("main.jsx"), main).unwrap();
    }
    if matches!(fixture, ReactFixture::MixedExports) {
        let main = std::fs::read_to_string(project.root.join("main.jsx"))
            .unwrap()
            .replace("import {App}", "import {App, step}")
            .replace(
                "globalThis.session =",
                "globalThis.exportedStep = step; globalThis.session =",
            );
        std::fs::write(project.root.join("main.jsx"), main).unwrap();
    }
    let source_variant = format!("const RefreshRuntime = 'application'; const __ferrite_refresh_exports__ = 1; const $RefreshReg$ = () => {{throw new Error('application binding was called');}};\n{source_variant}");
    let source = source_variant.as_str();
    std::fs::write(project.root.join("App.jsx"), source).unwrap();
    let (_registry, registry) = fixture_registry("react-registry").await;
    let lock = include_str!("fixtures/react.lock").replace("https://registry.npmjs.org", &registry);
    std::fs::write(project.root.join("ferrite.lock"), lock).unwrap();
    command(
        &binary,
        &project.root,
        &["install", "--frozen-lockfile"],
        false,
    )
    .await;
    let executable = match kind {
        BrowserKind::Chromium => ferrite_e2e::find_chromium(None),
        BrowserKind::Firefox => ferrite_e2e::find_firefox(None),
    }
    .expect("React DOM acceptance requires a real browser");
    let browser = Browser::launch(
        LaunchOptions::default()
            .browser(kind)
            .executable(executable),
    )
    .await
    .unwrap();
    let (mut dev, url) = server(&binary, &project.root, "dev", false).await;
    let page = browser.new_page().await.unwrap();
    page.goto(&url).await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'first: 0'",
        Duration::from_secs(15),
    )
    .await
    .unwrap_or_else(|error| {
        panic!(
            "{error}; errors={:?}; console={:?}",
            page.page_errors(),
            page.console_messages()
        )
    });
    page.locator("#counter").click().await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'first: 1'",
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    let session: f64 = page.evaluate("globalThis.session").await.unwrap();
    std::fs::write(
        project.root.join("App.jsx"),
        source.replace("first:", "edited:"),
    )
    .unwrap();
    let refresh_result = page
        .wait_for_function(
            "document.querySelector('#counter')?.textContent === 'edited: 1'",
            Duration::from_secs(15),
        )
        .await;
    if let Err(error) = refresh_result {
        let state: serde_json::Value = page.evaluate("({text:document.querySelector('#counter')?.textContent, session:globalThis.session, overlay:document.querySelector('#ferrite-error-overlay')?.textContent, renderers:globalThis.__REACT_DEVTOOLS_GLOBAL_HOOK__?.renderers?.size, preamble:globalThis.__ferrite_react_preamble_installed__})").await.unwrap();
        panic!("{error}; state={state}; errors={:?}", page.page_errors());
    }
    assert_eq!(
        page.evaluate::<f64>("globalThis.session").await.unwrap(),
        session,
        "Refresh must not reload the document"
    );
    page.locator("#counter").click().await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'edited: 2'",
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    std::fs::write(project.root.join("App.jsx"), "export function App( {").unwrap();
    page.wait_for_function(
        "document.querySelector('#ferrite-error-overlay')?.textContent.includes('/App.jsx')",
        Duration::from_secs(15),
    )
    .await
    .unwrap();
    assert_eq!(
        page.evaluate::<String>("document.querySelector('#counter').textContent")
            .await
            .unwrap(),
        "edited: 2"
    );
    assert_eq!(
        page.evaluate::<f64>("globalThis.session").await.unwrap(),
        session
    );
    std::fs::write(
        project.root.join("App.jsx"),
        source.replace("first:", "recovered:"),
    )
    .unwrap();
    page.wait_for_function("document.querySelector('#counter')?.textContent === 'recovered: 2' && !document.querySelector('#ferrite-error-overlay')", Duration::from_secs(15)).await.unwrap();
    page.locator("#counter").click().await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'recovered: 3'",
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    if imported_hook {
        std::fs::write(project.root.join("hooks.ts"), "import {useState} from 'react'; export function useCounter(): [number, (value: number) => void] { return useState(0).map((value, index) => index === 0 ? (value as number) + 10 : value) as [number, (value: number) => void]; }").unwrap();
        page.wait_for_function(
            "document.querySelector('#counter')?.textContent === 'recovered: 13'",
            Duration::from_secs(15),
        )
        .await
        .unwrap_or_else(|error| {
            panic!(
                "compatible imported hook update failed: {error}; errors={:?}",
                page.page_errors()
            )
        });
        assert_eq!(
            page.evaluate::<f64>("globalThis.session").await.unwrap(),
            session
        );
    }
    if barrel {
        // This dependency is discovered only after retargeting the re-export.
        std::fs::write(project.root.join("other-hooks.ts"), "import {useState} from 'react'; export function useCounter(): [number, (value: number) => void] { return useState(0).map((value, index) => index === 0 ? (value as number) + 20 : value) as [number, (value: number) => void]; }").unwrap();
        std::fs::write(
            project.root.join("hooks-alias.ts"),
            "export {useCounter as useCount} from './other-hooks.ts';",
        )
        .unwrap();
        page.wait_for_function(
            "document.querySelector('#counter')?.textContent === 'recovered: 23'",
            Duration::from_secs(15),
        )
        .await
        .unwrap_or_else(|error| {
            panic!(
                "barrel retarget failed: {error}; errors={:?}",
                page.page_errors()
            )
        });
        assert_eq!(
            page.evaluate::<f64>("globalThis.session").await.unwrap(),
            session
        );
        std::fs::write(
            project.root.join("hooks-alias.ts"),
            "export {useCounter as useCount} from './hooks.ts';",
        )
        .unwrap();
        page.wait_for_function(
            "document.querySelector('#counter')?.textContent === 'recovered: 13'",
            Duration::from_secs(15),
        )
        .await
        .unwrap();
        assert_eq!(
            page.evaluate::<f64>("globalThis.session").await.unwrap(),
            session
        );
    }
    if imported_hook {
        std::fs::write(project.root.join("hooks.ts"), "import {useState} from 'react'; export function useCounter(): [number, (value: number) => void] { useState('extra'); return useState(0); }").unwrap();
        page.wait_for_function(
            "document.querySelector('#counter')?.textContent === 'recovered: 0'",
            Duration::from_secs(15),
        )
        .await
        .unwrap_or_else(|error| {
            panic!(
                "imported hook reset failed: {error}; errors={:?}; console={:?}",
                page.page_errors(),
                page.console_messages()
            )
        });
        assert_eq!(
            page.evaluate::<f64>("globalThis.session").await.unwrap(),
            session
        );
    }
    let changed_signature = if imported_hook {
        source.to_string()
    } else if wrapped {
        source.replace(
            "return useState(0);",
            "useState('extra'); return useState(0);",
        )
    } else {
        source.replace(
            "const [count, setCount]",
            "const [extra] = useState(0); const [count, setCount]",
        )
    }
    .replace("first:", "reset:");
    std::fs::write(project.root.join("App.jsx"), &changed_signature).unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'reset: 0'",
        Duration::from_secs(15),
    )
    .await
    .unwrap_or_else(|error| {
        panic!(
            "signature reset failed: {error}; errors={:?}",
            page.page_errors()
        )
    });
    assert_eq!(
        page.evaluate::<f64>("globalThis.session").await.unwrap(),
        session,
        "hook changes reset the component without reloading its document"
    );
    page.locator("#counter").click().await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'reset: 1'",
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    if matches!(fixture, ReactFixture::MixedExports) {
        assert_eq!(
            page.evaluate::<u32>("globalThis.exportedStep")
                .await
                .unwrap(),
            1
        );
        std::fs::write(
            project.root.join("App.jsx"),
            changed_signature.replace("export const step = 1", "export const step = 2"),
        )
        .unwrap();
        page.wait_for_function("globalThis.exportedStep === 2 && document.querySelector('#counter')?.textContent === 'reset: 0'", Duration::from_secs(15)).await.unwrap_or_else(|error| panic!("mixed-export invalidation failed: {error}; errors={:?}", page.page_errors()));
        assert_ne!(page.evaluate::<f64>("globalThis.session").await.unwrap(), session, "changed non-component exports must reach the non-accepting importer through invalidation");
        page.locator("#counter").click().await.unwrap();
        page.wait_for_function(
            "document.querySelector('#counter')?.textContent === 'reset: 1'",
            Duration::from_secs(10),
        )
        .await
        .unwrap();
    }
    assert!(page.page_errors().is_empty(), "{:?}", page.page_errors());
    assert!(
        page.console_messages()
            .iter()
            .all(|message| message.kind != "error"),
        "{:?}",
        page.console_messages()
    );
    dev.kill().await.unwrap();
    dev.wait().await.unwrap();
    command(&binary, &project.root, &["build", "--scope-hoist"], false).await;
    let mut directories = vec![project.root.join("dist")];
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                directories.push(path);
            } else if path.extension().is_some_and(|extension| extension == "js") {
                let output = std::fs::read_to_string(&path).unwrap();
                assert!(
                    !output.contains("__ferrite_refresh_"),
                    "Refresh instrumentation in production: {}",
                    path.display()
                );
                assert!(
                    !output.contains("createSignatureFunctionForTransform"),
                    "Refresh runtime in production: {}",
                    path.display()
                );
            }
        }
    }
    let (mut preview, url) = server(&binary, &project.root, "preview", false).await;
    let page = browser.new_page().await.unwrap();
    page.goto(&url).await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'reset: 0'",
        Duration::from_secs(15),
    )
    .await
    .unwrap_or_else(|error| {
        panic!(
            "{error}; errors={:?}; console={:?}",
            page.page_errors(),
            page.console_messages()
        )
    });
    page.locator("#counter").click().await.unwrap();
    page.wait_for_function(
        "document.querySelector('#counter')?.textContent === 'reset: 1'",
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    assert!(page.page_errors().is_empty(), "{:?}", page.page_errors());
    assert!(
        page.console_messages()
            .iter()
            .all(|message| message.kind != "error"),
        "{:?}",
        page.console_messages()
    );
    preview.kill().await.unwrap();
    preview.wait().await.unwrap();
    browser.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires freshly built FERRITE_CLI_PATH and real Chromium"]
async fn chromium_react_refresh_dom() {
    react_refresh_dom_acceptance(BrowserKind::Chromium, ReactFixture::Plain).await;
}
#[tokio::test]
#[ignore = "requires freshly built FERRITE_CLI_PATH and real Firefox"]
async fn firefox_react_refresh_dom() {
    react_refresh_dom_acceptance(BrowserKind::Firefox, ReactFixture::Plain).await;
}

#[tokio::test]
#[ignore = "requires freshly built FERRITE_CLI_PATH and real Chromium"]
async fn chromium_react_refresh_wrapped() {
    react_refresh_dom_acceptance(BrowserKind::Chromium, ReactFixture::Memo).await;
}
#[tokio::test]
#[ignore = "requires freshly built FERRITE_CLI_PATH and real Firefox"]
async fn firefox_react_refresh_wrapped() {
    react_refresh_dom_acceptance(BrowserKind::Firefox, ReactFixture::Memo).await;
}

#[tokio::test]
#[ignore = "requires freshly built FERRITE_CLI_PATH and real Chromium"]
async fn chromium_react_refresh_imported_hook() {
    react_refresh_dom_acceptance(BrowserKind::Chromium, ReactFixture::ImportedHook).await;
}
#[tokio::test]
#[ignore = "requires freshly built FERRITE_CLI_PATH and real Firefox"]
async fn firefox_react_refresh_imported_hook() {
    react_refresh_dom_acceptance(BrowserKind::Firefox, ReactFixture::ImportedHook).await;
}

#[tokio::test]
#[ignore = "requires freshly built FERRITE_CLI_PATH and real Chromium"]
async fn chromium_react_refresh_hook_barrel() {
    react_refresh_dom_acceptance(BrowserKind::Chromium, ReactFixture::HookBarrel).await;
}
#[tokio::test]
#[ignore = "requires freshly built FERRITE_CLI_PATH and real Firefox"]
async fn firefox_react_refresh_hook_barrel() {
    react_refresh_dom_acceptance(BrowserKind::Firefox, ReactFixture::HookBarrel).await;
}

#[tokio::test]
#[ignore = "requires freshly built FERRITE_CLI_PATH and real Chromium"]
async fn chromium_react_refresh_default_named() {
    react_refresh_dom_acceptance(BrowserKind::Chromium, ReactFixture::NamedDefault).await;
}
#[tokio::test]
#[ignore = "requires freshly built FERRITE_CLI_PATH and real Firefox"]
async fn firefox_react_refresh_default_named() {
    react_refresh_dom_acceptance(BrowserKind::Firefox, ReactFixture::NamedDefault).await;
}
#[tokio::test]
#[ignore = "requires freshly built FERRITE_CLI_PATH and real Chromium"]
async fn chromium_react_refresh_default_anonymous_memo() {
    react_refresh_dom_acceptance(BrowserKind::Chromium, ReactFixture::AnonymousMemoDefault).await;
}
#[tokio::test]
#[ignore = "requires freshly built FERRITE_CLI_PATH and real Firefox"]
async fn firefox_react_refresh_default_anonymous_memo() {
    react_refresh_dom_acceptance(BrowserKind::Firefox, ReactFixture::AnonymousMemoDefault).await;
}

#[tokio::test]
#[ignore = "requires freshly built FERRITE_CLI_PATH and real Chromium"]
async fn chromium_react_refresh_mixed_exports() {
    react_refresh_dom_acceptance(BrowserKind::Chromium, ReactFixture::MixedExports).await;
}
#[tokio::test]
#[ignore = "requires freshly built FERRITE_CLI_PATH and real Firefox"]
async fn firefox_react_refresh_mixed_exports() {
    react_refresh_dom_acceptance(BrowserKind::Firefox, ReactFixture::MixedExports).await;
}

#[tokio::test]
#[ignore = "requires freshly built FERRITE_CLI_PATH and real Chromium"]
async fn chromium_generated_react_profiles() {
    acceptance(BrowserKind::Chromium, &["react"]).await;
}
#[tokio::test]
#[ignore = "requires freshly built FERRITE_CLI_PATH and real Firefox"]
async fn firefox_generated_react_profiles() {
    acceptance(BrowserKind::Firefox, &["react"]).await;
}

#[cfg(feature = "rquickjs")]
#[tokio::test]
#[ignore = "fresh rquickjs CLI and real registry; Vue SSR generation and frozen reinstall"]
async fn cli_vue_ssr_generation_and_clean_frozen_reinstall() {
    let binary = cli();
    let listing = command(
        &binary,
        Path::new(env!("CARGO_MANIFEST_DIR")),
        &["create", "--list-templates"],
        false,
    )
    .await;
    for language in ["js", "ts"] {
        assert!(
            listing.contains(&format!("vue/{language}/ssr")),
            "{listing}"
        );
        let project = ferrite_test::TempProject::new(&[]);
        let destination = project.root.join("app");
        command(
            &binary,
            &project.root,
            &[
                "create",
                destination.to_str().unwrap(),
                "--framework",
                "vue",
                "--language",
                language,
                "--rendering",
                "ssr",
                "--compiler-host",
                "node",
                "--ssr-runtime",
                "rquickjs",
            ],
            false,
        )
        .await;
        let expected = ferrite::frameworks::scaffold::files(
            ferrite::frameworks::scaffold::select("vue", language, "ssr").unwrap(),
            "app",
        )
        .unwrap();
        for (relative, contents) in expected {
            assert_eq!(
                std::fs::read_to_string(destination.join(relative)).unwrap(),
                contents
            );
        }
        let lock_path = destination.join("ferrite.lock");
        let original_lock = std::fs::read(&lock_path).unwrap();
        let lock = ferrite::npm::Lockfile::read(&lock_path).unwrap();
        lock.validate().unwrap();
        assert!(lock.importers["."].dependencies.contains_key("vue"));
        // All removals are confined to this test's newly generated project.
        std::fs::remove_dir_all(destination.join(".ferrite/npm/packages")).unwrap();
        command(
            &binary,
            &destination,
            &["install", "--frozen-lockfile"],
            false,
        )
        .await;
        assert_eq!(std::fs::read(&lock_path).unwrap(), original_lock);
        for package in &lock.package {
            assert!(destination
                .join(".ferrite/npm/packages")
                .join(package.id())
                .join("package.json")
                .is_file());
        }
        let report: serde_json::Value = serde_json::from_str(
            &command(&binary, &destination, &["doctor", "--json"], true).await,
        )
        .unwrap();
        assert_eq!(report["ssr_runtime"], "rquickjs");
        assert_eq!(report["ssr_runtime_probe"], "compiled-not-executed");
        let vue = report["frameworks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["framework"] == "vue")
            .unwrap();
        assert_eq!(vue["compiler_host"], "node");
        assert_eq!(vue["version"], "3.5.22");
        assert_eq!(vue["ssr"], "experimental");
        assert!(vue["rendering_profiles"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["language"] == language
                && row["rendering"] == "ssr"
                && row["ssr_runtime"] == "rquickjs"));
    }
}

#[cfg(feature = "rquickjs")]
#[tokio::test]
#[ignore = "fresh rquickjs CLI, registry, Node compiler and both browsers"]
async fn cli_vue_ssr_create_dev_build_preview_cycle() {
    cli_vue_ssr_cycle_at_base("/").await;
}

#[cfg(feature = "rquickjs")]
#[tokio::test]
#[ignore = "fresh rquickjs CLI, registry, Node compiler and both browsers"]
async fn cli_vue_ssr_base_path_cycle() {
    cli_vue_ssr_cycle_at_base("/app/").await;
}

#[cfg(feature = "rquickjs")]
async fn cli_vue_ssr_cycle_at_base(base: &str) {
    async fn get(url: &str, path: &str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(url.strip_prefix("http://").unwrap())
            .await
            .unwrap();
        stream
            .write_all(format!("GET {path} HTTP/1.0\r\nHost: localhost\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        response
    }
    let binary = cli();
    for kind in [BrowserKind::Chromium, BrowserKind::Firefox] {
        let executable = match kind {
            BrowserKind::Chromium => ferrite_e2e::find_chromium(None),
            BrowserKind::Firefox => ferrite_e2e::find_firefox(None),
        }
        .expect("SSR acceptance requires both browsers");
        let browser = Browser::launch(
            LaunchOptions::default()
                .browser(kind)
                .executable(executable),
        )
        .await
        .unwrap();
        for language in ["js", "ts"] {
            let project = ferrite_test::TempProject::new(&[]);
            let destination = project.root.join("app");
            command(
                &binary,
                &project.root,
                &[
                    "create",
                    destination.to_str().unwrap(),
                    "--framework",
                    "vue",
                    "--language",
                    language,
                    "--rendering",
                    "ssr",
                    "--compiler-host",
                    "node",
                    "--ssr-runtime",
                    "rquickjs",
                ],
                false,
            )
            .await;
            let config_path = destination.join("ferrite.toml");
            let config = std::fs::read_to_string(&config_path).unwrap();
            std::fs::write(&config_path, format!("base = {base:?}\n{config}")).unwrap();
            let index = destination.join("index.html");
            let html = std::fs::read_to_string(&index).unwrap();
            std::fs::write(&index, html.replace("<script type=", "<script>globalThis.__ssrButton = document.querySelector('#counter');</script><script type=")).unwrap();
            let main = destination.join(format!("src/main.{language}"));
            let mut source = std::fs::read_to_string(&main).unwrap();
            source.push_str("\nglobalThis.__hydrated = true;\n");
            std::fs::write(&main, source).unwrap();
            let component = destination.join("src/App.vue");
            let original = std::fs::read_to_string(&component).unwrap();
            for mode in ["ssr", "preview"] {
                if mode == "preview" {
                    command(&binary, &destination, &["build"], true).await;
                    let artifact =
                        ferrite::SsrRendererArtifact::read(&destination.join("dist/server"))
                            .unwrap();
                    assert!(!artifact.stylesheets.is_empty());
                    assert!(artifact
                        .graph
                        .modules
                        .iter()
                        .all(|module| !module.code.contains("/@ferrite/client")));
                }
                let (mut child, url) = server(&binary, &destination, mode, mode == "ssr").await;
                let response = get(&url, base).await;
                assert!(response.starts_with("HTTP/1.0 200"), "{response}");
                let (headers, html) = response.split_once("\r\n\r\n").unwrap();
                assert!(
                    headers.to_lowercase().contains("content-type: text/html"),
                    "{headers}"
                );
                assert!(
                    html.contains("Hello Ferrite + Vue")
                        && html.contains("count: 0")
                        && html.contains("data-v-"),
                    "{html}"
                );
                assert!(!html.contains("<!--ssr-outlet-->"), "{html}");
                if mode == "ssr" {
                    assert!(
                        html.contains(&format!("{base}src/App.vue?ferrite-style=0&amp;direct")),
                        "{html}"
                    );
                } else {
                    assert!(get(&url, "/server/renderer.json")
                        .await
                        .starts_with("HTTP/1.0 404"));
                    assert!(get(&url, "/server/manifest.json")
                        .await
                        .starts_with("HTTP/1.0 404"));
                }
                if mode == "ssr" {
                    for path in [
                        format!("{base}src/main.{language}"),
                        format!("{base}src/App.vue?ferrite-style=0&direct"),
                    ] {
                        let asset = get(&url, &path).await;
                        assert!(asset.starts_with("HTTP/1.0 200"), "{path}: {asset}");
                    }
                }
                let page = browser.new_page().await.unwrap();
                page.goto(&format!("{url}{base}")).await.unwrap();
                if let Err(error) = page
                    .wait_for_function("globalThis.__hydrated === true", Duration::from_secs(15))
                    .await
                {
                    let state = page
                        .evaluate::<String>("document.body.innerHTML")
                        .await
                        .unwrap();
                    panic!(
                        "{kind:?}/{language}/{mode}: {error}; {state}; {:?}",
                        page.console_messages()
                    );
                }
                assert!(page
                    .evaluate::<bool>(
                        "globalThis.__ssrButton === document.querySelector('#counter')"
                    )
                    .await
                    .unwrap());
                assert_eq!(
                    page.evaluate::<String>(
                        "getComputedStyle(document.querySelector('#counter')).color"
                    )
                    .await
                    .unwrap(),
                    "rgb(128, 0, 0)"
                );
                page.locator("#counter").click().await.unwrap();
                page.wait_for_function(
                    "document.querySelector('#counter').textContent === 'count: 1'",
                    Duration::from_secs(5),
                )
                .await
                .unwrap();
                let mut expected_errors = 0;
                if mode == "ssr" {
                    std::fs::write(
                        &component,
                        original
                            .replace("Hello Ferrite + Vue", "Hello CLI update")
                            .replace("rgb(128, 0, 0)", "rgb(0, 0, 128)"),
                    )
                    .unwrap();
                    page.wait_for_function("globalThis.__hydrated === true && document.querySelector('h1')?.textContent === 'Hello CLI update' && document.querySelector('#counter')?.textContent === 'count: 0' && getComputedStyle(document.querySelector('#counter')).color === 'rgb(0, 0, 128)'", Duration::from_secs(20)).await.unwrap();
                    page.locator("#counter").click().await.unwrap();
                    page.wait_for_function(
                        "document.querySelector('#counter').textContent === 'count: 1'",
                        Duration::from_secs(5),
                    )
                    .await
                    .unwrap();
                    assert!(
                        page.console_messages()
                            .iter()
                            .all(|message| message.kind != "error"),
                        "{:?}",
                        page.console_messages()
                    );
                    std::fs::write(&component, "<script setup>const broken = ;</script>").unwrap();
                    page.wait_for_function("document.querySelector('#ferrite-error-overlay')?.textContent.includes('App.vue')", Duration::from_secs(15)).await.unwrap();
                    let failed = get(&url, base).await;
                    assert!(failed.starts_with("HTTP/1.0 500"), "{failed}");
                    assert!(!failed.contains("Hello CLI update"), "{failed}");
                    assert_eq!(
                        page.evaluate::<String>("document.querySelector('#counter').textContent")
                            .await
                            .unwrap(),
                        "count: 1"
                    );
                    expected_errors = page
                        .console_messages()
                        .iter()
                        .filter(|message| message.kind == "error")
                        .count();
                    std::fs::write(&component, &original).unwrap();
                    page.wait_for_function("globalThis.__hydrated === true && !document.querySelector('#ferrite-error-overlay') && document.querySelector('#counter')?.textContent === 'count: 0' && document.querySelector('h1')?.textContent === 'Hello Ferrite + Vue' && getComputedStyle(document.querySelector('#counter')).color === 'rgb(128, 0, 0)'", Duration::from_secs(20)).await.unwrap();
                }
                if mode == "ssr" {
                    page.locator("#counter").click().await.unwrap();
                    page.wait_for_function(
                        "document.querySelector('#counter').textContent === 'count: 1'",
                        Duration::from_secs(5),
                    )
                    .await
                    .unwrap();
                }
                assert_eq!(
                    page.console_messages()
                        .iter()
                        .filter(|message| message.kind == "error")
                        .count(),
                    expected_errors,
                    "{:?}",
                    page.console_messages()
                );
                assert!(page.page_errors().is_empty(), "{:?}", page.page_errors());
                assert!(
                    page.console_messages()
                        .iter()
                        .all(|message| !message.text.to_lowercase().contains("hydration")),
                    "{:?}",
                    page.console_messages()
                );
                page.close().await.unwrap();
                child.kill().await.unwrap();
                child.wait().await.unwrap();
            }
        }
        browser.close().await.unwrap();
    }
}
