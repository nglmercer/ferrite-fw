//! Shared generation profiles and no-overwrite publication.
use ferrite_core::{FerriteError, Result};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateProfile {
    pub framework: &'static str,
    pub language: &'static str,
    pub rendering: &'static str,
    pub compiler_host: &'static str,
    pub ssr_runtime: Option<&'static str>,
    pub framework_version: Option<&'static str>,
    pub support: crate::registry::Support,
}
pub const TEMPLATES: &[TemplateProfile] = &[
    TemplateProfile {
        framework: "vanilla",
        language: "js",
        rendering: "client",
        compiler_host: "native",
        ssr_runtime: None,
        framework_version: None,
        support: crate::registry::Support::Experimental,
    },
    TemplateProfile {
        framework: "vanilla",
        language: "ts",
        rendering: "client",
        compiler_host: "native",
        ssr_runtime: None,
        framework_version: None,
        support: crate::registry::Support::Experimental,
    },
];

pub const REACT_VERSION: &str = "19.2.0";
pub const REACT_REFRESH_VERSION: &str = "0.17.0";
pub const REACT_TEMPLATES: &[TemplateProfile] = &[
    TemplateProfile {
        framework: "react",
        language: "js",
        rendering: "client",
        compiler_host: "native",
        ssr_runtime: None,
        framework_version: Some(REACT_VERSION),
        support: crate::registry::Support::Experimental,
    },
    TemplateProfile {
        framework: "react",
        language: "ts",
        rendering: "client",
        compiler_host: "native",
        ssr_runtime: None,
        framework_version: Some(REACT_VERSION),
        support: crate::registry::Support::Experimental,
    },
    TemplateProfile {
        framework: "react",
        language: "js",
        rendering: "ssr",
        compiler_host: "native",
        ssr_runtime: Some("rquickjs"),
        framework_version: Some(REACT_VERSION),
        support: crate::registry::Support::Experimental,
    },
    TemplateProfile {
        framework: "react",
        language: "ts",
        rendering: "ssr",
        compiler_host: "native",
        ssr_runtime: Some("rquickjs"),
        framework_version: Some(REACT_VERSION),
        support: crate::registry::Support::Experimental,
    },
];

pub const VUE_TEMPLATES: &[TemplateProfile] = &[
    TemplateProfile {
        framework: "vue",
        language: "js",
        rendering: "client",
        compiler_host: "embedded",
        ssr_runtime: None,
        framework_version: Some(crate::registry::VUE_NODE.framework_version),
        support: crate::registry::Support::Experimental,
    },
    TemplateProfile {
        framework: "vue",
        language: "ts",
        rendering: "client",
        compiler_host: "embedded",
        ssr_runtime: None,
        framework_version: Some(crate::registry::VUE_NODE.framework_version),
        support: crate::registry::Support::Experimental,
    },
    TemplateProfile {
        framework: "vue",
        language: "js",
        rendering: "ssr",
        compiler_host: "embedded",
        ssr_runtime: Some("rquickjs"),
        framework_version: Some(crate::registry::VUE_NODE.framework_version),
        support: crate::registry::Support::Experimental,
    },
    TemplateProfile {
        framework: "vue",
        language: "ts",
        rendering: "ssr",
        compiler_host: "embedded",
        ssr_runtime: Some("rquickjs"),
        framework_version: Some(crate::registry::VUE_NODE.framework_version),
        support: crate::registry::Support::Experimental,
    },
];
pub const SVELTE_TEMPLATES: &[TemplateProfile] = &[
    TemplateProfile {
        framework: "svelte",
        language: "js",
        rendering: "client",
        compiler_host: "embedded",
        ssr_runtime: None,
        framework_version: Some(crate::registry::SVELTE_NODE.framework_version),
        support: crate::registry::Support::Experimental,
    },
    TemplateProfile {
        framework: "svelte",
        language: "ts",
        rendering: "client",
        compiler_host: "embedded",
        ssr_runtime: None,
        framework_version: Some(crate::registry::SVELTE_NODE.framework_version),
        support: crate::registry::Support::Experimental,
    },
    TemplateProfile {
        framework: "svelte",
        language: "js",
        rendering: "ssr",
        compiler_host: "embedded",
        ssr_runtime: Some("rquickjs"),
        framework_version: Some(crate::registry::SVELTE_NODE.framework_version),
        support: crate::registry::Support::Experimental,
    },
    TemplateProfile {
        framework: "svelte",
        language: "ts",
        rendering: "ssr",
        compiler_host: "embedded",
        ssr_runtime: Some("rquickjs"),
        framework_version: Some(crate::registry::SVELTE_NODE.framework_version),
        support: crate::registry::Support::Experimental,
    },
];

pub fn select(
    framework: &str,
    language: &str,
    rendering: &str,
) -> Result<&'static TemplateProfile> {
    let selected = crate::registry::descriptor(framework).and_then(|descriptor| {
        descriptor
            .template_variants
            .iter()
            .find(|profile| profile.language == language && profile.rendering == rendering)
    });
    selected.ok_or_else(|| {
        let available = crate::registry::FRAMEWORKS.iter().flat_map(|descriptor| descriptor.template_variants)
            .map(|profile| format!("{}/{}/{}", profile.framework, profile.language, profile.rendering))
            .collect::<Vec<_>>().join(", ");
        FerriteError::Config(format!("unavailable generation profile {framework}/{language}/{rendering}; available: {available}; SSR requires a validated renderer and hydration profile"))
    })
}

