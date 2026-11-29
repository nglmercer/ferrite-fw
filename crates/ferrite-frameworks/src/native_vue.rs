//! Initial Rust-native Vue compiler host using the Verter compiler pipeline.
//! This host is experimental and independent of the embedded JavaScript compiler.

use crate::compiler_host::{
    selected_compiler_package, CompileRequest, CompileResult, Framework, FrameworkCompiler,
};
use async_trait::async_trait;
use ferrite_core::{FerriteError, ModuleType, Result};
use ferrite_npm::Lockfile;
use std::path::{Path, PathBuf};
use verter_core::compile::{
    CodegenOptions, CompileDiagnosticSeverity, VerterCompileOptions, VerterCompileResult,
};

/// Rust-native Vue compiler. It compiles inside the Ferrite process without
/// QuickJS, Node, or an embedded JavaScript compiler bundle.
pub struct NativeVueCompilerHost {
    root: PathBuf,
    lock: Lockfile,
    lock_path: PathBuf,
    cache_identity: String,
}

impl NativeVueCompilerHost {
    pub fn new(root: PathBuf, lock_path: PathBuf) -> Result<Self> {
        let root = root.canonicalize()?;
        let lock_path = if lock_path.is_absolute() {
            lock_path
        } else {
            root.join(lock_path)
        };
        let lock = Lockfile::read(&lock_path)?;
        let cache_identity = ferrite_core::Hash::of_str(
            &serde_json::json!({
                "lock": lock,
                "host": "native-vue-verter",
                "compiler": "verter_core-0.0.1-beta.1",
            })
            .to_string(),
        )
        .0;
        Ok(Self {
            root,
            lock,
            lock_path,
            cache_identity,
        })
    }
}

#[async_trait]
impl FrameworkCompiler for NativeVueCompilerHost {
    fn cache_identity(&self) -> String {
        self.cache_identity.clone()
    }
    fn root(&self) -> &Path {
        &self.root
    }
    fn host_kind(&self) -> &'static str {
        "native"
    }

    async fn compile(&self, request: CompileRequest) -> Result<CompileResult> {
        if Lockfile::read(&self.lock_path)? != self.lock {
            return Err(FerriteError::Build(
                "compiler dependency graph changed; explicitly recreate the compiler host after installing".into(),
            ));
        }
        if !matches!(request.framework, Framework::Vue) {
            return Err(FerriteError::Build(
                "native compilation currently supports Vue only".into(),
            ));
        }
        if request.module {
            return Err(FerriteError::Build(
                "Vue module compilation is unavailable; use a .vue component".into(),
            ));
        }
        let package = selected_compiler_package(&self.lock, &self.root, &request.filename, "vue")?;
        let supported = crate::registry::VUE_NODE.framework_version;
        if package.version != supported {
            return Err(FerriteError::Build(format!(
                "vue@{} native compiler host is unvalidated; this host currently validates {supported}",
                package.version
            )));
        }
        compile_vue_core(&self.root, request)
    }
}

fn compile_vue_core(root: &Path, request: CompileRequest) -> Result<CompileResult> {
    let server = matches!(request.target, crate::compiler_host::CompileTarget::Server);
    let scope_id = ferrite_core::Hash::of_str(
        &request
            .filename
            .strip_prefix(root)
            .unwrap_or(&request.filename)
            .to_string_lossy(),
    )
    .short(8);
    let allocator = verter_oxc_allocator::Allocator::default();
    let options = CodegenOptions {
        filename: Some(request.filename.to_string_lossy().into_owned()),
        is_production: !request.development,
        component_id: Some(scope_id.clone()),
        skip_source_map: false,
        ..Default::default()
    };
    let verter_options = VerterCompileOptions {
        force_js: true,
        ssr: server,
        source_map: true,
        ..Default::default()
    };
    let output =
        verter_core::compile::compile(&request.source, &options, &verter_options, &allocator);
    validate_output(&request, &output)?;
    assemble_output(request, output, scope_id, server)
}

