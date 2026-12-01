//! Selected CSS and independent shells use emitted metadata in every host.
#![cfg(feature = "rquickjs")]
use ferrite::ssr::{SsrAdapter, SsrHttpRequest};
use std::sync::Arc;
fn fixture() -> ferrite_test::TempProject {
    ferrite_test::TempProject::new(&[
        ("index.html","<html><head><title>HOME</title></head><body><!--ssr-outlet--><script type='module' src='/src/main.js'></script></body></html>"),
        ("admin.html","<html><head><title>ADMIN</title></head><body class='admin'><!--ssr-outlet--><script type='module' src='/src/admin-client.js'></script></body></html>"),
        ("src/main.js","globalThis.client='home'"),("src/admin-client.js","globalThis.client='admin'"),
        ("src/home.ts","import './home.css';export function render(url,req){return `<h1>home ${req.method} ${url}</h1>`}"),
        ("src/admin.ts","import './admin.css';export function render(){return '<h1>admin</h1>'}"),
        ("src/home.css","h1{color:red}"),("src/admin.css","h1{color:blue}"),
    ])
}
fn config(p: &ferrite_test::TempProject) -> ferrite::ResolvedConfig {
    let mut c = p.resolve_config_mode("production");
    c.runtime.backend = "rquickjs".into();
    c.base = "/app/".into();
    c.ssr.entry = Some("src/home.ts".into());
    c.ssr.entries = vec![ferrite::config::SsrRouteEntry {
        route: "/admin/*".into(),
        entry: "src/admin.ts".into(),
        shell: Some("admin.html".into()),
    }];
    c
}
async fn html(adapter: &dyn SsrAdapter, path: &str) -> String {
    adapter
        .render(
            SsrHttpRequest {
                method: "POST".into(),
                uri: path.into(),
                headers: vec![],
                body: vec![],
            },
            Default::default(),
        )
        .await
        .unwrap()
        .into_string()
        .await
        .unwrap()
}
#[tokio::test]
async fn dev_shells_load_configured_documents_and_revalidate_default_index() {
    let custom = ferrite_test::TempProject::new(&[
        (
            "admin.html",
            "<html><head><title>CUSTOM</title></head><body><!--ssr-outlet--></body></html>",
        ),
        (
            "src/entry-server.js",
            "export function render() { return '<h1>custom</h1>'; }",
        ),
    ]);
    let mut custom_config = custom.resolve_config_mode("production");
    custom_config.runtime.backend = "rquickjs".into();
    custom_config.ssr.entry = Some("src/entry-server.js".into());
    custom_config.ssr.shell = Some("admin.html".into());
    let server = ferrite::DevServer::new_without_watcher(custom_config.clone(), vec![])
        .await
        .unwrap();
    let adapter = ferrite::create_dev_ssr_adapter(&server, &custom_config, None)
        .await
        .unwrap();
    let rendered = html(adapter.as_ref(), "/").await;
    assert!(
        rendered.contains("CUSTOM") && rendered.contains("<h1>custom</h1>"),
        "{rendered}"
    );
    server.close();

    let project = ferrite_test::TempProject::new(&[
        (
            "index.html",
            "<html><head><title>BEFORE</title></head><body><!--ssr-outlet--></body></html>",
        ),
        (
            "src/entry-server.js",
            "export function render() { return '<h1>home</h1>'; }",
        ),
    ]);
    let mut config = project.resolve_config_mode("production");
    config.runtime.backend = "rquickjs".into();
    config.ssr.entry = Some("src/entry-server.js".into());
    let server = ferrite::DevServer::new_without_watcher(config.clone(), vec![])
        .await
        .unwrap();
    let adapter = ferrite::create_dev_ssr_adapter(&server, &config, None)
        .await
        .unwrap();
    assert!(html(adapter.as_ref(), "/").await.contains("BEFORE"));
    std::fs::write(
        project.root.join("index.html"),
        "<html><head><title>AFTER</title></head><body><!--ssr-outlet--></body></html>",
    )
    .unwrap();
    let rendered = html(adapter.as_ref(), "/").await;
    assert!(
        rendered.contains("AFTER") && !rendered.contains("BEFORE"),
        "{rendered}"
    );
    server.close();
}