pub fn files(profile: &TemplateProfile, name: &str) -> Result<BTreeMap<String, String>> {
    // The public library API must validate, too; callers cannot invent profiles.
    let canonical = select(profile.framework, profile.language, profile.rendering)?;
    let transitional_node = matches!(profile.framework, "vue" | "svelte")
        && profile.compiler_host == "node"
        && canonical.compiler_host == "embedded";
    let experimental_rust_host = profile.framework == "vue"
        && profile.compiler_host == "rust"
        && canonical.compiler_host == "embedded";
    let host_allowed = profile.compiler_host == canonical.compiler_host
        || transitional_node
        || experimental_rust_host;
    let equivalent_except_host = profile.framework == canonical.framework
        && profile.language == canonical.language
        && profile.rendering == canonical.rendering
        && profile.ssr_runtime == canonical.ssr_runtime
        && profile.framework_version == canonical.framework_version
        && profile.support == canonical.support;
    if !host_allowed || !equivalent_except_host {
        return Err(FerriteError::Config(format!(
            "unsupported generation profile {}/{}/{}: requested host={}, version={:?}, support={}; available host={}, version={:?}, support={}; use scaffold::select to obtain the supported profile",
            profile.framework, profile.language, profile.rendering,
            profile.compiler_host, profile.framework_version, profile.support.label(),
            canonical.compiler_host, canonical.framework_version, canonical.support.label(),
        )));
    }
    if profile.rendering == "ssr" {
        return (match profile.framework {
            "react" => react_ssr_files,
            "vue" => vue_ssr_files,
            "svelte" => svelte_ssr_files,
            _ => return Err(FerriteError::Config("unavailable SSR scaffold".into())),
        })(
            name,
            profile.language,
            profile.compiler_host,
            profile.ssr_runtime.ok_or_else(|| {
                FerriteError::Config("SSR profile requires an explicit runtime".into())
            })?,
        );
    }
    let extension = profile.language;
    let mut files = BTreeMap::new();
    let main = if extension == "ts" {
        "const button = document.querySelector<HTMLButtonElement>('#counter');\nif (!button) throw new Error('missing #counter');\n"
    } else {
        "const button = document.querySelector('#counter');\nif (!(button instanceof HTMLButtonElement)) throw new Error('missing #counter');\n"
    };
    files.insert(format!("src/main.{extension}"), format!("import './style.css';\n{main}let count = 0;\nbutton.addEventListener('click', () => {{ count += 1; button.textContent = `count: ${{count}}`; }});\n"));
    files.insert("index.html".into(), format!("<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><link rel=\"icon\" href=\"/favicon.svg\"><title>Ferrite app</title></head><body><main id=\"app\"><h1>Hello Ferrite</h1><button id=\"counter\" type=\"button\">count: 0</button></main><script type=\"module\" src=\"/src/main.{extension}\"></script></body></html>\n"));
    files.insert("src/style.css".into(), "body { font-family: system-ui; margin: 3rem; } button { padding: .5rem 1rem; cursor: pointer; background-color: rgb(0, 128, 0); }\n".into());
    files.insert(
        "ferrite.toml".into(),
        "[server]\nport = 5173\n\n[build]\nentries = [\"index.html\"]\n".into(),
    );
    files.insert("public/favicon.svg".into(), "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 32 32\"><rect width=\"32\" height=\"32\" rx=\"6\" fill=\"#983b24\"/><path d=\"M10 8h14v4H14v4h8v4h-8v6h-4z\" fill=\"white\"/></svg>\n".into());
    files.insert("package.json".into(), format!("{}\n", serde_json::to_string_pretty(&serde_json::json!({
        "name": name, "private": true, "type": "module", "scripts": {"dev":"ferrite dev", "build":"ferrite build", "preview":"ferrite preview"}, "dependencies": {}, "devDependencies": {}
    }))?));
    files.insert(
        ".gitignore".into(),
        ".ferrite/\ndist/\nnode_modules\n.env.local\n".into(),
    );
    files.insert(
        "src/ferrite-env.d.ts".into(),
        "declare module '*.css';\n".into(),
    );
    if extension == "ts" {
        files.insert("tsconfig.json".into(), "{\n  \"compilerOptions\": {\"target\": \"ES2022\", \"module\": \"ESNext\", \"moduleResolution\": \"Bundler\", \"lib\": [\"ES2022\", \"DOM\"], \"strict\": true, \"noEmit\": true},\n  \"include\": [\"src\"]\n}\n".into());
    }
    files.insert("README.md".into(), format!("# {name}\n\nRun `ferrite install`, then `ferrite dev`. Click the counter to verify interaction.\nRun `ferrite build` and `ferrite preview` to verify production behavior.\n\nThis is a client application; it has no SSR renderer. JavaScript/TypeScript\ntranspilation uses Ferrite's native compiler. TypeScript transpilation does not\nperform type checking; the tsconfig provides editor settings.\n"));
    if profile.framework == "react" {
        react_files(profile, name, &mut files)?;
    } else if profile.framework != "vanilla" {
        component_files(profile, name, &mut files)?;
    }
    Ok(files)
}