fn validate_output(request: &CompileRequest, output: &VerterCompileResult) -> Result<()> {
    if !output.custom_blocks.is_empty() {
        return Err(FerriteError::Build(format!(
            "{}: custom blocks require an explicitly registered integration",
            request.filename.display()
        )));
    }
    let style_blocks = style_contents(&request.source);
    for (style_index, style) in output.styles.iter().enumerate() {
        if style.attrs.iter().any(|(name, _)| name == "src") {
            return Err(FerriteError::Build(format!(
                "{}: external style blocks require an explicit dependency integration",
                request.filename.display()
            )));
        }
        if style.lang.as_deref().is_some_and(|lang| lang != "css") {
            return Err(FerriteError::Build(format!(
                "{}: style languages other than css require a configured preprocessor",
                request.filename.display()
            )));
        }
        let validation_source = style_blocks
            .get(style_index)
            .map(|(_, _, content)| *content)
            .unwrap_or(&style.code);
        if css_has_unclosed_block(validation_source) {
            let (line, column) = style_blocks
                .get(style_index)
                .map(|(line, column, _)| (*line, *column))
                .unwrap_or((1, 1));
            return Err(FerriteError::Build(format!(
                "{}:{}:{}: Unclosed block",
                request.filename.display(),
                line,
                column
            )));
        }
    }
    let errors = output
        .errors
        .iter()
        .filter(|diagnostic| matches!(diagnostic.severity, CompileDiagnosticSeverity::Error))
        .map(|diagnostic| diagnostic.message.as_str())
        .collect::<Vec<_>>();
    if !errors.is_empty() {
        return Err(FerriteError::Build(format!(
            "{}: {}",
            request.filename.display(),
            errors.join("; ")
        )));
    }
    Ok(())
}

fn assemble_output(
    request: CompileRequest,
    output: VerterCompileResult,
    scope_id: String,
    server: bool,
) -> Result<CompileResult> {
    let mut pieces: Vec<(String, Option<String>)> = Vec::new();
    let has_template = output.template.is_some();
    let script_is_ts = output.script.as_ref().is_some_and(|script| {
        script
            .attrs
            .iter()
            .any(|(name, value)| name == "lang" && value == "ts")
    });
    let mut script_map = output
        .script
        .as_ref()
        .map(|script| script.source_map.clone())
        .filter(|map| !map.is_empty());
    let mut script = output
        .script
        .map(|script| script.code)
        .unwrap_or_else(|| "const __sfc__ = {};\n".into());
    strip_default_export(&mut script, &request.filename)?;
    if script_is_ts {
        strip_residual_typescript(&mut script, &mut script_map, &request.filename)?;
    }
    terminate_script(&mut script);
    let signature_script = script.clone();
    pieces.push((script, script_map));
    if let Some(template) = output.template {
        let runtime_imports = template
            .imports
            .iter()
            .map(|name| helper_alias(name))
            .collect::<Vec<_>>();
        if !runtime_imports.is_empty() {
            pieces.insert(
                0,
                (
                    format!(
                        "import {{ {} }} from \"vue\";\n",
                        runtime_imports.join(", ")
                    ),
                    None,
                ),
            );
        }
        let ssr_imports = template
            .ssr_imports
            .iter()
            .map(|name| helper_alias(name))
            .collect::<Vec<_>>();
        if !ssr_imports.is_empty() {
            pieces.insert(
                0,
                (
                    format!(
                        "import {{ {} }} from \"vue/server-renderer\";\n",
                        ssr_imports.join(", ")
                    ),
                    None,
                ),
            );
        }
        let base_name = if server { "ssrRender" } else { "render" };
        let generated_name = generated_function_name(&signature_script, base_name);
        let mut template_code = template.code.replacen(
            &format!("function {base_name}("),
            &format!("function {generated_name}("),
            1,
        );
        if server {
            template_code = template_code.replacen(
                &format!("function {generated_name}(_ctx, _push, _parent, _attrs)"),
                &format!("function {generated_name}(_ctx, _push, _parent, _attrs, $props, $setup, $data, $options)"),
                1,
            );
        }
        pieces.push((
            template_code,
            (!template.source_map.is_empty()).then(|| template.source_map.clone()),
        ));
        pieces.push((
            if server {
                format!("__sfc__.ssrRender = {generated_name};\n")
            } else {
                format!("__sfc__.render = {generated_name};\n")
            },
            None,
        ));
    }
    let has_scoped_styles = output.styles.iter().any(|style| style.scoped);
    let mut css_modules: serde_json::Map<String, serde_json::Value> = serde_json::Map::new();
    for style in &output.styles {
        let Some((_, module_name)) = style.attrs.iter().find(|(name, _)| name == "module") else {
            continue;
        };
        let module_name = if module_name.is_empty() {
            "$style"
        } else {
            module_name.as_str()
        };
        let exports = extract_module_exports(&style.code).ok_or_else(|| {
            FerriteError::Build(format!(
                "{}: native Vue compiler could not map CSS module class exports",
                request.filename.display()
            ))
        })?;
        let entry = css_modules
            .entry(module_name.to_string())
            .or_insert_with(|| serde_json::json!({}));
        let object = entry.as_object_mut().expect("CSS module object");
        for (original, generated) in exports {
            object.insert(original, serde_json::Value::String(generated));
        }
    }
    if !css_modules.is_empty() {
        pieces.push((
            format!(
                "__sfc__.__cssModules = JSON.parse({});\n",
                serde_json::to_string(&serde_json::to_string(&css_modules)?)?
            ),
            None,
        ));
    }
    if request.development && !server {
        let signature_seed = serde_json::json!([
            signature_script,
            css_modules,
            has_scoped_styles,
            has_template
        ])
        .to_string();
        pieces.push((hmr_code(&scope_id, &signature_seed), None));
    }
    pieces.push(("export default __sfc__;\n".into(), None));
    let css = output
        .styles
        .into_iter()
        .enumerate()
        .map(|(index, style)| crate::compiler_host::CompileCss {
            id: format!("style-{index}"),
            code: style.code,
            map: None,
            modules: None,
        })
        .collect();
    let diagnostics = output
        .errors
        .iter()
        .filter(|diagnostic| !matches!(diagnostic.severity, CompileDiagnosticSeverity::Error))
        .map(|diagnostic| crate::compiler_host::CompileDiagnostic {
            severity: "warning".into(),
            code: diagnostic.code.clone(),
            message: diagnostic.message.clone(),
            filename: request.filename.to_string_lossy().into_owned(),
            start: None,
        })
        .collect();
    let (code, map) = compose_pieces(pieces)?;
    Ok(CompileResult {
        code,
        map,
        module_type: ModuleType::Js,
        css,
        dependencies: Vec::new(),
        diagnostics,
        compiler_version: "verter_core-0.0.1-beta.1".into(),
    })
}