#[tokio::test]
async fn selected_documents_isolate_css_revalidate_shells_and_prerender() {
    let p = fixture();
    let c = config(&p);
    let server = ferrite::DevServer::new_without_watcher(c.clone(), vec![])
        .await
        .unwrap();
    let adapter = ferrite::create_dev_ssr_adapter(
        &server,
        &c,
        Some(&std::fs::read_to_string(p.root.join("index.html")).unwrap()),
    )
    .await
    .unwrap();
    server.set_ssr_adapter(adapter.clone()).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = server.router();
    let serving = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
    socket
        .write_all(
            b"POST /app/admin/users?x=1 HTTP/1.0\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n",
        )
        .await
        .unwrap();
    let mut response = String::new();
    socket.read_to_string(&mut response).await.unwrap();
    serving.abort();
    assert!(
        response.starts_with("HTTP/1.0 200")
            && response.contains("ADMIN")
            && response.contains("admin.css")
            && !response.contains("home.css"),
        "{response}"
    );
    let admin = html(adapter.as_ref(), "/app/admin/users?x=1").await;
    assert!(
        admin.contains("ADMIN") && admin.contains("admin.css") && !admin.contains("home.css"),
        "{admin}"
    );
    let home = html(adapter.as_ref(), "/app/").await;
    assert!(
        home.contains("HOME") && home.contains("home.css") && !home.contains("admin.css"),
        "{home}"
    );
    std::fs::write(
        p.root.join("admin.html"),
        "<head><title>UPDATED</title></head><main><!--ssr-outlet--></main>",
    )
    .unwrap();
    assert!(html(adapter.as_ref(), "/app/admin")
        .await
        .contains("UPDATED"));
    let builder = ferrite::Builder::new(c.clone(), vec![]);
    let reports = builder.build_app().await.unwrap();
    let artifact = ferrite::SsrRendererArtifact::read(&reports[1].out_dir).unwrap();
    assert_eq!(artifact.version, 2);
    assert_eq!(artifact.documents.len(), 2);
    for doc in &artifact.documents {
        assert!(!doc
            .graph
            .modules
            .iter()
            .any(|module| module.code.contains("ssr-route-dispatch")));
    }
    let built = artifact
        .clone()
        .into_adapter(
            Arc::new(ferrite::runtime::quickjs::QuickJsRuntime::with_defaults()),
            std::fs::read_to_string(p.root.join("dist/index.html")).unwrap(),
            "/app/",
        )
        .unwrap();
    let admin = html(built.as_ref(), "/app/admin").await;
    let home = html(built.as_ref(), "/app/").await;
    let admin_css = &artifact
        .documents
        .iter()
        .find(|d| d.route.is_some())
        .unwrap()
        .stylesheets[0];
    let home_css = &artifact
        .documents
        .iter()
        .find(|d| d.route.is_none())
        .unwrap()
        .stylesheets[0];
    assert!(
        admin.contains("UPDATED") && admin.contains(admin_css) && !admin.contains(home_css),
        "{admin}"
    );
    assert!(
        home.contains(home_css) && !home.contains(admin_css),
        "{home}"
    );
    builder
        .prerender(&["/".into(), "/admin/users".into()])
        .await
        .unwrap();
    let static_admin = std::fs::read_to_string(p.root.join("dist/admin/users/index.html")).unwrap();
    assert!(static_admin.contains("UPDATED") && !static_admin.contains(home_css));
}
#[tokio::test]
async fn nested_base_prefix_is_not_stripped_twice_for_ssr_route_selection() {
    let p = fixture();
    let mut c = config(&p);
    c.ssr.routes = Some(vec!["/admin/*".into()]);
    let server = ferrite::DevServer::new_without_watcher(c.clone(), vec![])
        .await
        .unwrap();
    let adapter = ferrite::create_dev_ssr_adapter(
        &server,
        &c,
        Some(&std::fs::read_to_string(p.root.join("index.html")).unwrap()),
    )
    .await
    .unwrap();
    server.set_ssr_adapter(adapter).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = server.router();
    let serving = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
    socket
        .write_all(b"POST /app/app/admin HTTP/1.0\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n")
        .await
        .unwrap();
    let mut response = String::new();
    socket.read_to_string(&mut response).await.unwrap();
    serving.abort();
    assert!(
        !response.starts_with("HTTP/1.0 200") || !response.contains("<h1>admin</h1>"),
        "base-relative /app/admin must not be reinterpreted as /admin: {response}"
    );
}