fn react_files(
    profile: &TemplateProfile,
    name: &str,
    files: &mut BTreeMap<String, String>,
) -> Result<()> {
    let typed = profile.language == "ts";
    let extension = if typed { "tsx" } else { "jsx" };
    files.remove(&format!("src/main.{}", profile.language));
    files.insert(format!("src/main.{extension}"), "import './style.css';\nimport { createRoot } from 'react-dom/client';\nimport App from './App';\nconst target = document.querySelector('#app');\nif (!target) throw new Error('missing #app');\ncreateRoot(target).render(<App />);\n".into());
    files.insert(format!("src/App.{extension}"), format!("import {{ useState }} from 'react';\nexport default function App() {{\n  const [count, setCount] = useState{}(0);\n  return <><h1>Hello Ferrite + React</h1><button id=\"counter\" type=\"button\" onClick={{() => setCount(count + 1)}}>count: {{count}}</button></>;\n}}\n", if typed { "<number>" } else { "" }));
    let html = files.get_mut("index.html").unwrap();
    *html = html
        .replace(
            "<h1>Hello Ferrite</h1><button id=\"counter\" type=\"button\">count: 0</button>",
            "",
        )
        .replace(
            &format!("src/main.{}", profile.language),
            &format!("src/main.{extension}"),
        );
    let mut dev = serde_json::json!({"react-refresh": REACT_REFRESH_VERSION});
    if typed {
        dev["@types/react"] = serde_json::json!("19.2.0");
        dev["@types/react-dom"] = serde_json::json!("19.2.0");
        let config = files.get_mut("tsconfig.json").unwrap();
        *config = config.replace(
            "\"strict\": true",
            "\"jsx\": \"react-jsx\", \"strict\": true",
        );
    }
    files.insert("package.json".into(), format!("{}\n", serde_json::to_string_pretty(&serde_json::json!({
        "name": name, "private": true, "type": "module",
        "scripts": {"dev":"ferrite dev", "build":"ferrite build", "preview":"ferrite preview"},
        "dependencies": {"react": REACT_VERSION, "react-dom": REACT_VERSION}, "devDependencies": dev
    }))?));
    files.insert("ferrite.toml".into(), "[framework]\nenabled = [\"react\"]\ncompiler_host = \"native\"\n\n[react]\nruntime = \"automatic\"\nimport_source = \"react\"\nrefresh = true\n\n[server]\nport = 5173\n\n[build]\nentries = [\"index.html\"]\n".into());
    files.insert("README.md".into(), format!("# {name}\n\nExperimental React {REACT_VERSION} client profile. Run `ferrite install`,\nthen `ferrite dev`. Click the counter, edit `src/App.{extension}`, then run\n`ferrite build` and `ferrite preview` to verify production interaction.\n\nCompilation and Refresh instrumentation use the native compiler; Node is not\nrequired. Compatible component edits preserve state; hook signature changes\nreset it, and unsafe export boundaries reload the document.\nThis profile has no SSR renderer or hydration entry. TypeScript transpilation\ndoes not perform type checking; editor types are installed through Ferrite.\nComplete checker integration remains unavailable.\n"));
    Ok(())
}

fn component_files(
    profile: &TemplateProfile,
    name: &str,
    files: &mut BTreeMap<String, String>,
) -> Result<()> {
    let language = profile.language;
    let typed = language == "ts";
    let tag = if typed { " lang=\"ts\"" } else { "" };
    let (version, component, main) = match profile.framework {
        "vue" => (
            crate::registry::VUE_NODE.framework_version,
            format!("<script setup{tag}>\nimport {{ ref }} from 'vue';\nconst count = ref{}(0);\n</script>\n<template><h1>Hello Ferrite + Vue</h1><button id=\"counter\" @click=\"count += 1\">count: {{{{ count }}}}</button></template>\n<style scoped>button {{ padding: .5rem 1rem; color: rgb(128, 0, 0); }}</style>\n", if typed { "<number>" } else { "" }),
            "import './style.css';\nimport { createApp } from 'vue';\nimport App from './App.vue';\ncreateApp(App).mount('#app');\n".to_string(),
        ),
        "svelte" => (
            crate::registry::SVELTE_NODE.framework_version,
            format!("<script{tag}>\nlet count{} = $state(0);\n</script>\n<h1>Hello Ferrite + Svelte</h1><button id=\"counter\" onclick={{() => count += 1}}>count: {{count}}</button>\n<style>button {{ padding: .5rem 1rem; color: rgb(128, 0, 0); }}</style>\n", if typed { ": number" } else { "" }),
            "import './style.css';\nimport { mount } from 'svelte';\nimport App from './App.svelte';\nconst target = document.querySelector('#app');\nif (!target) throw new Error('missing #app');\nmount(App, { target });\n".to_string(),
        ),
        _ => return Err(FerriteError::Config("no component scaffold implementation".into())),
    };
    files.insert(format!("src/main.{language}"), main);
    files.insert(format!("src/App.{}", profile.framework), component);
    let html = files.get_mut("index.html").unwrap();
    *html = html.replace(
        "<h1>Hello Ferrite</h1><button id=\"counter\" type=\"button\">count: 0</button>",
        "",
    );
    let dev_dependencies = if profile.framework == "vue" && typed {
        // Official compiler-sfc resolves imported macro types through TypeScript.
        serde_json::json!({"typescript": "5.9.3"})
    } else {
        serde_json::json!({})
    };
    files.insert("package.json".into(), format!("{}\n", serde_json::to_string_pretty(&serde_json::json!({
        "name": name, "private": true, "type": "module", "scripts": {"dev":"ferrite dev", "build":"ferrite build", "preview":"ferrite preview"}, "dependencies": {profile.framework: version}, "devDependencies": dev_dependencies
    }))?));
    files.insert("ferrite.toml".into(), format!("[framework]\nenabled = [\"{}\"]\ncompiler_host = \"{}\"\n\n[server]\nport = 5173\n\n[build]\nentries = [\"index.html\"]\n", profile.framework, profile.compiler_host));
    let types = match profile.framework {
        "vue" => "declare module '*.css';\ndeclare module '*.vue' {\n  import type { DefineComponent } from 'vue';\n  const component: DefineComponent;\n  export default component;\n}\n",
        "svelte" => "/// <reference types=\"svelte\" />\ndeclare module '*.css';\n",
        _ => unreachable!(),
    };
    files.insert("src/ferrite-env.d.ts".into(), types.into());
    let host_note = if profile.compiler_host == "embedded" {
        "Compilation uses the official compiler embedded in Ferrite's rquickjs runtime; no Node executable is required. Explicit compiler_host=node remains a transitional fallback."
    } else {
        "Install Node explicitly for the compiler host. Node is used only for official component compilation; it is not selected as an SSR runtime."
    };
    files.insert("README.md".into(), format!("# {name}\n\nExperimental {framework} {version} client profile. {host_note}\nRun `ferrite install` and `ferrite dev`. Click the counter to verify interaction.\nRun `ferrite build` and `ferrite preview` to verify production behavior.\n\nSource edits currently perform full reloads and intentionally reset state.\nThis profile has no SSR renderer or hydration entry. Transpilation does not\nperform type checking. Use the framework's official editor extension; complete\nchecker integration remains unavailable.\n", framework = profile.framework));
    Ok(())
}