fn compose_pieces(
    pieces: Vec<(String, Option<String>)>,
) -> Result<(String, Option<ferrite_core::SourceMap>)> {
    let mut code = String::new();
    let mut maps = Vec::new();
    let mut offsets = Vec::new();
    let mut line = 0;
    for (piece, map) in pieces {
        maps.push(map.unwrap_or_else(|| {
            "{\"version\":3,\"sources\":[],\"names\":[],\"mappings\":\"A\"}".into()
        }));
        offsets.push(line);
        code.push_str(&piece);
        code.push('\n');
        line += piece.bytes().filter(|byte| *byte == b'\n').count() as u32 + 1;
    }
    let decoded = maps
        .iter()
        .map(|map| {
            oxc_sourcemap::SourceMap::from_json_string(map).map_err(|error| {
                FerriteError::Build(format!(
                    "native Vue compiler returned invalid source map: {error}"
                ))
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let pairs: Vec<_> = decoded.iter().zip(offsets).collect();
    let map = (!pairs.is_empty())
        .then(|| {
            oxc_sourcemap::ConcatSourceMapBuilder::from_sourcemaps(&pairs)
                .into_owned_sourcemap()
                .to_json_string()
        })
        .map(ferrite_core::SourceMap::external);
    Ok((code, map))
}

fn css_has_unclosed_block(css: &str) -> bool {
    let bytes = css.as_bytes();
    let mut depth = 0usize;
    let mut quote = None;
    let mut comment = false;
    let mut index = 0;
    while index < bytes.len() {
        let char = bytes[index];
        let next = bytes.get(index + 1).copied();
        if comment {
            if char == b'*' && next == Some(b'/') {
                comment = false;
                index += 1;
            }
        } else if let Some(active_quote) = quote {
            if char == b'\\' {
                index += 1;
            } else if char == active_quote {
                quote = None;
            }
        } else if char == b'/' && next == Some(b'*') {
            comment = true;
            index += 1;
        } else if matches!(char, b'\'' | b'"') {
            quote = Some(char);
        } else if char == b'\\' {
            index += 1;
        } else if char == b'{' {
            depth += 1;
        } else if char == b'}' {
            depth = depth.saturating_sub(1);
        }
        index += 1;
    }
    depth > 0
}

fn find_style_close(source: &str, from: usize) -> Option<(usize, usize)> {
    const MARKER: &str = "</style";
    let mut search = from;
    while let Some(relative) = source[search..].find(MARKER) {
        let start = search + relative;
        let name_end = start + MARKER.len();
        let delimiter = source.as_bytes().get(name_end).copied();
        let is_end_tag = matches!(
            delimiter,
            Some(b'>' | b'/' | b' ' | b'\t' | b'\n' | b'\r' | 0x0c)
        );
        if is_end_tag {
            let close_end = source[name_end..]
                .find('>')
                .map(|index| name_end + index + 1)?;
            return Some((start, close_end));
        }
        search = start + 1;
    }
    None
}

fn style_contents(source: &str) -> Vec<(usize, usize, &str)> {
    let bytes = source.as_bytes();
    let mut blocks = Vec::new();
    let mut offset = 0;
    while let Some(relative) = source[offset..].find("<style") {
        let tag_start = offset + relative;
        let Some(tag_close) = source[tag_start..].find('>') else {
            break;
        };
        let tag_close = tag_start + tag_close;
        let self_closing = source[..tag_close].trim_end().ends_with('/');
        let content_start = tag_close + 1;
        let close_tag = find_style_close(source, content_start);
        let content_end = close_tag.map(|(start, _)| start).unwrap_or(source.len());
        if !self_closing {
            let line = bytes[..content_start]
                .iter()
                .filter(|byte| **byte == b'\n')
                .count()
                + 1;
            let line_start = source[..content_start]
                .rfind('\n')
                .map(|index| index + 1)
                .unwrap_or(0);
            blocks.push((
                line,
                content_start - line_start + 1,
                &source[content_start..content_end],
            ));
        }
        let Some((_, after_close)) = close_tag else {
            break;
        };
        offset = after_close;
    }
    blocks
}

fn extract_module_exports(css: &str) -> Option<Vec<(String, String)>> {
    let bytes = css.as_bytes();
    let mut exports = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'.' {
            index += 1;
            continue;
        }
        let start = index + 1;
        let mut end = start;
        while end < bytes.len()
            && (bytes[end].is_ascii_alphanumeric()
                || bytes[end] == b'_'
                || bytes[end] == b'-'
                || bytes[end] >= 0x80)
        {
            end += 1;
        }
        if end > start {
            let generated = &css[start..end];
            let Some(suffix_start) = generated.len().checked_sub(9) else {
                index = end.max(index + 1);
                continue;
            };
            if generated.len() > 9
                && generated.as_bytes()[suffix_start] == b'_'
                && generated[suffix_start + 1..]
                    .chars()
                    .all(|c| c.is_ascii_hexdigit())
            {
                exports.push((generated[..suffix_start].to_string(), generated.to_string()));
            }
        }
        index = end.max(index + 1);
    }
    (!exports.is_empty()).then_some(exports)
}

fn generated_function_name(script: &str, base: &str) -> String {
    if !contains_identifier(script, base) {
        return base.to_string();
    }
    for index in 0.. {
        let candidate = if index == 0 {
            format!("_sfc_{base}")
        } else {
            format!("_sfc_{base}_{index}")
        };
        if !contains_identifier(script, &candidate) {
            return candidate;
        }
    }
    unreachable!()
}

fn contains_identifier(source: &str, identifier: &str) -> bool {
    let bytes = source.as_bytes();
    let needle = identifier.as_bytes();
    let is_part = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$');
    bytes
        .windows(needle.len())
        .enumerate()
        .any(|(index, window)| {
            window == needle
                && (index == 0 || !is_part(bytes[index - 1]))
                && (index + needle.len() == bytes.len() || !is_part(bytes[index + needle.len()]))
        })
}

fn strip_residual_typescript(
    code: &mut String,
    map: &mut Option<String>,
    filename: &Path,
) -> Result<()> {
    use ferrite_transform::{JsCompiler, OxcCompiler, OxcOptions, TransformRequest};

    let compiler = OxcCompiler::new(OxcOptions::default());
    let id = filename.to_string_lossy().into_owned();
    let mut request = TransformRequest::new(id, code.clone(), ferrite_core::ModuleType::Ts);
    request.sourcemap = true;
    request.typescript_only_remove_type_imports = true;
    let transformed = compiler.transform(request)?;
    *map = match (transformed.map, map.take()) {
        (Some(outer), Some(inner)) => Some(ferrite_transform::chain_source_maps(
            &outer.mappings,
            &inner,
        )?),
        (Some(outer), None) => Some(outer.mappings),
        (None, inner) => inner,
    };
    *code = transformed.code;
    Ok(())
}

fn terminate_script(script: &mut String) {
    if script
        .chars()
        .last()
        .is_some_and(|char| !char.is_whitespace())
    {
        script.push('\n');
    }
}

fn strip_default_export(code: &mut String, filename: &Path) -> Result<()> {
    const EXPORT: &str = "export default __sfc__";
    let Some(index) = code.rfind(EXPORT) else {
        if code.contains("__sfc__") {
            return Ok(());
        }
        return Err(FerriteError::Build(format!(
            "{}: native Vue compiler result protocol mismatch: missing default export",
            filename.display()
        )));
    };
    let mut end = index + EXPORT.len();
    let whitespace = code[end..].len() - code[end..].trim_start().len();
    end += whitespace;
    if code[end..].starts_with(';') {
        end += 1;
    }
    // Keep the following newline in place: the compiler's script source map was
    // generated before this synthetic export is removed, so deleting the line
    // would shift normal-script entries onto the wrong line.
    code.replace_range(index..end, "");
    Ok(())
}

fn helper_alias(name: &str) -> String {
    let exported = name.strip_prefix('_').unwrap_or(name);
    if exported == name {
        name.to_string()
    } else {
        format!("{exported} as {name}")
    }
}

fn hmr_code(id: &str, source: &str) -> String {
    format!(
        "__sfc__.__hmrId = {};\n\
         __sfc__.__ferriteHmrSignature = {};\n\
         if (import.meta.hot) {{\n\
           const runtime = globalThis.__VUE_HMR_RUNTIME__;\n\
           if (!runtime) throw new Error('Vue development runtime does not expose HMR');\n\
           runtime.createRecord(__sfc__.__hmrId, __sfc__);\n\
           import.meta.hot.accept(next => {{\n\
             if (!next) return;\n\
             if (next.default.__ferriteHmrSignature === __sfc__.__ferriteHmrSignature) runtime.rerender(__sfc__.__hmrId, next.default.render);\n\
             else runtime.reload(__sfc__.__hmrId, next.default);\n\
           }});\n\
         }}\n",
        serde_json::to_string(id).unwrap_or_else(|_| "\"\"".into()),
        serde_json::to_string(&ferrite_core::Hash::of_str(source).0).unwrap_or_else(|_| "\"\"".into())
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler_host::CompileTarget;

    fn component_source(template_text: &str) -> String {
        format!("<script setup>\nimport {{ ref }} from 'vue';\nconst count = ref(0);\n</script>\n<template><button id=\"counter\" @click=\"count += 1\">count: {{{{ count }}}}; {template_text}</button></template>\n<style scoped>button {{ color: red; }}</style>\n")
    }

    fn compile_details(source: String, server: bool, development: bool) -> CompileResult {
        compile_vue_core(
            Path::new("/"),
            CompileRequest {
                framework: Framework::Vue,
                filename: PathBuf::from("/src/App.vue"),
                source,
                target: if server {
                    CompileTarget::Server
                } else {
                    CompileTarget::Client
                },
                development,
                module: false,
            },
        )
        .unwrap()
    }

    fn compile_source(server: bool) -> CompileResult {
        compile_details(component_source(""), server, false)
    }

    #[test]
    fn compiles_client_component_without_javascript_runtime() {
        let result = compile_source(false);
        assert!(result.code.contains("__sfc__.render = render"));
        assert!(result.code.contains("export default __sfc__"));
        assert!(result.code.contains("from \"vue\""));
        assert!(!result.code.contains("QuickJS") && !result.code.contains("/vue-compiler.mjs"));
        assert_eq!(result.css.len(), 1);
        assert!(result.css[0].code.contains("[data-v-"));
        assert!(!result.code.contains("__cssModules"));
        assert!(result.map.is_some());
    }

    #[test]
    fn template_edits_do_not_change_hmr_signature() {
        let first = compile_details(component_source("first"), false, true).code;
        let second = compile_details(component_source("second"), false, true).code;
        let signature = |code: &str| {
            code.split("__sfc__.__ferriteHmrSignature = ")
                .nth(1)
                .and_then(|rest| rest.split(';').next())
                .unwrap()
                .to_string()
        };
        assert_eq!(signature(&first), signature(&second));
    }

    #[test]
    fn removing_template_changes_hmr_signature() {
        let with_template = compile_details(component_source("first"), false, true).code;
        let without_template_source = "<script setup>\nimport { ref } from 'vue';\nconst count = ref(0);\n</script>\n<style scoped>button { color: red; }</style>\n".to_string();
        let without_template = compile_details(without_template_source, false, true).code;
        let signature = |code: &str| {
            code.split("__sfc__.__ferriteHmrSignature = ")
                .nth(1)
                .and_then(|rest| rest.split(';').next())
                .unwrap()
                .to_string()
        };
        assert_ne!(signature(&with_template), signature(&without_template));
    }

    #[test]
    fn unclosed_style_block_is_a_compiler_error() {
        for style in [
            "<style>button { color: red;</style>",
            "<style scoped>button { color: red;</style>",
        ] {
            let error = compile_vue_core(
                Path::new("/"),
                CompileRequest {
                    framework: Framework::Vue,
                    filename: PathBuf::from("/src/App.vue"),
                    source: format!(
                        "<script setup>const count = 1;</script>\n<template><button>{{{{ count }}}}</button></template>\n{style}\n"
                    ),
                    target: CompileTarget::Client,
                    development: false,
                    module: false,
                },
            )
            .unwrap_err();
            assert!(error.to_string().contains("Unclosed block"), "{error}");
        }
    }

    #[test]
    fn strips_typescript_left_in_generated_scripts() {
        let mut code = "const count = ref<number>(0);\n".to_string();
        let mut map = None;
        strip_residual_typescript(&mut code, &mut map, Path::new("/src/App.vue")).unwrap();
        assert!(!code.contains("<number>"), "{code}");
    }

    #[test]
    fn typescript_cleanup_preserves_value_imports_used_only_as_types() {
        let mut code =
            "import { Example } from './types';\nconst value: Example = {};\n".to_string();
        let mut map = None;
        strip_residual_typescript(&mut code, &mut map, Path::new("/src/App.vue")).unwrap();
        assert!(
            code.contains("from './types'") || code.contains("from \"./types\""),
            "{code}"
        );
    }

    #[test]
    fn css_strings_that_only_prefix_style_end_tags_do_not_close_styles() {
        for terminator in ["</stylesheet>", "</styleé>"] {
            compile_details(
                format!("<script setup>const count = 1;</script>\n<template><button>{{{{ count }}}}</button></template>\n<style>button {{ content: \"{terminator}\"; color: red; }}</style>\n"),
                false,
                false,
            );
        }
    }

    #[test]
    fn compiles_server_component_without_javascript_runtime() {
        let result = compile_source(true);
        assert!(result.code.contains(
            "function ssrRender(_ctx, _push, _parent, _attrs, $props, $setup, $data, $options)"
        ));
        assert!(result.code.contains("__sfc__.ssrRender = ssrRender"));
        assert!(result.code.contains("vue/server-renderer"));
    }

    #[test]
    fn helper_aliases_strip_private_prefix() {
        assert_eq!(
            helper_alias("_createElementVNode"),
            "createElementVNode as _createElementVNode"
        );
        assert_eq!(helper_alias("render"), "render");
    }

    #[test]
    fn generated_render_names_avoid_script_identifier_collisions() {
        assert_eq!(
            generated_function_name("export const x = 1;", "render"),
            "render"
        );
        assert_eq!(
            generated_function_name("export function render() {}", "render"),
            "_sfc_render"
        );
        assert_eq!(
            generated_function_name(
                "export function render() {}\nconst _sfc_render = 1;",
                "render"
            ),
            "_sfc_render_1"
        );
    }

    #[test]
    fn script_termination_preserves_asi_before_template_output() {
        let mut script = "export const answer = 42".to_string();
        terminate_script(&mut script);
        assert_eq!(script, "export const answer = 42\n");
    }

    #[test]
    fn strips_default_export_preserving_following_exports_and_lines() {
        let mut code =
            "const __sfc__ = {};\nexport default __sfc__;\nexport const answer = 42;\n".into();
        strip_default_export(&mut code, Path::new("App.vue")).unwrap();
        assert_eq!(code, "const __sfc__ = {};\n\nexport const answer = 42;\n");
    }
}