#[tokio::test]
async fn document_artifacts_reject_duplicate_routes_and_invalid_shells() {
    let p = fixture();
    let c = config(&p);
    let report = ferrite::Builder::new(c, vec![]).build_app().await.unwrap();
    let mut artifact = ferrite::SsrRendererArtifact::read(&report[1].out_dir).unwrap();
    artifact.documents.push(artifact.documents[0].clone());
    assert!(artifact.validate().is_err());
    artifact.documents.pop();
    artifact.documents[0].shell = Some("no outlet".into());
    assert!(artifact.validate().is_err());
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "fresh feature-enabled CLI, process-streamed static generation"]
async fn cli_streamed_documents_prerender_without_node() {
    let p = fixture();
    std::fs::write(p.root.join("ferrite.toml"),"base=\"/app/\"\n[ssr]\nentry=\"src/home.ts\"\nstreaming=true\nprerender=[\"/\",\"/admin\"]\n[[ssr.entries]]\nroute=\"/admin\"\nentry=\"src/admin.ts\"\nshell=\"admin.html\"\n[runtime]\nbackend=\"rquickjs\"\n").unwrap();
    for name in ["home", "admin"] {
        std::fs::write(p.root.join(format!("src/{name}.ts")),format!("import './{name}.css';export function render(){{return new ReadableStream({{start(c){{c.enqueue('<h1>{name}</h1>');c.close();}}}})}}")).unwrap();
    }
    let cli = std::env::var_os("FERRITE_CLI_PATH").expect("fresh CLI required");
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        tokio::process::Command::new(cli)
            .arg("prerender")
            .current_dir(&p.root)
            .env("PATH", "")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        output.status.success(),
        "{} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let home = std::fs::read_to_string(p.root.join("dist/index.html")).unwrap();
    let admin = std::fs::read_to_string(p.root.join("dist/admin/index.html")).unwrap();
    assert!(
        home.contains("HOME") && home.contains("<h1>home</h1>") && !home.contains("admin-"),
        "{home}"
    );
    assert!(
        admin.contains("ADMIN") && admin.contains("<h1>admin</h1>") && !admin.contains("home-"),
        "{admin}"
    );
    assert!(!p.root.join("dist/server").exists());
}

#[tokio::test]
async fn legacy_manifest_only_renderer_remains_readable_and_executable() {
    let p = fixture();
    let mut c = config(&p);
    c.ssr.entries.clear();
    let reports = ferrite::Builder::new(c, vec![]).build_app().await.unwrap();
    std::fs::remove_file(reports[1].out_dir.join("renderer.json")).unwrap();
    let legacy = ferrite::SsrRendererArtifact::read(&reports[1].out_dir).unwrap();
    assert_eq!(legacy.version, 1);
    assert!(legacy.documents.is_empty());
    let adapter = legacy
        .into_adapter(
            Arc::new(ferrite::runtime::quickjs::QuickJsRuntime::with_defaults()),
            std::fs::read_to_string(p.root.join("dist/index.html")).unwrap(),
            "/app/",
        )
        .unwrap();
    assert!(html(adapter.as_ref(), "/app/legacy?x=1")
        .await
        .contains("home POST /app/legacy?x=1"));
}