/// Experimental Vue SSR source generation. Callers select compiler and runtime
/// separately; generation does not install or start either host.
/// Available through shared experimental generation profiles.
pub fn vue_ssr_files(
    name: &str,
    language: &str,
    compiler_host: &str,
    ssr_runtime: &str,
) -> Result<BTreeMap<String, String>> {
    if !matches!(compiler_host, "embedded" | "node" | "rust") || ssr_runtime != "rquickjs" {
        return Err(FerriteError::Config("experimental Vue SSR generation requires embedded, Rust-native, or transitional explicit Node compiler host, plus separate rquickjs SSR runtime; other combinations are unavailable".into()));
    }
    let mut profile = select("vue", language, "client")?.clone();
    profile.compiler_host = match compiler_host {
        "node" => "node",
        "rust" => "rust",
        _ => "embedded",
    };
    let mut generated = files(&profile, name)?;
    let main = generated
        .get_mut(&format!("src/main.{language}"))
        .expect("Vue client entry");
    *main = main.replace("createApp", "createSSRApp");
    let html = generated.get_mut("index.html").expect("Vue shell");
    *html = html.replace(
        "<main id=\"app\"></main>",
        "<main id=\"app\"><!--ssr-outlet--></main>",
    );
    if !html.contains("<!--ssr-outlet-->") {
        return Err(FerriteError::Config(
            "Vue SSR generation requires a shell outlet".into(),
        ));
    }
    generated.insert(format!("src/entry-server.{language}"), "import { createSSRApp } from 'vue';\nimport { renderToString } from 'vue/server-renderer';\nimport App from './App.vue';\nexport async function render() {\n  return await renderToString(createSSRApp(App));\n}\n".into());
    generated.get_mut("ferrite.toml").expect("Vue configuration").push_str(&format!("\n[ssr]\nentry = \"src/entry-server.{language}\"\n\n[runtime]\nbackend = \"rquickjs\"\n"));
    let mut manifest: serde_json::Value = serde_json::from_str(&generated["package.json"])?;
    manifest["scripts"]["dev"] = serde_json::json!("ferrite ssr");
    generated.insert(
        "package.json".into(),
        format!("{}\n", serde_json::to_string_pretty(&manifest)?),
    );
    let compiler_note = if compiler_host == "embedded" {
        "Compilation uses the official compiler embedded in Ferrite's rquickjs runtime; no Node executable is required."
    } else {
        "Node is explicitly required for the transitional official component compiler host."
    };
    generated.insert("README.md".into(), format!("# {name}\n\nExperimental Vue {} SSR sources. Install dependencies through Ferrite.\n{compiler_note} Rendering uses\nthe separate in-process rquickjs backend and requires a Ferrite binary built with\nthat feature. Run ferrite ssr, ferrite build and ferrite preview.\nThe server entry renders App through Vue's real renderToString API; the client\nentry hydrates through createSSRApp. Transpilation does not perform type checking.\nDevelopment template/style updates retain state; script changes reset component state through Vue HMR.\nUse ferrite prerender --route / for static generation. Type-checker integration\nand full platform release matrices remain unfinished; streaming is an experimental\nopt-in through renderToWebStream.\n", crate::registry::VUE_NODE.framework_version));
    Ok(generated)
}

/// Experimental synchronous React SSR using the public edge renderer export.
pub fn react_ssr_files(
    name: &str,
    language: &str,
    compiler_host: &str,
    ssr_runtime: &str,
) -> Result<BTreeMap<String, String>> {
    if compiler_host != "native" || ssr_runtime != "rquickjs" {
        return Err(FerriteError::Config("experimental React SSR generation requires explicit native compiler host and separate rquickjs SSR runtime".into()));
    }
    let mut generated = files(select("react", language, "client")?, name)?;
    let extension = if language == "js" { "jsx" } else { "tsx" };
    let main = generated.get_mut(&format!("src/main.{extension}")).unwrap();
    *main = main.replace("createRoot", "hydrateRoot").replace(
        "hydrateRoot(target).render(<App />)",
        "hydrateRoot(target, <App />)",
    );
    generated.insert(format!("src/entry-server.{extension}"), "import { renderToString } from 'react-dom/server.edge';\nimport App from './App';\nexport function render() { return renderToString(<App />); }\n".into());
    generated
        .get_mut(&format!("src/App.{extension}"))
        .unwrap()
        .insert_str(0, "import './style.css';\n");
    generated
        .get_mut("src/style.css")
        .unwrap()
        .push_str("button { color: rgb(128, 0, 0); }\n");
    let html = generated.get_mut("index.html").unwrap();
    *html = html.replace(
        "<main id=\"app\"></main>",
        "<main id=\"app\"><!--ssr-outlet--></main>",
    );
    generated
        .get_mut("ferrite.toml")
        .unwrap()
        .push_str(&format!(
        "\n[ssr]\nentry = \"src/entry-server.{extension}\"\n\n[runtime]\nbackend = \"rquickjs\"\n"
    ));
    let mut manifest: serde_json::Value = serde_json::from_str(&generated["package.json"])?;
    manifest["scripts"]["dev"] = serde_json::json!("ferrite ssr");
    generated.insert(
        "package.json".into(),
        format!("{}\n", serde_json::to_string_pretty(&manifest)?),
    );
    generated.insert("README.md".into(), format!("# {name}\n\nExperimental React {REACT_VERSION} synchronous SSR. Run `ferrite install`,\n`ferrite ssr`, `ferrite build` and `ferrite preview`. Native compilation and the\nrquickjs renderer requires no Node executable. The server uses the public\nreact-dom/server.edge renderToString API; the client uses hydrateRoot.\nStreaming is an experimental opt-in through renderToReadableStream; cross-platform\nstandalone acceptance remains unfinished. TypeScript transpilation does not perform type checking.\n"));
    Ok(generated)
}

/// Experimental Svelte SSR with explicit compiler and renderer hosts.
pub fn svelte_ssr_files(
    name: &str,
    language: &str,
    compiler_host: &str,
    ssr_runtime: &str,
) -> Result<BTreeMap<String, String>> {
    if !matches!(compiler_host, "embedded" | "node") || ssr_runtime != "rquickjs" {
        return Err(FerriteError::Config("experimental Svelte SSR generation requires embedded official compilation or transitional explicit Node compilation, plus separate rquickjs SSR runtime; other combinations are unavailable".into()));
    }
    let mut profile = select("svelte", language, "client")?.clone();
    profile.compiler_host = match compiler_host {
        "node" => "node",
        _ => "embedded",
    };
    let mut generated = files(&profile, name)?;
    let main = generated.get_mut(&format!("src/main.{language}")).unwrap();
    *main = main
        .replace("{ mount }", "{ hydrate }")
        .replace("mount(App,", "hydrate(App,");
    let html = generated.get_mut("index.html").unwrap();
    *html = html.replace(
        "<main id=\"app\"></main>",
        "<main id=\"app\"><!--ssr-outlet--></main>",
    );
    generated.insert(format!("src/entry-server.{language}"), "import { render as renderComponent } from 'svelte/server';\nimport App from './App.svelte';\nexport function render() { return renderComponent(App).body; }\n".into());
    generated
        .get_mut("ferrite.toml")
        .unwrap()
        .push_str(&format!(
        "\n[ssr]\nentry = \"src/entry-server.{language}\"\n\n[runtime]\nbackend = \"rquickjs\"\n"
    ));
    let mut manifest: serde_json::Value = serde_json::from_str(&generated["package.json"])?;
    manifest["scripts"]["dev"] = serde_json::json!("ferrite ssr");
    generated.insert(
        "package.json".into(),
        format!("{}\n", serde_json::to_string_pretty(&manifest)?),
    );
    let compiler_note = if compiler_host == "embedded" {
        "Compilation uses the official compiler embedded in Ferrite's rquickjs runtime; no Node executable is required."
    } else {
        "Node is explicitly required for the transitional official component compiler host."
    };
    generated.insert("README.md".into(), format!("# {name}\n\nExperimental Svelte {} SSR. Run `ferrite install`, `ferrite ssr`,\n`ferrite build` and `ferrite preview`. {compiler_note} Rendering uses the separate rquickjs runtime.\nThe server uses svelte/server render; the client hydrates the existing DOM.\nDevelopment edits use official Svelte HMR and reset component state. Transpilation does not type-check.\nPlatform release matrices remain unfinished; pinned Svelte 5.39.6 has no public\nprogressive streaming SSR API.\n", crate::registry::SVELTE_NODE.framework_version));
    Ok(generated)
}