#[tokio::test]
async fn nested_shell_relative_modules_and_island_dependencies_join_import_map() {
    let p = fixture();
    std::fs::create_dir_all(p.root.join("layouts")).unwrap();
    std::fs::write(
        p.root.join("layouts/admin.html"),
        "<!doctype html><html><body><!--ssr-outlet--><script type=\"module\" src=\"./admin-client.js\"></script></body></html>",
    )
    .unwrap();
    std::fs::write(
        p.root.join("layouts/admin-client.js"),
        "console.log('admin');",
    )
    .unwrap();
    std::fs::write(
        p.root.join("src/counter.js"),
        "import { dep } from 'dep'; export const island = dep;",
    )
    .unwrap();
    std::fs::create_dir_all(p.root.join("node_modules/dep")).unwrap();
    std::fs::write(
        p.root.join("node_modules/dep/package.json"),
        r#"{"name":"dep","version":"1.0.0","main":"index.js"}"#,
    )
    .unwrap();
    std::fs::write(
        p.root.join("node_modules/dep/index.js"),
        "export const dep = 'dep';",
    )
    .unwrap();

    let mut c = config(&p);
    c.npm.dev_strategy = "import-map".into();
    c.ssr
        .islands
        .insert("counter".into(), "src/counter.js".into());
    let server = ferrite::DevServer::new_without_watcher(c, vec![])
        .await
        .unwrap();
    let html = server
        .transform_index_html("/layouts/admin.html")
        .await
        .unwrap();
    assert!(
        html.contains("src=\"/app/layouts/admin-client.js\""),
        "nested shell script must resolve relative to the shell: {html}"
    );
    assert!(
        html.contains("type=\"importmap\"") && html.contains("\"dep\""),
        "island dependency closure must populate the import map: {html}"
    );
}

#[tokio::test]
async fn clean_ssr_only_build_succeeds_without_client_shells() {
    let p = fixture();
    let c = config(&p);
    let report = ferrite::Builder::new(c, vec![])
        .build("ssr")
        .await
        .expect("SSR-only compilation must not require client output");
    let artifact = ferrite::SsrRendererArtifact::read(&report.out_dir).unwrap();
    assert!(artifact.documents.is_empty());
}

#[tokio::test]
async fn custom_shell_documents_do_not_require_default_index_html() {
    let p = ferrite_test::TempProject::new(&[
        (
            "admin.html",
            "<html><head><title>ADMIN</title></head><body><!--ssr-outlet--><script type='module' src='/src/admin-client.js'></script></body></html>",
        ),
        ("src/admin-client.js", "globalThis.client='admin'"),
        ("src/admin.ts", "export function render(){return '<h1>admin</h1>'}"),
    ]);
    let mut c = p.resolve_config_mode("production");
    c.runtime.backend = "rquickjs".into();
    c.ssr.entries = vec![ferrite::config::SsrRouteEntry {
        route: "/admin/*".into(),
        entry: "src/admin.ts".into(),
        shell: Some("admin.html".into()),
    }];
    let reports = ferrite::Builder::new(c, vec![]).build_app().await.unwrap();
    let artifact = ferrite::SsrRendererArtifact::read(&reports[1].out_dir).unwrap();
    assert_eq!(artifact.documents.len(), 1);
    assert!(artifact.documents[0].shell.is_some());
    assert!(!artifact.requires_default_shell());
    let adapter = artifact
        .into_adapter(
            Arc::new(ferrite::runtime::quickjs::QuickJsRuntime::with_defaults()),
            String::new(),
            "/",
        )
        .unwrap();
    assert!(html(adapter.as_ref(), "/admin/users")
        .await
        .contains("<h1>admin</h1>"));
}

#[tokio::test]
async fn dot_slash_fallback_ssr_entry_matches_built_manifest() {
    let p = fixture();
    let mut c = config(&p);
    c.ssr.entry = Some("./src/home.ts".into());
    let reports = ferrite::Builder::new(c, vec![]).build_app().await.unwrap();
    let artifact = ferrite::SsrRendererArtifact::read(&reports[1].out_dir).unwrap();
    assert!(artifact
        .documents
        .iter()
        .any(|document| document.route.is_none()));
}

#[tokio::test]
async fn client_build_after_ssr_completes_document_artifact() {
    let p = fixture();
    let c = config(&p);
    let builder = ferrite::Builder::new(c, vec![]);
    builder.build("ssr").await.unwrap();
    assert!(
        ferrite::SsrRendererArtifact::read(&p.root.join("dist/server"))
            .unwrap()
            .documents
            .is_empty()
    );
    builder.build("client").await.unwrap();
    let artifact = ferrite::SsrRendererArtifact::read(&p.root.join("dist/server")).unwrap();
    assert_eq!(artifact.documents.len(), 2);
    assert!(artifact
        .documents
        .iter()
        .any(|document| document.route.as_deref() == Some("/admin/*") && document.shell.is_some()));
}