/// Anchored parent directory; publication never replaces an existing destination.
pub struct CreationTarget {
    pub path: PathBuf,
    name: std::ffi::OsString,
    parent_path: PathBuf,
    canonical_parent: PathBuf,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    parent: std::fs::File,
}
impl CreationTarget {
    pub fn new(path: &Path) -> Result<Self> {
        if path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
        {
            return Err(FerriteError::Config(
                "app directory must not contain '..'".into(),
            ));
        }
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()?.join(path)
        };
        let name = absolute
            .file_name()
            .ok_or_else(|| FerriteError::Config("app directory needs a final name".into()))?
            .to_os_string();
        let parent_path = absolute
            .parent()
            .ok_or_else(|| FerriteError::Config("app directory needs a parent".into()))?;
        for current in parent_path
            .ancestors()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            let metadata = std::fs::symlink_metadata(current)?;
            let reparse_or_symlink = metadata.file_type().is_symlink() || {
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    metadata.file_attributes() & 0x400 != 0
                }
                #[cfg(not(windows))]
                {
                    false
                }
            };
            if reparse_or_symlink {
                return Err(FerriteError::Config(format!(
                    "refusing symlink ancestor `{}`",
                    current.display()
                )));
            }
        }
        match std::fs::symlink_metadata(&absolute) {
            Ok(_) => {
                return Err(FerriteError::Config(format!(
                    "`{}` already exists",
                    absolute.display()
                )))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let parent = {
            use rustix::fs::{open, openat, Mode, OFlags};
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let mut fd = open("/", flags, Mode::empty()).map_err(std::io::Error::from)?;
            for component in parent_path.components() {
                if let Component::Normal(name) = component {
                    fd = openat(&fd, name, flags, Mode::empty()).map_err(std::io::Error::from)?;
                }
            }
            std::fs::File::from(fd)
        };
        let parent_path = parent_path.to_path_buf();
        let canonical_parent = std::fs::canonicalize(&parent_path)?;
        Ok(Self {
            path: absolute,
            name,
            parent_path,
            canonical_parent,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            parent,
        })
    }
    fn verify_parent(&self) -> Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let actual = std::fs::symlink_metadata(self.path.parent().unwrap())?;
            let held = self.parent.metadata()?;
            if actual.file_type().is_symlink()
                || actual.dev() != held.dev()
                || actual.ino() != held.ino()
            {
                return Err(FerriteError::Config("app parent directory changed during generation; retry with a stable destination".into()));
            }
        }
        #[cfg(windows)]
        {
            if std::fs::canonicalize(&self.parent_path)? != self.canonical_parent {
                return Err(FerriteError::Config("app parent directory changed during generation; retry with a stable destination".into()));
            }
        }
        Ok(())
    }
    pub fn stage(&self) -> Result<tempfile::TempDir> {
        self.verify_parent()?;
        #[cfg(target_os = "linux")]
        let parent = {
            use std::os::fd::AsRawFd;
            PathBuf::from(format!("/proc/self/fd/{}", self.parent.as_raw_fd()))
        };
        #[cfg(not(target_os = "linux"))]
        let parent = self.parent_path.clone();
        Ok(tempfile::Builder::new()
            .prefix(".ferrite-create-")
            .tempdir_in(parent)?)
    }

    #[cfg(target_os = "windows")]
    fn retarget_staged_absolute_links(&self, stage: &tempfile::TempDir) -> Result<()> {
        let stage_root = stage.path().canonicalize()?;
        let final_root = self.canonical_parent.join(Path::new(&self.name));
        let mut pending = vec![stage.path().to_path_buf()];
        while let Some(directory) = pending.pop() {
            for entry in std::fs::read_dir(directory)? {
                let path = entry?.path();
                let metadata = std::fs::symlink_metadata(&path)?;
                if metadata.file_type().is_symlink() {
                    let target = std::fs::read_link(&path)?;
                    if !target.is_absolute() {
                        continue;
                    }
                    let canonical_target = target.canonicalize()?;
                    if let Ok(relative) = canonical_target.strip_prefix(&stage_root) {
                        let retargeted = final_root.join(relative);
                        std::fs::remove_dir(&path)?;
                        junction::create(&retargeted, &path).map_err(|error| {
                            FerriteError::Other(format!(
                                "cannot retarget Windows project junction `{}`: {error}",
                                path.display()
                            ))
                        })?;
                    }
                } else if metadata.is_dir() {
                    pending.push(path);
                }
            }
        }
        Ok(())
    }

    pub fn publish(&self, stage: &tempfile::TempDir) -> Result<()> {
        self.verify_parent()?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            rustix::fs::renameat_with(
                &self.parent,
                stage.path().file_name().unwrap(),
                &self.parent,
                &self.name,
                rustix::fs::RenameFlags::NOREPLACE,
            )
            .map_err(|error| {
                FerriteError::Other(format!(
                    "cannot publish `{}` without overwriting: {error}",
                    self.path.display()
                ))
            })?;
            Ok(())
        }
        #[cfg(target_os = "windows")]
        {
            self.retarget_staged_absolute_links(stage)?;
            use std::os::windows::ffi::OsStrExt;
            use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
            let wide = |path: &Path| {
                path.as_os_str()
                    .encode_wide()
                    .chain(std::iter::once(0))
                    .collect::<Vec<u16>>()
            };
            let source_path = stage.path().canonicalize()?;
            let destination_path = self.canonical_parent.join(Path::new(&self.name));
            let source = wide(&source_path);
            let destination = wide(&destination_path);
            if unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), 0) } == 0 {
                return Err(FerriteError::Other(format!(
                    "cannot publish `{}` without overwriting: {}",
                    self.path.display(),
                    std::io::Error::last_os_error()
                )));
            }
            Ok(())
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            let _ = stage;
            Err(FerriteError::Config(
                "atomic no-overwrite project publication is unavailable on this platform".into(),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn public_generation_rejects_profile_substitution() {
        for framework in ["vanilla", "react", "vue", "svelte"] {
            for language in ["js", "ts"] {
                let canonical = select(framework, language, "client").unwrap();
                for field in ["host", "version", "support", "runtime"] {
                    let mut requested = canonical.clone();
                    match field {
                        "host" => requested.compiler_host = "invalid",
                        "runtime" => requested.ssr_runtime = Some("node"),
                        "version" => requested.framework_version = Some("0.0.0"),
                        "support" => requested.support = crate::registry::Support::Tested,
                        _ => unreachable!(),
                    }
                    let error = files(&requested, "app").unwrap_err().to_string();
                    assert!(error.contains("unsupported generation profile"), "{error}");
                    assert!(error.contains("scaffold::select"), "{error}");
                    assert!(error.contains(canonical.compiler_host), "{error}");
                }
                assert!(files(&canonical.clone(), "app").is_ok());
            }
        }
    }

    #[test]
    fn react_scaffolds_pin_runtime_and_editor_dependencies() {
        for language in ["js", "ts"] {
            let profile = select("react", language, "client").unwrap();
            let generated = files(profile, "app").unwrap();
            let extension = if language == "ts" { "tsx" } else { "jsx" };
            let package: serde_json::Value =
                serde_json::from_str(&generated["package.json"]).unwrap();
            assert_eq!(package["dependencies"]["react"], REACT_VERSION);
            assert_eq!(package["dependencies"]["react-dom"], REACT_VERSION);
            assert_eq!(
                package["devDependencies"]["react-refresh"],
                REACT_REFRESH_VERSION
            );
            assert_eq!(
                package["devDependencies"]["@types/react"].is_string(),
                language == "ts"
            );
            assert!(generated[&format!("src/main.{extension}")]
                .contains("createRoot(target).render(<App />)"));
            assert!(generated[&format!("src/App.{extension}")].contains("setCount(count + 1)"));
            assert!(!generated.contains_key(&format!("src/main.{language}")));
            assert!(generated["index.html"].contains(&format!("src/main.{extension}")));
            assert!(!generated["index.html"].contains("id=\"counter\""));
            assert!(generated["ferrite.toml"].contains("compiler_host = \"native\""));
            if language == "ts" {
                let config: serde_json::Value =
                    serde_json::from_str(&generated["tsconfig.json"]).unwrap();
                assert_eq!(config["compilerOptions"]["jsx"], "react-jsx");
            }
        }
        assert_eq!(
            select("react", "ts", "ssr").unwrap().ssr_runtime,
            Some("rquickjs")
        );
    }

    #[test]
    fn profiles_fail_before_writing() {
        for (framework, language, rendering) in [
            ("vanila", "ts", "client"),
            ("unknown", "ts", "client"),
            ("vanilla", "rust", "client"),
            ("vanilla", "ts", "ssr"),
        ] {
            assert!(select(framework, language, rendering).is_err());
        }
        for language in ["js", "ts"] {
            let profile = select("vanilla", language, "client").unwrap();
            let files = files(profile, "example").unwrap();
            assert!(files.contains_key(&format!("src/main.{language}")));
            assert_eq!(files.contains_key("tsconfig.json"), language == "ts");
            assert!(files["index.html"].contains("id=\"counter\""));
            assert!(files[&format!("src/main.{language}")].contains("addEventListener"));
        }
    }
    #[test]
    fn component_scaffolds_pin_official_compilers_and_mount_real_components() {
        for framework in ["vue", "svelte"] {
            for language in ["js", "ts"] {
                let profile = select(framework, language, "client").unwrap();
                let expected_host = "embedded";
                assert_eq!(profile.compiler_host, expected_host);
                let files = files(profile, "app").unwrap();
                let package: serde_json::Value =
                    serde_json::from_str(&files["package.json"]).unwrap();
                let expected = if framework == "vue" {
                    crate::registry::VUE_NODE.framework_version
                } else {
                    crate::registry::SVELTE_NODE.framework_version
                };
                assert_eq!(package["dependencies"][framework], expected);
                assert_eq!(
                    package["devDependencies"]["typescript"],
                    if framework == "vue" && language == "ts" {
                        serde_json::json!("5.9.3")
                    } else {
                        serde_json::Value::Null
                    }
                );
                assert!(files[&format!("src/App.{framework}")].contains("count += 1"));
                assert!(
                    files[&format!("src/main.{language}")].contains(&format!("./App.{framework}"))
                );
                assert!(!files["index.html"].contains("id=\"counter\""));
                assert!(
                    files["ferrite.toml"].contains(&format!("compiler_host = \"{expected_host}\""))
                );
                assert!(!files["ferrite.toml"].contains("[runtime]"));
                assert_eq!(
                    files[&format!("src/App.{framework}")].contains("lang=\"ts\""),
                    language == "ts"
                );
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[test]
    fn publication_is_atomic_and_never_overwrites_a_raced_destination() {
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("app");
        let target = CreationTarget::new(&destination).unwrap();
        let stage = target.stage().unwrap();
        std::fs::write(stage.path().join("ready"), "complete").unwrap();
        assert!(!destination.exists());
        std::fs::create_dir(&destination).unwrap();
        assert!(target.publish(&stage).is_err());
        assert!(std::fs::read_dir(&destination).unwrap().next().is_none());
        assert!(stage.path().join("ready").exists());
        let other = root.path().join("complete");
        let target = CreationTarget::new(&other).unwrap();
        let stage = target.stage().unwrap();
        std::fs::write(stage.path().join("ready"), "complete").unwrap();
        target.publish(&stage).unwrap();
        assert_eq!(
            std::fs::read_to_string(other.join("ready")).unwrap(),
            "complete"
        );
        assert!(CreationTarget::new(&other).is_err());
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn replacing_the_parent_with_a_symlink_cannot_redirect_staged_writes() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let parent = root.path().join("parent");
        std::fs::create_dir(&parent).unwrap();
        let target = CreationTarget::new(&parent.join("app")).unwrap();
        let stage = target.stage().unwrap();
        std::fs::rename(&parent, root.path().join("moved")).unwrap();
        symlink(outside.path(), &parent).unwrap();
        std::fs::write(stage.path().join("anchored"), "safe").unwrap();
        assert!(target.publish(&stage).is_err());
        assert!(target.stage().is_err());
        assert!(std::fs::read_dir(outside.path()).unwrap().next().is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unsafe_paths_and_symlinks_are_rejected_and_abandoned_staging_is_removed() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        symlink(outside.path(), root.path().join("linked")).unwrap();
        assert!(CreationTarget::new(&root.path().join("linked/app")).is_err());
        symlink(outside.path().join("absent"), root.path().join("dangling")).unwrap();
        assert!(CreationTarget::new(&root.path().join("dangling")).is_err());
        assert!(CreationTarget::new(&root.path().join("../escape")).is_err());
        let target = CreationTarget::new(&root.path().join("app")).unwrap();
        let stage = target.stage().unwrap();
        let path = stage.path().to_path_buf();
        std::fs::write(path.join("partial"), "partial").unwrap();
        drop(stage);
        assert!(!path.exists());
        assert!(!target.path.exists());
        assert!(std::fs::read_dir(outside.path()).unwrap().next().is_none());
    }
}

#[cfg(test)]
mod vue_ssr_generation_tests {
    #[test]
    fn react_ssr_uses_explicit_native_compiler_and_public_renderer() {
        for language in ["js", "ts"] {
            let files =
                super::files(super::select("react", language, "ssr").unwrap(), "app").unwrap();
            let extension = if language == "js" { "jsx" } else { "tsx" };
            assert!(
                files[&format!("src/main.{extension}")].contains("hydrateRoot(target, <App />)")
            );
            assert!(
                files[&format!("src/entry-server.{extension}")].contains("react-dom/server.edge")
            );
        }
        assert!(super::react_ssr_files("app", "js", "node", "rquickjs").is_err());
        assert!(super::react_ssr_files("app", "js", "native", "node").is_err());
    }

    #[test]
    fn svelte_profiles_generate_official_render_and_hydration_entries() {
        for language in ["js", "ts"] {
            let profile = super::select("svelte", language, "ssr").unwrap();
            let files = super::files(profile, "ssr-app").unwrap();
            assert!(files[&format!("src/main.{language}")].contains("hydrate(App, { target })"));
            assert!(files[&format!("src/entry-server.{language}")]
                .contains("renderComponent(App).body"));
            assert!(files["index.html"].contains("<!--ssr-outlet-->"));
            assert!(files["ferrite.toml"].contains("backend = \"rquickjs\""));
        }
        let transitional = super::svelte_ssr_files("app", "js", "node", "rquickjs").unwrap();
        assert!(transitional["ferrite.toml"].contains("compiler_host = \"node\""));
        assert!(super::svelte_ssr_files("app", "js", "rust", "rquickjs").is_err());
        assert!(super::svelte_ssr_files("app", "js", "native", "rquickjs").is_err());
        assert!(super::svelte_ssr_files("app", "js", "node", "node").is_err());
    }

    #[test]
    fn explicit_hosts_generate_real_server_and_hydration_entries() {
        for language in ["js", "ts"] {
            let files = super::vue_ssr_files("ssr-app", language, "embedded", "rquickjs").unwrap();
            let transitional =
                super::vue_ssr_files("ssr-app", language, "node", "rquickjs").unwrap();
            assert!(transitional["ferrite.toml"].contains("compiler_host = \"node\""));
            let profile = super::select("vue", language, "ssr").unwrap();
            assert_eq!(profile.compiler_host, "embedded");
            assert_eq!(profile.ssr_runtime, Some("rquickjs"));
            assert_eq!(profile.support, crate::registry::Support::Experimental);
            assert_eq!(super::files(profile, "ssr-app").unwrap(), files);
            let mut unsupported = profile.clone();
            unsupported.ssr_runtime = Some("node");
            assert!(super::files(&unsupported, "ssr-app").is_err());
            let manifest: serde_json::Value = serde_json::from_str(&files["package.json"]).unwrap();
            assert_eq!(manifest["scripts"]["dev"], "ferrite ssr");
            assert!(files["index.html"].contains("<!--ssr-outlet-->"));
            assert!(
                files[&format!("src/main.{language}")].contains("createSSRApp(App).mount('#app')")
            );
            assert!(files[&format!("src/entry-server.{language}")]
                .contains("renderToString(createSSRApp(App))"));
            assert!(files["ferrite.toml"].contains("backend = \"rquickjs\""));
        }
        assert!(super::vue_ssr_files("ssr-app", "ts", "native", "rquickjs").is_err());
        assert!(super::vue_ssr_files("ssr-app", "ts", "node", "node").is_err());
        assert!(super::vue_ssr_files("ssr-app", "coffee", "node", "rquickjs").is_err());
    }
}