#[tokio::test]
async fn base_matching_directory_modules_keep_their_project_path() {
    let p = fixture();
    std::fs::create_dir_all(p.root.join("app")).unwrap();
    std::fs::write(p.root.join("app/main.js"), "console.log('base-collision');").unwrap();
    std::fs::write(
        p.root.join("collision.html"),
        "<html><body><script type=\"module\" src=\"./app/main.js\"></script></body></html>",
    )
    .unwrap();
    let c = config(&p);
    let server = ferrite::DevServer::new_without_watcher(c, vec![])
        .await
        .unwrap();
    let html = server
        .transform_index_html("/collision.html")
        .await
        .unwrap();
    assert!(
        html.contains("src=\"/app/app/main.js\""),
        "project /app/main.js needs the base added to its full root path: {html}"
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = server.router();
    let serving = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
    socket
        .write_all(b"GET /app/app/main.js HTTP/1.0\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let mut response = String::new();
    socket.read_to_string(&mut response).await.unwrap();
    serving.abort();
    assert!(
        response.starts_with("HTTP/1.0 200") && response.contains("base-collision"),
        "{response}"
    );
}

#[tokio::test]
async fn adding_ssr_route_rebuilds_instead_of_using_stale_server_manifest() {
    let p = fixture();
    let mut c = config(&p);
    ferrite::Builder::new(c.clone(), vec![])
        .build_app()
        .await
        .unwrap();
    std::fs::write(
        p.root.join("src/users.ts"),
        "export function render(){return '<h1>users</h1>'}",
    )
    .unwrap();
    c.ssr.entries.push(ferrite::config::SsrRouteEntry {
        route: "/users/*".into(),
        entry: "src/users.ts".into(),
        shell: None,
    });
    ferrite::Builder::new(c, vec![]).build_app().await.expect(
        "integrated build must rebuild SSR instead of completing from the stale server manifest",
    );
    let artifact = ferrite::SsrRendererArtifact::read(&p.root.join("dist/server")).unwrap();
    assert!(artifact
        .documents
        .iter()
        .any(|document| document.route.as_deref() == Some("/users/*")));
}

#[tokio::test]
async fn removing_ssr_entry_discards_stale_server_output() {
    let p = fixture();
    let mut c = config(&p);
    ferrite::Builder::new(c.clone(), vec![])
        .build_app()
        .await
        .unwrap();
    assert!(p.root.join("dist/server/renderer.json").is_file());
    std::fs::create_dir_all(p.root.join("public/server")).unwrap();
    std::fs::write(
        p.root.join("public/server/ssr-manifest.json"),
        "public asset, not SSR metadata",
    )
    .unwrap();
    c.ssr.entry = None;
    c.ssr.entries.clear();
    ferrite::Builder::new(c, vec![]).build_app().await.unwrap();
    assert!(
        !p.root.join("dist/server/renderer.json").exists()
            && !p.root.join("dist/server/manifest.json").exists(),
        "integrated client-only rebuild must disable stale SSR output"
    );
    assert_eq!(
        std::fs::read_to_string(p.root.join("dist/server/ssr-manifest.json")).unwrap(),
        "public asset, not SSR metadata"
    );
    let mut stack = vec![p.root.join("dist/server")];
    let mut files = Vec::new();
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                files.push(path);
            }
        }
    }
    assert_eq!(files, vec![p.root.join("dist/server/ssr-manifest.json")]);
    assert!(p.root.join("dist/index.html").is_file());
}

#[tokio::test]
async fn relative_base_documents_route_and_rewrite_assets_by_depth() {
    let p = fixture();
    let mut c = config(&p);
    c.base = "./".into();
    let server = ferrite::DevServer::new_without_watcher(c.clone(), vec![])
        .await
        .unwrap();
    let dev_adapter = ferrite::create_dev_ssr_adapter(
        &server,
        &c,
        Some(&std::fs::read_to_string(p.root.join("index.html")).unwrap()),
    )
    .await
    .unwrap();
    let dev_nested = html(dev_adapter.as_ref(), "/admin/users?x=1").await;
    assert!(dev_nested.contains("<h1>admin</h1>"), "{dev_nested}");
    server.close();

    let reports = ferrite::Builder::new(c.clone(), vec![])
        .build_app()
        .await
        .unwrap();
    let artifact = ferrite::SsrRendererArtifact::read(&reports[1].out_dir).unwrap();
    let built = artifact
        .into_adapter(
            Arc::new(ferrite::runtime::quickjs::QuickJsRuntime::with_defaults()),
            std::fs::read_to_string(p.root.join("dist/index.html")).unwrap(),
            "./",
        )
        .unwrap();
    let nested = html(built.as_ref(), "/admin/users?x=1").await;
    assert!(nested.contains("<h1>admin</h1>"), "{nested}");
    assert!(nested.contains("../assets/"), "{nested}");
    assert!(nested.contains("../ssr-assets/"), "{nested}");
    assert!(!nested.contains("src='./assets/"), "{nested}");
    let root = html(built.as_ref(), "/").await;
    assert!(root.contains("<h1>home"), "{root}");
    assert!(root.contains("./assets/"), "{root}");
    assert!(root.contains("./ssr-assets/"), "{root}");
}

#[tokio::test]
async fn built_ssr_reuses_client_style_urls_without_changing_order() {
    let p = ferrite_test::TempProject::new(&[
        (
            "index.html",
            "<html><head></head><body><!--ssr-outlet--><script type='module' src='/src/main.js'></script></body></html>",
        ),
        ("src/main.js", "import './shared.css';"),
        (
            "src/entry-server.js",
            "import './server.css';import './shared.css';export function render(){return '<h1>styled</h1>'}",
        ),
        ("src/shared.css", "h1{color:red}"),
        ("src/server.css", "h1{background:blue}"),
    ]);
    let mut c = p.resolve_config_mode("production");
    c.runtime.backend = "rquickjs".into();
    c.ssr.entry = Some("src/entry-server.js".into());
    let reports = ferrite::Builder::new(c.clone(), vec![])
        .build_app()
        .await
        .unwrap();
    let artifact = ferrite::SsrRendererArtifact::read(&reports[1].out_dir).unwrap();
    assert_eq!(artifact.stylesheets.len(), 2, "{:?}", artifact.stylesheets);
    assert_eq!(
        artifact.client_stylesheets.len(),
        1,
        "{:?}",
        artifact.client_stylesheets
    );
    let shared = &artifact.client_stylesheets[0];
    let server = artifact
        .stylesheets
        .iter()
        .find(|file| *file != shared)
        .unwrap();
    let adapter = artifact
        .clone()
        .into_adapter(
            Arc::new(ferrite::runtime::quickjs::QuickJsRuntime::with_defaults()),
            std::fs::read_to_string(p.root.join("dist/index.html")).unwrap(),
            "/",
        )
        .unwrap();
    let rendered = html(adapter.as_ref(), "/").await;
    assert!(rendered.contains("<h1>styled</h1>"), "{rendered}");
    assert_eq!(
        rendered.matches("rel=\"stylesheet\"").count(),
        3,
        "{rendered}"
    );
    assert_eq!(rendered.matches("ssr-assets").count(), 1, "{rendered}");
    let shared_url = format!("/{shared}");
    let server_url = format!("/ssr-assets/{server}");
    let shell_shared = rendered.find(&shared_url).unwrap() + shared_url.len();
    let injected_shared = rendered[shell_shared..].find(&shared_url).unwrap() + shell_shared;
    let injected_server = rendered.find(&server_url).unwrap();
    assert!(
        injected_server < injected_shared,
        "SSR style order changed: {rendered}"
    );

    let alternate_shell = artifact
        .into_adapter(
            Arc::new(ferrite::runtime::quickjs::QuickJsRuntime::with_defaults()),
            "<html><head></head><body><!--ssr-outlet--></body></html>".to_string(),
            "/",
        )
        .unwrap();
    let alternate = html(alternate_shell.as_ref(), "/").await;
    assert!(
        alternate.contains(&shared_url) && alternate.contains(&server_url),
        "{alternate}"
    );
}
