//! Initial Rust-native Svelte compiler host.
//!
//! This is an intentionally small, experimental Svelte 5 subset compiler. It is
//! implemented in Rust and does not invoke the JavaScript Svelte compiler. It
//! currently supports single-file components made of static HTML, text
//! interpolation, simple event-handler expressions, plain scoped CSS selectors,
//! and top-level `$state` declarations. Unsupported constructs fail explicitly
//! rather than being compiled incorrectly.

use crate::compiler_host::{
    selected_compiler_package, CompileRequest, CompileResult, Framework, FrameworkCompiler,
};
use async_trait::async_trait;
use ferrite_core::{FerriteError, ModuleType, Result};
use ferrite_npm::Lockfile;
use oxc_ast_visit::Visit as _;
use oxc_span::GetSpan as _;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use svelte_syntax::ast::modern::{
    Attribute, AttributeValue, AttributeValueKind, Fragment, Node, RegularElement,
};

/// Rust-native Svelte compiler. It compiles inside the Ferrite process without
/// QuickJS, Node, or an embedded JavaScript compiler bundle.
pub struct NativeSvelteCompilerHost {
    root: PathBuf,
    lock: Lockfile,
    lock_path: PathBuf,
    cache_identity: String,
}

impl NativeSvelteCompilerHost {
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
                "host": "native-svelte-rust-subset-v1",
                "compiler": "ferrite-native-svelte",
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
impl FrameworkCompiler for NativeSvelteCompilerHost {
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
        if !matches!(request.framework, Framework::Svelte) {
            return Err(FerriteError::Build(
                "native compilation currently supports Svelte components only".into(),
            ));
        }
        if request.module {
            return Err(FerriteError::Build(
                "Svelte module compilation is not yet supported by the Rust-native compiler".into(),
            ));
        }
        let package =
            selected_compiler_package(&self.lock, &self.root, &request.filename, "svelte")?;
        let supported = crate::registry::SVELTE_NODE.framework_version;
        if package.version != supported {
            return Err(FerriteError::Build(format!(
                "svelte@{} native compiler host is unvalidated; this host currently validates {supported}",
                package.version
            )));
        }
        compile_svelte_core(&self.root, request)
    }
}

fn compile_svelte_core(root: &Path, request: CompileRequest) -> Result<CompileResult> {
    let filename = request.filename.clone();
    let error = |message: String| FerriteError::Build(format!("{}: {message}", filename.display()));
    let root_ast = svelte_syntax::parse_modern_root(&request.source)
        .map_err(|parse_error| error(format!("Svelte parse error: {parse_error}")))?;
    let module_raw = root_ast
        .module
        .as_ref()
        .map(|script| request.source[script.content_start..script.content_end].to_string())
        .unwrap_or_default();
    let module_is_ts = root_ast.module.as_ref().is_some_and(|script| {
        script.attributes.iter().any(|attribute| match attribute {
            Attribute::Attribute(named) => {
                &*named.name == "lang" && attribute_text(&named.value).as_deref() == Some("ts")
            }
            _ => false,
        })
    });
    let script_raw = root_ast
        .instance
        .as_ref()
        .map(|script| request.source[script.content_start..script.content_end].to_string())
        .unwrap_or_default();
    let script_is_ts = root_ast.instance.as_ref().is_some_and(|script| {
        script.attributes.iter().any(|attribute| match attribute {
            Attribute::Attribute(named) => {
                &*named.name == "lang" && attribute_text(&named.value).as_deref() == Some("ts")
            }
            _ => false,
        })
    });
    let scope_hash = format!(
        "svelte-{}",
        ferrite_core::Hash::of_str(
            &request
                .filename
                .strip_prefix(root)
                .unwrap_or(&request.filename)
                .to_string_lossy()
        )
        .short(7)
    );
    let styles = root_ast
        .styles
        .iter()
        .map(|style| style.content.styles.to_string())
        .collect::<Vec<_>>();
    if styles.len() > 1 {
        return Err(error("multiple style blocks are not yet supported".into()));
    }
    let style = styles.first().cloned().unwrap_or_default();
    let css_rules = if style.trim().is_empty() {
        Vec::new()
    } else {
        parse_simple_css_rules(&style).map_err(error)?
    };
    let selectors = css_rules
        .iter()
        .flat_map(|(selector, _)| selector.split(',').map(|part| part.trim().to_string()))
        .collect::<Vec<_>>();
    let scoped_css = scope_css_rules(&css_rules, &scope_hash);
    let script = prepare_script(
        &script_raw,
        script_is_ts,
        &filename,
        matches!(request.target, crate::compiler_host::CompileTarget::Server),
    )?;
    let module_script = prepare_module_script(&module_raw, module_is_ts, &filename)?;
    let state_vars = script.state_vars.clone();
    let proxied_states = script.proxied_states.clone();
    let server = matches!(request.target, crate::compiler_host::CompileTarget::Server);
    let code = if server {
        let body = render_ssr_fragment(
            &root_ast.fragment,
            &state_vars,
            &scope_hash,
            &selectors,
            &request.source,
        )
        .map_err(error)?;
        format!(
            "import * as $ from 'svelte/internal/server';\n{}{}\n{}\nexport default function ($$renderer) {{\n{}\n\t$$renderer.push(`{}`);\n}}\n",
            module_script.imports,
            script.server_imports,
            module_script.body,
            indent(&script.server),
            body
        )
    } else {
        let mut client = ClientCodegen::new(
            &state_vars,
            &proxied_states,
            &scope_hash,
            &selectors,
            &request.source,
        );
        let template = client
            .compile_fragment(&root_ast.fragment, "$$fragment", true, false)
            .map_err(error)?;
        if template.trim().is_empty() {
            return Err(error("component template is empty".into()));
        }
        let trailing_static =
            trailing_static_hydration_nodes(&significant_nodes(&root_ast.fragment));
        if trailing_static > 0 {
            client
                .operations
                .push_str(&hydration_next_operation(trailing_static));
        }
        let mut output = String::from("import 'svelte/internal/disclose-version';\nimport * as $ from 'svelte/internal/client';\n");
        output.push_str(&module_script.imports);
        output.push_str(&script.client_imports);
        output.push('\n');
        output.push_str(&module_script.body);
        if !module_script.body.trim().is_empty() {
            output.push('\n');
        }
        output.push_str(&format!(
            "var $$root = $.from_html(`{}`, 1);\n\n",
            escape_template(&template)
        ));
        output.push_str(&format!("export default function ($$anchor) {{\n"));
        output.push_str(&indent(&script.client));
        output.push_str("\tvar $$fragment = $$root();\n");
        output.push_str(&client.operations);
        output.push_str("\t$.append($$anchor, $$fragment);\n}\n");
        output
    };
    let css = if scoped_css.trim().is_empty() {
        Vec::new()
    } else {
        vec![crate::compiler_host::CompileCss {
            id: "style-0".into(),
            code: scoped_css,
            map: None,
            modules: None,
        }]
    };
    Ok(CompileResult {
        code,
        map: None,
        module_type: ModuleType::Js,
        css,
        dependencies: Vec::new(),
        diagnostics: Vec::new(),
        compiler_version: format!(
            "ferrite-native-svelte/0.1 subset svelte/{supported}",
            supported = crate::registry::SVELTE_NODE.framework_version
        ),
    })
}

struct PreparedModuleScript {
    imports: String,
    body: String,
}

fn prepare_module_script(
    raw: &str,
    typescript: bool,
    filename: &Path,
) -> Result<PreparedModuleScript> {
    if raw.trim().is_empty() {
        return Ok(PreparedModuleScript {
            imports: String::new(),
            body: String::new(),
        });
    }
    let stripped = strip_typescript(raw.to_string(), typescript, filename)?;
    let allocator = oxc_allocator::Allocator::default();
    let parsed =
        oxc_parser::Parser::new(&allocator, &stripped, oxc_span::SourceType::mjs()).parse();
    if !parsed.diagnostics.is_empty() {
        return Err(FerriteError::Build(format!(
            "{}: module script is not valid JavaScript after TypeScript stripping",
            filename.display()
        )));
    }
    #[derive(Default)]
    struct ModuleRuneCollector {
        found: Option<String>,
    }
    impl<'a> oxc_ast_visit::Visit<'a> for ModuleRuneCollector {
        fn visit_call_expression(&mut self, call: &oxc_ast::ast::CallExpression<'a>) {
            let callee = call.callee.get_inner_expression();
            let identifier = match callee {
                oxc_ast::ast::Expression::Identifier(identifier) => Some(identifier),
                oxc_ast::ast::Expression::StaticMemberExpression(member) => {
                    if let oxc_ast::ast::Expression::Identifier(identifier) =
                        member.object.get_inner_expression()
                    {
                        Some(identifier)
                    } else {
                        None
                    }
                }
                _ => None,
            };
            if let Some(identifier) = identifier {
                if matches!(
                    identifier.name.as_str(),
                    "$state"
                        | "$derived"
                        | "$effect"
                        | "$props"
                        | "$bindable"
                        | "$inspect"
                        | "$host"
                ) {
                    self.found = Some(identifier.name.to_string());
                }
            }
            oxc_ast_visit::walk::walk_call_expression(self, call);
        }
    }
    let mut runes = ModuleRuneCollector::default();
    runes.visit_program(&parsed.program);
    if let Some(token) = runes.found {
        return Err(FerriteError::Build(format!(
            "{}: rune `{token}` in module scripts is not yet supported by the Rust-native Svelte compiler",
            filename.display()
        )));
    }

    let mut imports = String::new();
    let mut removals = Vec::new();
    for statement in parsed.program.body.iter() {
        if let oxc_ast::ast::Statement::ImportDeclaration(import) = statement {
            removals.push((import.span.start as usize, import.span.end as usize));
            imports.push_str(&stripped[import.span.start as usize..import.span.end as usize]);
            imports.push('\n');
        }
    }
    let mut body = stripped;
    for (start, end) in removals.into_iter().rev() {
        body.replace_range(start..end, "");
    }
    Ok(PreparedModuleScript {
        imports,
        body: body.trim().to_string(),
    })
}

struct PreparedScript {
    client: String,
    server: String,
    client_imports: String,
    server_imports: String,
    state_vars: BTreeSet<String>,
    proxied_states: BTreeSet<String>,
}

fn prepare_script(
    raw: &str,
    typescript: bool,
    filename: &Path,
    _server: bool,
) -> Result<PreparedScript> {
    let unsupported = ["$effect", "$props", "$bindable", "$inspect", "$host"];
    for token in unsupported {
        if raw.contains(token) {
            return Err(FerriteError::Build(format!(
                "{}: rune `{token}` is not yet supported by the Rust-native Svelte compiler",
                filename.display()
            )));
        }
    }
    if raw.contains("$derived.by") {
        return Err(FerriteError::Build(format!(
            "{}: `$derived.by` is not yet supported by the Rust-native Svelte compiler",
            filename.display()
        )));
    }
    if has_top_level_keyword(raw, "export") {
        return Err(FerriteError::Build(format!(
            "{}: exports in component scripts are not yet supported by the Rust-native Svelte compiler",
            filename.display()
        )));
    }

    let stripped = strip_typescript(raw.to_string(), typescript, filename)?;
    let allocator = oxc_allocator::Allocator::default();
    let parsed =
        oxc_parser::Parser::new(&allocator, &stripped, oxc_span::SourceType::mjs()).parse();
    if !parsed.diagnostics.is_empty() {
        return Err(FerriteError::Build(format!(
            "{}: component script is not valid JavaScript after TypeScript stripping",
            filename.display()
        )));
    }

    #[derive(Default)]
    struct StateUseCollector {
        starts: Vec<usize>,
    }
    impl<'a> oxc_ast_visit::Visit<'a> for StateUseCollector {
        fn visit_call_expression(&mut self, call: &oxc_ast::ast::CallExpression<'a>) {
            if let oxc_ast::ast::Expression::Identifier(identifier) = &call.callee {
                if identifier.name == "$state" || identifier.name == "$derived" {
                    self.starts.push(identifier.span.start as usize);
                }
            }
            oxc_ast_visit::walk::walk_call_expression(self, call);
        }
    }

    struct AcceptedStateCall {
        start: usize,
        open: usize,
        close: usize,
        inner_start: usize,
        inner_end: usize,
        name: String,
        proxied: bool,
        derived: bool,
    }

    let mut accepted = Vec::new();
    for statement in parsed.program.body.iter() {
        if let oxc_ast::ast::Statement::VariableDeclaration(declaration) = statement {
            for declarator in declaration.declarations.iter() {
                let Some(oxc_ast::ast::Expression::CallExpression(call)) = &declarator.init else {
                    continue;
                };
                let oxc_ast::ast::Expression::Identifier(callee) = &call.callee else {
                    continue;
                };
                let derived = if callee.name == "$derived" {
                    true
                } else if callee.name == "$state" {
                    false
                } else {
                    continue;
                };
                if derived && call.arguments.len() != 1 {
                    return Err(FerriteError::Build(format!(
                        "{}: `$derived` declarations must contain exactly one expression",
                        filename.display()
                    )));
                }
                let oxc_ast::ast::BindingPattern::BindingIdentifier(binding) = &declarator.id
                else {
                    return Err(FerriteError::Build(format!(
                        "{}: `$state`/`$derived` declarations must bind a simple top-level variable",
                        filename.display()
                    )));
                };
                let bytes = stripped.as_bytes();
                let mut open = callee.span.end as usize;
                while bytes.get(open).is_some_and(u8::is_ascii_whitespace) {
                    open += 1;
                }
                if bytes.get(open) != Some(&b'(') {
                    return Err(FerriteError::Build(format!(
                        "{}: malformed `$state` call",
                        filename.display()
                    )));
                }
                let close = call.span.end as usize - 1;
                if bytes.get(close) != Some(&b')') {
                    return Err(FerriteError::Build(format!(
                        "{}: malformed `$state` call",
                        filename.display()
                    )));
                }
                let proxied = !derived && !call.arguments.is_empty();
                let (inner_start, inner_end) = if let Some(argument) = call.arguments.first() {
                    let span = argument.span();
                    (span.start as usize, span.end as usize)
                } else {
                    (open + 1, close)
                };
                accepted.push(AcceptedStateCall {
                    start: callee.span.start as usize,
                    open,
                    close,
                    inner_start,
                    inner_end,
                    name: binding.name.to_string(),
                    proxied,
                    derived,
                });
            }
        }
    }

    let mut collector = StateUseCollector::default();
    collector.visit_program(&parsed.program);
    let accepted_starts = accepted
        .iter()
        .map(|call| call.start)
        .collect::<BTreeSet<_>>();
    if collector
        .starts
        .iter()
        .any(|start| !accepted_starts.contains(start))
    {
        return Err(FerriteError::Build(format!(
            "{}: `$state`/`$derived` declarations must be simple top-level component variables in the Rust-native compiler",
            filename.display()
        )));
    }

    let mut state_vars = BTreeSet::new();
    let mut proxied_states = BTreeSet::new();
    let mut client = String::with_capacity(stripped.len());
    let mut server = String::with_capacity(stripped.len());
    let mut cursor = 0;
    let mut derived_vars = BTreeSet::new();
    for call in accepted {
        let inner = &stripped[call.inner_start..call.inner_end];
        client.push_str(&stripped[cursor..call.start]);
        server.push_str(&stripped[cursor..call.start]);
        if call.derived {
            derived_vars.insert(call.name.clone());
            client.push_str("$.derived(() => (");
            client.push_str(inner);
            client.push_str("))");
            server.push('(');
            server.push_str(inner);
            server.push(')');
        } else {
            state_vars.insert(call.name.clone());
            proxied_states.insert(call.name);
            if call.proxied {
                client.push_str("$.state($.proxy(");
            } else {
                client.push_str("$.state(");
            }
            client.push_str(inner);
            if call.proxied {
                client.push(')');
            }
            client.push(')');
            if inner.trim().is_empty() {
                server.push_str("(void 0)");
            } else {
                server.push('(');
                server.push_str(inner);
                server.push(')');
            }
        }
        cursor = call.close + 1;
    }
    validate_readonly_runes(&stripped, &derived_vars, filename)?;
    state_vars.extend(derived_vars);
    client.push_str(&stripped[cursor..]);
    server.push_str(&stripped[cursor..]);
    let (client_imports, client) = hoist_imports(client, filename)?;
    let (server_imports, server) = hoist_imports(server, filename)?;
    let client = rewrite_script_state_references(&client, &state_vars, &proxied_states)
        .map_err(|message| FerriteError::Build(format!("{}: {message}", filename.display())))?;
    Ok(PreparedScript {
        client,
        server,
        client_imports,
        server_imports,
        state_vars,
        proxied_states,
    })
}

fn validate_readonly_runes(
    script: &str,
    readonly_vars: &BTreeSet<String>,
    filename: &Path,
) -> Result<()> {
    if readonly_vars.is_empty() {
        return Ok(());
    }
    let allocator = oxc_allocator::Allocator::default();
    let parsed = oxc_parser::Parser::new(&allocator, script, oxc_span::SourceType::mjs()).parse();
    if !parsed.diagnostics.is_empty() {
        return Err(FerriteError::Build(format!(
            "{}: component script is not valid JavaScript after TypeScript stripping",
            filename.display()
        )));
    }
    let scoping = oxc_semantic::SemanticBuilder::new()
        .build(&parsed.program)
        .semantic
        .into_scoping();
    let readonly_symbols = scoping
        .symbol_ids()
        .filter(|symbol| {
            readonly_vars.contains(scoping.symbol_name(*symbol))
                && scoping.symbol_scope_id(*symbol) == scoping.root_scope_id()
        })
        .collect::<Vec<_>>();
    struct WriteVisitor<'s, 'v> {
        scoping: &'s oxc_semantic::Scoping,
        readonly_vars: &'v BTreeSet<String>,
        readonly_symbols: &'v [oxc_syntax::symbol::SymbolId],
        written: Option<String>,
    }
    impl<'a> oxc_ast_visit::Visit<'a> for WriteVisitor<'_, '_> {
        fn visit_identifier_reference(
            &mut self,
            identifier: &oxc_ast::ast::IdentifierReference<'a>,
        ) {
            if self.written.is_none()
                && self.readonly_vars.contains(identifier.name.as_str())
                && identifier
                    .reference_id
                    .get()
                    .and_then(|id| self.scoping.get_reference(id).symbol_id())
                    .is_some_and(|symbol| self.readonly_symbols.contains(&symbol))
                && identifier
                    .reference_id
                    .get()
                    .is_some_and(|id| self.scoping.get_reference(id).is_write())
            {
                self.written = Some(identifier.name.to_string());
            }
        }
    }
    let mut visitor = WriteVisitor {
        scoping: &scoping,
        readonly_vars,
        readonly_symbols: &readonly_symbols,
        written: None,
    };
    visitor.visit_program(&parsed.program);
    if let Some(name) = visitor.written {
        return Err(FerriteError::Build(format!(
            "{}: derived rune `{name}` is read-only and cannot be reassigned",
            filename.display()
        )));
    }
    Ok(())
}

fn hoist_imports(code: String, filename: &Path) -> Result<(String, String)> {
    let allocator = oxc_allocator::Allocator::default();
    let parsed = oxc_parser::Parser::new(&allocator, &code, oxc_span::SourceType::mjs()).parse();
    if !parsed.diagnostics.is_empty() {
        return Err(FerriteError::Build(format!(
            "{}: component script is not valid JavaScript after TypeScript stripping",
            filename.display()
        )));
    }
    let mut imports = String::new();
    let mut removals = Vec::new();
    for statement in parsed.program.body.iter() {
        match statement {
            oxc_ast::ast::Statement::ImportDeclaration(import) => {
                let start = import.span.start as usize;
                let end = import.span.end as usize;
                imports.push_str(&code[start..end]);
                imports.push('\n');
                removals.push((start, end));
            }
            oxc_ast::ast::Statement::ExportAllDeclaration(_)
            | oxc_ast::ast::Statement::ExportDefaultDeclaration(_)
            | oxc_ast::ast::Statement::ExportDeclaration(_)
            | oxc_ast::ast::Statement::ExportNamedDeclaration(_)
            | oxc_ast::ast::Statement::ExportFromDeclaration(_) => {
                return Err(FerriteError::Build(format!(
                    "{}: exports in component scripts are not yet supported by the Rust-native Svelte compiler",
                    filename.display()
                )));
            }
            _ => {}
        }
    }
    if removals.is_empty() {
        return Ok((imports, code));
    }
    let mut body = code;
    for (start, end) in removals.into_iter().rev() {
        body.replace_range(start..end, "");
    }
    Ok((imports, body))
}

fn has_top_level_keyword(source: &str, keyword: &str) -> bool {
    source.lines().any(|line| {
        let line = line.trim_start();
        line.starts_with(&format!("{keyword} "))
            || line.starts_with(&format!("{keyword}\t"))
            || line.starts_with(&format!("{keyword}{{"))
    })
}

fn strip_typescript(code: String, typescript: bool, filename: &Path) -> Result<String> {
    if !typescript {
        return Ok(code);
    }
    use ferrite_transform::{JsCompiler, OxcCompiler, OxcOptions, TransformRequest};
    let compiler = OxcCompiler::new(OxcOptions::default());
    let id = filename.to_string_lossy().into_owned();
    let mut request = TransformRequest::new(id, code, ModuleType::Ts);
    request.typescript_only_remove_type_imports = true;
    Ok(compiler.transform(request)?.code)
}

struct ClientCodegen<'a> {
    state_vars: &'a BTreeSet<String>,
    proxied_states: &'a BTreeSet<String>,
    scope_hash: &'a str,
    selectors: &'a [String],
    source: &'a str,
    counter: usize,
    operations: String,
    last_dynamic_siblings: HashMap<String, (usize, String)>,
}

impl<'a> ClientCodegen<'a> {
    fn new(
        state_vars: &'a BTreeSet<String>,
        proxied_states: &'a BTreeSet<String>,
        scope_hash: &'a str,
        selectors: &'a [String],
        source: &'a str,
    ) -> Self {
        Self {
            state_vars,
            proxied_states,
            scope_hash,
            selectors,
            source,
            counter: 0,
            operations: String::new(),
            last_dynamic_siblings: HashMap::new(),
        }
    }
    fn var(&mut self, prefix: &str) -> String {
        self.counter += 1;
        format!("{prefix}_{}", self.counter)
    }
    fn compile_fragment(
        &mut self,
        fragment: &Fragment,
        parent: &str,
        root: bool,
        parent_is_exact_node: bool,
    ) -> std::result::Result<String, String> {
        let nodes = significant_nodes(fragment);
        let mut html = String::new();
        for (index, template_node) in nodes.iter().enumerate() {
            match template_node {
                TemplateNode::Space => html.push(' '),
                TemplateNode::Node(Node::Text(text)) => html.push_str(&text.raw),
                TemplateNode::Node(Node::Comment(comment)) => {
                    html.push_str("<!--");
                    html.push_str(&comment.data);
                    html.push_str("-->");
                }
                TemplateNode::Node(Node::ExpressionTag(_)) => {
                    return Err(
                        "bare root/expression text outside an element is not yet supported".into(),
                    );
                }
                TemplateNode::Node(Node::RegularElement(element)) => {
                    html.push_str(&self.compile_element(
                        element,
                        parent,
                        index,
                        root,
                        parent_is_exact_node,
                    )?);
                }
                TemplateNode::Node(Node::IfBlock(block)) => {
                    html.push_str(&self.compile_if(block, parent, index, root)?);
                }
                TemplateNode::Node(node) => {
                    return Err(format!(
                        "Svelte template construct `{}` is not yet supported by the Rust-native compiler",
                        node_name(node)
                    ));
                }
            }
        }
        Ok(html)
    }
    fn compile_if(
        &mut self,
        block: &svelte_syntax::ast::modern::IfBlock,
        parent: &str,
        index: usize,
        parent_root: bool,
    ) -> std::result::Result<String, String> {
        let variable = self.var("if");
        let access =
            if let Some((previous_index, previous)) = self.last_dynamic_siblings.get(parent) {
                if index <= *previous_index {
                    return Err("internal error: if block was compiled out of order".to_string());
                }
                let count = index - *previous_index;
                if count == 1 {
                    format!("$.sibling({previous})")
                } else {
                    format!("$.sibling({previous}, {count})")
                }
            } else {
                access(parent, index, parent_root)
            };
        self.operations
            .push_str(&format!("\tvar {variable} = {access};\n"));
        self.last_dynamic_siblings
            .insert(parent.to_string(), (index, variable.clone()));
        self.compile_if_contents(block, &variable, false)?;
        Ok("<!>".to_string())
    }

    fn compile_if_contents(
        &mut self,
        block: &svelte_syntax::ast::modern::IfBlock,
        variable: &str,
        elseif: bool,
    ) -> std::result::Result<(), String> {
        let test = rewrite_state_expression(
            expression_source(self.source, &block.test),
            self.state_vars,
            self.proxied_states,
        )?;
        let branch_prefix = self.var("branch");
        let consequent_name = format!("{branch_prefix}_consequent");
        let alternate_name = format!("{branch_prefix}_alternate");
        self.operations.push_str("\t{\n");
        self.compile_branch_fragment(&block.consequent, &consequent_name)?;
        let has_alternate = if let Some(alternate) = block.alternate.as_deref() {
            match alternate {
                svelte_syntax::ast::modern::Alternate::Fragment(fragment) => {
                    if let Some(nested_block) = nested_else_if(fragment) {
                        self.compile_nested_if_alternate(nested_block, &alternate_name)?;
                    } else {
                        self.compile_branch_fragment(fragment, &alternate_name)?;
                    }
                }
                svelte_syntax::ast::modern::Alternate::IfBlock(nested_block) => {
                    self.compile_nested_if_alternate(nested_block, &alternate_name)?;
                }
            }
            true
        } else {
            false
        };
        self.operations.push_str(&format!(
            "\t\t$.if({variable}, ($$render) => {{\n\t\t\tif ({test}) $$render({consequent_name});"
        ));
        if has_alternate {
            self.operations
                .push_str(&format!(" else $$render({alternate_name}, false);"));
        }
        if elseif {
            self.operations.push_str("\n\t\t}, true);\n\t}\n");
        } else {
            self.operations.push_str("\n\t\t});\n\t}\n");
        }
        Ok(())
    }

    fn compile_nested_if_alternate(
        &mut self,
        nested_block: &svelte_syntax::ast::modern::IfBlock,
        alternate_name: &str,
    ) -> std::result::Result<(), String> {
        let nested_anchor = self.var("if");
        let fragment_var = format!("$$fragment_{alternate_name}");
        self.operations.push_str(&format!(
            "\t\tvar {alternate_name} = ($$anchor) => {{\n\t\t\tvar {fragment_var} = $.comment();\n\t\t\tvar {nested_anchor} = $.first_child({fragment_var});\n"
        ));
        self.compile_if_contents(nested_block, &nested_anchor, true)?;
        self.operations.push_str(&format!(
            "\t\t\t$.append($$anchor, {fragment_var});\n\t\t}};\n"
        ));
        Ok(())
    }

    fn compile_branch_fragment(
        &mut self,
        fragment: &Fragment,
        name: &str,
    ) -> std::result::Result<(), String> {
        let mut nested = ClientCodegen::new(
            self.state_vars,
            self.proxied_states,
            self.scope_hash,
            self.selectors,
            self.source,
        );
        let fragment_var = format!("$$fragment_{name}");
        let branch_nodes = significant_nodes(fragment);
        let single_exact_node = branch_nodes.len() == 1
            && matches!(branch_nodes[0], TemplateNode::Node(Node::RegularElement(_)));
        let html = nested.compile_fragment(fragment, &fragment_var, true, single_exact_node)?;
        let flags = if single_exact_node { "" } else { ", 1" };
        self.operations.push_str(&format!(
            "\t\tvar {name} = ($$anchor) => {{\n\t\t\tvar {fragment_var} = $.from_html(`{}`{})();\n",
            escape_template(&html),
            flags
        ));
        for line in nested.operations.lines() {
            self.operations.push('\t');
            self.operations.push_str(line);
            self.operations.push('\n');
        }
        let trailing_static = trailing_static_hydration_nodes(&branch_nodes);
        if trailing_static > 0 {
            self.operations.push('\t');
            self.operations
                .push_str(&hydration_next_operation(trailing_static));
        }
        self.operations.push_str(&format!(
            "\t\t\t$.append($$anchor, {fragment_var});\n\t\t}};\n"
        ));
        Ok(())
    }

    fn compile_element(
        &mut self,
        element: &RegularElement,
        parent: &str,
        index: usize,
        parent_root: bool,
        parent_is_exact_node: bool,
    ) -> std::result::Result<String, String> {
        let dynamic = element_needs_dynamic(element);
        let variable = dynamic.then(|| {
            let variable = self.var("el");
            let access = if parent_is_exact_node && index == 0 {
                parent.to_string()
            } else if let Some((previous_index, previous)) = self.last_dynamic_siblings.get(parent)
            {
                if index <= *previous_index {
                    return "internal error: dynamic siblings were compiled out of order"
                        .to_string();
                }
                let count = index - *previous_index;
                if count == 1 {
                    format!("$.sibling({previous})")
                } else {
                    format!("$.sibling({previous}, {count})")
                }
            } else {
                access(parent, index, parent_root)
            };
            self.operations
                .push_str(&format!("\tvar {variable} = {access};\n"));
            self.last_dynamic_siblings
                .insert(parent.to_string(), (index, variable.clone()));
            variable
        });
        let mut html = String::new();
        html.push('<');
        html.push_str(&element.name);
        let mut class_value = None;
        let mut has_dynamic_class = false;
        let mut dynamic_attributes = Vec::new();
        for attribute in element.attributes.iter() {
            match attribute {
                Attribute::Attribute(named) => {
                    if named.name.starts_with("on") {
                        continue;
                    }
                    match &named.value {
                        AttributeValueKind::Boolean(true) => {
                            html.push(' ');
                            html.push_str(&named.name);
                        }
                        AttributeValueKind::Values(values) => {
                            if values.iter().any(|part| matches!(part, AttributeValue::ExpressionTag(_))) {
                                let expression = attribute_values_expression(
                                    values,
                                    self.state_vars,
                                    self.proxied_states,
                                    self.source,
                                    true,
                                )?;
                                validate_dynamic_attribute_target(&element.name, &named.name)?;
                                has_dynamic_class |= &*named.name == "class";
                                dynamic_attributes.push((named.name.to_string(), expression));
                            } else {
                                let mut value = String::new();
                                for part in values.iter() {
                                    match part {
                                        AttributeValue::Text(text) => value.push_str(&text.raw),
                                        AttributeValue::ExpressionTag(_) => unreachable!(),
                                    }
                                }
                                if &*named.name == "class" {
                                    class_value = Some(value.clone());
                                }
                                html.push_str(&format!(" {}=\"{}\"", named.name, escape_attr(&value)));
                            }
                        }
                        AttributeValueKind::ExpressionTag(tag) => {
                            let expression = rewrite_state_expression(
                                expression_source(self.source, &tag.expression),
                                self.state_vars,
                                self.proxied_states,
                            )?;
                            validate_dynamic_attribute_target(&element.name, &named.name)?;
                            has_dynamic_class |= &*named.name == "class";
                            dynamic_attributes.push((named.name.to_string(), expression));
                        }
                        AttributeValueKind::Boolean(false) => {}
                    }
                }
                Attribute::OnDirective(_) => {}
                _ => return Err("spread, bind, class, style, transition, animation, action, and attachment directives are not yet supported".into()),
            }
        }
        let matches_scope = if element_has_dynamic_attribute(element, "id") {
            element_matches_dynamic_id_selectors(element, self.selectors, class_value.as_deref())
        } else {
            element_matches_simple_selectors(element, self.selectors, class_value.as_deref())
        };
        if !has_dynamic_class && matches_scope {
            if class_value.is_none() {
                html.push_str(&format!(" class=\"{}\"", self.scope_hash));
            } else {
                // The class attribute was already emitted. This subset only supports
                // one class attribute, so append by rewriting the emitted value.
                let needle = format!(
                    " class=\"{}\"",
                    escape_attr(class_value.as_deref().unwrap())
                );
                let replacement = format!(
                    " class=\"{} {}\"",
                    escape_attr(class_value.as_deref().unwrap()),
                    self.scope_hash
                );
                html = html.replacen(&needle, &replacement, 1);
            }
        }
        html.push('>');
        let children = significant_nodes(&element.fragment);
        let text_container = children.iter().all(|node| {
            matches!(
                node,
                TemplateNode::Space | TemplateNode::Node(Node::Text(_) | Node::ExpressionTag(_))
            )
        });
        if text_container {
            let has_expression = children
                .iter()
                .any(|node| matches!(node, TemplateNode::Node(Node::ExpressionTag(_))));
            if has_expression {
                html.push(' ');
                let variable = variable.as_ref().ok_or_else(|| {
                    "internal error: dynamic element missing variable".to_string()
                })?;
                let text_variable = self.var("text");
                self.operations.push_str(&format!(
                    "\tvar {text_variable} = $.child({variable});\n\t$.reset({variable});\n"
                ));
                let template = text_template(
                    &children,
                    self.state_vars,
                    self.proxied_states,
                    self.source,
                    true,
                )?;
                self.operations.push_str(&format!(
                    "\t$.template_effect(() => $.set_text({text_variable}, `{template}`));\n"
                ));
            } else {
                for node in children {
                    if let TemplateNode::Node(Node::Text(text)) = node {
                        html.push_str(&text.raw);
                    }
                }
            }
        } else {
            if element_needs_dynamic_children(element) {
                let significant = significant_nodes(&element.fragment);
                let last_dynamic = significant.iter().rposition(|node| match node {
                    TemplateNode::Node(Node::ExpressionTag(_)) => true,
                    TemplateNode::Node(Node::RegularElement(child)) => element_needs_dynamic(child),
                    TemplateNode::Node(Node::IfBlock(_)) => true,
                    _ => false,
                });
                if last_dynamic.is_some_and(|index| index + 1 < significant.len()) {
                    return Err("dynamic content followed by trailing static siblings is not yet hydration-safe in the Rust-native compiler".into());
                }
            }
            let parent_var = variable.clone().unwrap_or_else(|| parent.to_string());
            let nested = self.compile_fragment(&element.fragment, &parent_var, false, false)?;
            html.push_str(&nested);
            if let Some(variable) = &variable {
                if element_needs_dynamic_children(element) {
                    self.operations
                        .push_str(&format!("\t$.reset({variable});\n"));
                }
            }
        }
        if !is_void(&element.name) {
            html.push_str("</");
            html.push_str(&element.name);
            html.push('>');
        }
        if let Some(variable) = &variable {
            let dynamic_class_scoped = dynamic_attributes.iter().any(|(name, _)| name == "class")
                && element_matches_dynamic_class_selectors(element, self.selectors);
            if element.name.eq_ignore_ascii_case("input")
                && dynamic_attributes
                    .iter()
                    .any(|(name, _)| name == "value" || name == "checked")
            {
                self.operations
                    .push_str(&format!("\t$.remove_input_defaults({variable});\n"));
            }
            for (name, expression) in dynamic_attributes {
                if name == "class" {
                    let hash = if dynamic_class_scoped {
                        format!(", '{}'", self.scope_hash)
                    } else {
                        String::new()
                    };
                    self.operations.push_str(&format!(
                        "\t$.template_effect(() => $.set_class({variable}, {variable} instanceof SVGElement ? 0 : 1, $.clsx({expression}){hash}));\n"
                    ));
                } else if name == "style" {
                    self.operations.push_str(&format!(
                        "\t$.template_effect(() => $.set_style({variable}, {expression}));\n"
                    ));
                } else if name == "value" {
                    self.operations.push_str(&format!(
                        "\t$.template_effect(() => $.set_value({variable}, {expression}));\n"
                    ));
                } else if name == "checked" {
                    self.operations.push_str(&format!(
                        "\t$.template_effect(() => $.set_checked({variable}, {expression}));\n"
                    ));
                } else if name == "selected" {
                    self.operations.push_str(&format!(
                        "\t$.template_effect(() => $.set_selected({variable}, {expression}));\n"
                    ));
                } else if name.starts_with("xlink:") {
                    self.operations.push_str(&format!(
                        "\t$.template_effect(() => $.set_xlink_attribute({variable}, {name:?}, {expression}));\n"
                    ));
                } else if let Some(property) =
                    boolean_attribute_property(&name.to_ascii_lowercase())
                {
                    self.operations.push_str(&format!(
                        "\t$.template_effect(() => {{ {variable}.{property} = {expression}; }});\n"
                    ));
                } else {
                    self.operations.push_str(&format!(
                        "\t$.template_effect(() => $.set_attribute({variable}, {name:?}, {expression}));\n"
                    ));
                }
            }
            for attribute in element.attributes.iter() {
                match attribute {
                    Attribute::Attribute(named)
                        if named.name.starts_with("on") && named.name.len() > 2 =>
                    {
                        if let AttributeValueKind::ExpressionTag(tag) = &named.value {
                            let event = &named.name[2..];
                            let expression = expression_source(self.source, &tag.expression);
                            let rewritten = rewrite_state_expression(
                                &expression,
                                self.state_vars,
                                self.proxied_states,
                            )?;
                            self.operations.push_str(&format!(
                                "\t{variable}.addEventListener({event:?}, function (...$$args) {{ ({rewritten})?.apply(this, $$args); }});\n"
                            ));
                        }
                    }
                    Attribute::OnDirective(directive) => {
                        if !directive.modifiers.is_empty() {
                            return Err("event modifiers are not yet supported".into());
                        }
                        let expression = expression_source(self.source, &directive.expression);
                        if expression.is_empty() {
                            return Err("shorthand event directives are not yet supported".into());
                        }
                        let rewritten = rewrite_state_expression(
                            expression,
                            self.state_vars,
                            self.proxied_states,
                        )?;
                        let event = &*directive.name;
                        self.operations.push_str(&format!(
                            "\t{variable}.addEventListener({event:?}, function (...$$args) {{ ({rewritten})?.apply(this, $$args); }});\n"
                        ));
                    }
                    _ => {}
                }
            }
        }
        Ok(html)
    }
}

#[derive(Clone, Copy)]
enum TemplateNode<'a> {
    Node(&'a Node),
    /// Svelte collapses whitespace-only text between meaningful sibling nodes
    /// to one space, while removing whitespace-only boundary text.
    Space,
}

fn significant_nodes(fragment: &Fragment) -> Vec<TemplateNode<'_>> {
    let meaningful = fragment
        .nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| !matches!(node, Node::Text(text) if text.raw.trim().is_empty()))
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    let Some((first, last)) = meaningful.first().copied().zip(meaningful.last().copied()) else {
        return Vec::new();
    };
    let mut output = Vec::new();
    let mut pending_space = false;
    for (index, node) in fragment.nodes.iter().enumerate() {
        if index < first || index > last {
            continue;
        }
        if matches!(node, Node::Text(text) if text.raw.trim().is_empty()) {
            pending_space = true;
            continue;
        }
        if pending_space
            && !matches!(output.last(), Some(TemplateNode::Space))
            && !output.is_empty()
        {
            output.push(TemplateNode::Space);
        }
        pending_space = false;
        output.push(TemplateNode::Node(node));
    }
    output
}

fn nested_else_if<'a>(fragment: &'a Fragment) -> Option<&'a svelte_syntax::ast::modern::IfBlock> {
    let nodes = significant_nodes(fragment);
    if nodes.len() != 1 {
        return None;
    }
    match nodes[0] {
        TemplateNode::Node(Node::IfBlock(block)) if block.elseif => Some(block),
        _ => None,
    }
}

fn trailing_static_hydration_nodes(nodes: &[TemplateNode<'_>]) -> usize {
    let mut trailing = 0;
    let mut saw_traversed = false;
    for node in nodes.iter().rev() {
        let traverses = match node {
            TemplateNode::Node(Node::RegularElement(element)) => element_needs_dynamic(element),
            TemplateNode::Node(Node::IfBlock(_)) => true,
            TemplateNode::Node(Node::ExpressionTag(_)) => true,
            _ => false,
        };
        if traverses {
            saw_traversed = true;
            break;
        }
        trailing += 1;
    }
    if saw_traversed {
        trailing
    } else {
        trailing.saturating_sub(1)
    }
}

fn hydration_next_operation(count: usize) -> String {
    if count == 1 {
        "\t$.next();\n".to_string()
    } else {
        format!("\t$.next({count});\n")
    }
}

fn access(parent: &str, index: usize, root: bool) -> String {
    let first = if root {
        format!("$.first_child({parent})")
    } else {
        format!("$.child({parent})")
    };
    if index == 0 {
        first
    } else {
        format!("$.sibling({first}, {index})")
    }
}

fn validate_dynamic_attribute_target(element: &str, name: &str) -> std::result::Result<(), String> {
    let element = element.to_ascii_lowercase();
    let name = name.to_ascii_lowercase();
    match name.as_str() {
        "value" if element != "input" && element != "button" => Err(format!(
            "dynamic `value` attributes on <{element}> are not yet supported; use <input>, <button>, or the embedded compiler"
        )),
        "checked" if element != "input" => Err(format!(
            "dynamic `checked` attributes are only supported on <input> in the Rust-native compiler"
        )),
        "selected" if element != "option" => Err(format!(
            "dynamic `selected` attributes are only supported on <option> in the Rust-native compiler"
        )),
        _ => Ok(()),
    }
}

fn boolean_attribute_property(name: &str) -> Option<&'static str> {
    match name {
        "allowfullscreen" => Some("allowFullscreen"),
        "async" => Some("async"),
        "autofocus" => Some("autofocus"),
        "autoplay" => Some("autoplay"),
        "checked" => Some("checked"),
        "controls" => Some("controls"),
        "default" => Some("default"),
        "disabled" => Some("disabled"),
        "formnovalidate" => Some("formNoValidate"),
        "indeterminate" => Some("indeterminate"),
        "inert" => Some("inert"),
        "ismap" => Some("isMap"),
        "loop" => Some("loop"),
        "multiple" => Some("multiple"),
        "muted" => Some("muted"),
        "nomodule" => Some("noModule"),
        "novalidate" => Some("noValidate"),
        "open" => Some("open"),
        "playsinline" => Some("playsInline"),
        "readonly" => Some("readOnly"),
        "required" => Some("required"),
        "reversed" => Some("reversed"),
        "seamless" => Some("seamless"),
        "selected" => Some("selected"),
        "webkitdirectory" => Some("webkitdirectory"),
        "defer" => Some("defer"),
        "disablepictureinpicture" => Some("disablePictureInPicture"),
        "disableremoteplayback" => Some("disableRemotePlayback"),
        _ => None,
    }
}

fn is_boolean_attribute(name: &str) -> bool {
    boolean_attribute_property(&name.to_ascii_lowercase()).is_some()
}

fn dynamic_attribute_output_name(name: &str) -> String {
    if is_boolean_attribute(name) {
        name.to_ascii_lowercase()
    } else {
        name.to_string()
    }
}

fn attribute_is_dynamic(value: &AttributeValueKind) -> bool {
    match value {
        AttributeValueKind::ExpressionTag(_) => true,
        AttributeValueKind::Values(values) => values
            .iter()
            .any(|part| matches!(part, AttributeValue::ExpressionTag(_))),
        AttributeValueKind::Boolean(_) => false,
    }
}

fn attribute_values_expression(
    values: &[AttributeValue],
    state_vars: &BTreeSet<String>,
    proxied_states: &BTreeSet<String>,
    source: &str,
    client: bool,
) -> std::result::Result<String, String> {
    let mut output = String::from("`");
    for part in values {
        match part {
            AttributeValue::Text(text) => output.push_str(&escape_template(&text.data)),
            AttributeValue::ExpressionTag(tag) => {
                let mut expression = expression_source(source, &tag.expression).to_string();
                if client {
                    expression = rewrite_state_expression(&expression, state_vars, proxied_states)?;
                }
                if client {
                    output.push_str(&format!("${{({expression}) ?? ''}}"));
                } else {
                    output.push_str(&format!("${{$.stringify({expression})}}"));
                }
            }
        }
    }
    output.push('`');
    Ok(output)
}

fn element_needs_dynamic(element: &RegularElement) -> bool {
    element.attributes.iter().any(|attribute| {
        matches!(attribute, Attribute::Attribute(named) if named.name.starts_with("on"))
            || matches!(attribute, Attribute::Attribute(named) if attribute_is_dynamic(&named.value))
            || matches!(attribute, Attribute::OnDirective(_))
    }) || element_needs_dynamic_children(element)
}

fn element_needs_dynamic_children(element: &RegularElement) -> bool {
    element.fragment.nodes.iter().any(|node| match node {
        Node::ExpressionTag(_) => true,
        Node::RegularElement(child) => element_needs_dynamic(child),
        Node::IfBlock(_) => true,
        _ => false,
    })
}

fn node_name(node: &Node) -> &'static str {
    match node {
        Node::IfBlock(_) => "if block",
        Node::EachBlock(_) => "each block",
        Node::KeyBlock(_) => "key block",
        Node::AwaitBlock(_) => "await block",
        Node::SnippetBlock(_) => "snippet block",
        Node::RenderTag(_) => "render tag",
        Node::HtmlTag(_) => "html tag",
        Node::ConstTag(_) => "const tag",
        Node::DebugTag(_) => "debug tag",
        Node::Component(_) => "component",
        Node::SlotElement(_) => "slot",
        Node::SvelteHead(_) => "svelte:head",
        Node::SvelteBoundary(_) => "svelte:boundary",
        _ => "construct",
    }
}

fn expression_source<'a>(
    source: &'a str,
    expression: &svelte_syntax::ast::modern::Expression,
) -> &'a str {
    source
        .get(expression.start..expression.end)
        .unwrap_or("")
        .trim()
}

fn text_template(
    nodes: &[TemplateNode<'_>],
    state_vars: &BTreeSet<String>,
    proxied_states: &BTreeSet<String>,
    source: &str,
    client: bool,
) -> std::result::Result<String, String> {
    let mut output = String::new();
    for node in nodes {
        match node {
            TemplateNode::Space => output.push(' '),
            TemplateNode::Node(Node::Text(text)) => output.push_str(&escape_template(&text.data)),
            TemplateNode::Node(Node::ExpressionTag(tag)) => {
                let mut expression = expression_source(source, &tag.expression).to_string();
                if client {
                    expression = rewrite_state_expression(&expression, state_vars, proxied_states)?;
                }
                output.push_str(&format!("${{({expression}) ?? ''}}"));
            }
            _ => {
                return Err(
                    "nested elements mixed with interpolated text are not yet supported".into(),
                )
            }
        }
    }
    Ok(output)
}

#[derive(Default)]
struct ExpressionRewrite {
    references: Vec<StateReference>,
    assignments: Vec<AssignmentRewrite>,
    unsupported_write: bool,
}

#[derive(Clone)]
struct StateReference {
    start: usize,
    end: usize,
    name: String,
    write: bool,
    shorthand: bool,
    new_callee: bool,
}

#[derive(Clone)]
struct AssignmentRewrite {
    start: usize,
    end: usize,
    left_start: usize,
    right_start: usize,
    right_end: usize,
    name: String,
    operator: String,
}

struct ExpressionVisitor<'s, 'v> {
    scoping: &'s oxc_semantic::Scoping,
    state_vars: &'v BTreeSet<String>,
    rewrite: ExpressionRewrite,
}

impl ExpressionVisitor<'_, '_> {
    fn unresolved_state(&self, identifier: &oxc_ast::ast::IdentifierReference<'_>) -> bool {
        if !self.state_vars.contains(identifier.name.as_str()) {
            return false;
        }
        identifier
            .reference_id
            .get()
            .is_some_and(|id| self.scoping.get_reference(id).symbol_id().is_none())
    }
}

impl<'a> oxc_ast_visit::Visit<'a> for ExpressionVisitor<'_, '_> {
    fn visit_identifier_reference(&mut self, identifier: &oxc_ast::ast::IdentifierReference<'a>) {
        if self.unresolved_state(identifier) {
            let write = identifier
                .reference_id
                .get()
                .is_some_and(|id| self.scoping.get_reference(id).is_write());
            self.rewrite.references.push(StateReference {
                start: identifier.span.start as usize,
                end: identifier.span.end as usize,
                name: identifier.name.to_string(),
                write,
                shorthand: false,
                new_callee: false,
            });
        }
    }

    fn visit_new_expression(&mut self, expression: &oxc_ast::ast::NewExpression<'a>) {
        let mut walk_callee = true;
        if let oxc_ast::ast::Expression::Identifier(identifier) = &expression.callee {
            if self.unresolved_state(identifier) {
                self.rewrite.references.push(StateReference {
                    start: identifier.span.start as usize,
                    end: identifier.span.end as usize,
                    name: identifier.name.to_string(),
                    write: false,
                    shorthand: false,
                    new_callee: true,
                });
                walk_callee = false;
            }
        }
        if walk_callee {
            self.visit_expression(&expression.callee);
        }
        for argument in expression.arguments.iter() {
            self.visit_argument(argument);
        }
    }

    fn visit_object_property(&mut self, property: &oxc_ast::ast::ObjectProperty<'a>) {
        if property.shorthand {
            if let oxc_ast::ast::Expression::Identifier(identifier) = &property.value {
                if self.unresolved_state(identifier) {
                    self.rewrite.references.push(StateReference {
                        start: identifier.span.start as usize,
                        end: identifier.span.end as usize,
                        name: identifier.name.to_string(),
                        write: false,
                        shorthand: true,
                        new_callee: false,
                    });
                    return;
                }
            }
        }
        oxc_ast_visit::walk::walk_object_property(self, property);
    }

    fn visit_assignment_expression(&mut self, assignment: &oxc_ast::ast::AssignmentExpression<'a>) {
        if let oxc_ast::ast::AssignmentTarget::AssignmentTargetIdentifier(identifier) =
            &assignment.left
        {
            if self.unresolved_state(identifier) {
                let operator = assignment.operator.as_str().to_string();
                if matches!(
                    operator.as_str(),
                    "=" | "+="
                        | "-="
                        | "*="
                        | "/="
                        | "%="
                        | "**="
                        | "<<="
                        | ">>="
                        | ">>>="
                        | "&="
                        | "|="
                        | "^="
                ) {
                    self.rewrite.assignments.push(AssignmentRewrite {
                        start: assignment.span.start as usize,
                        end: assignment.span.end as usize,
                        left_start: identifier.span.start as usize,
                        right_start: assignment.right.span().start as usize,
                        right_end: assignment.right.span().end as usize,
                        name: identifier.name.to_string(),
                        operator,
                    });
                } else {
                    self.rewrite.unsupported_write = true;
                }
            }
        }
        oxc_ast_visit::walk::walk_assignment_expression(self, assignment);
    }

    fn visit_update_expression(&mut self, update: &oxc_ast::ast::UpdateExpression<'a>) {
        if let oxc_ast::ast::SimpleAssignmentTarget::AssignmentTargetIdentifier(identifier) =
            &update.argument
        {
            if self.unresolved_state(identifier) {
                self.rewrite.unsupported_write = true;
            }
        }
        oxc_ast_visit::walk::walk_update_expression(self, update);
    }
}

fn analyze_state_expression(
    expression: &str,
    state_vars: &BTreeSet<String>,
) -> std::result::Result<ExpressionRewrite, String> {
    if state_vars.is_empty()
        || !state_vars
            .iter()
            .any(|variable| expression.contains(variable))
    {
        return Ok(ExpressionRewrite::default());
    }
    let allocator = oxc_allocator::Allocator::default();
    let wrapped = format!("({expression});");
    let parsed = oxc_parser::Parser::new(&allocator, &wrapped, oxc_span::SourceType::mjs()).parse();
    if !parsed.diagnostics.is_empty() {
        return Err("reactive expression is not valid JavaScript".into());
    }
    let scoping = oxc_semantic::SemanticBuilder::new()
        .build(&parsed.program)
        .semantic
        .into_scoping();
    let mut visitor = ExpressionVisitor {
        scoping: &scoping,
        state_vars,
        rewrite: ExpressionRewrite::default(),
    };
    visitor.visit_program(&parsed.program);
    Ok(visitor.rewrite)
}

fn state_reference_replacement(reference: &StateReference) -> String {
    if reference.shorthand {
        format!("{0}: $.get({0})", reference.name)
    } else if reference.new_callee {
        format!("($.get({}))", reference.name)
    } else {
        format!("$.get({})", reference.name)
    }
}

#[cfg(test)]
fn rewrite_state_expression_with_empty_proxies(
    expression: &str,
    state_vars: &BTreeSet<String>,
) -> std::result::Result<String, String> {
    rewrite_state_expression(expression, state_vars, &BTreeSet::new())
}

fn rewrite_state_expression(
    expression: &str,
    state_vars: &BTreeSet<String>,
    proxied_states: &BTreeSet<String>,
) -> std::result::Result<String, String> {
    let analysis = analyze_state_expression(expression, state_vars)?;
    if analysis.unsupported_write {
        return Err("reactive assignments currently support simple identifier assignment operators; update expressions, destructuring, logical assignment, and member writes are not yet supported".into());
    }
    if analysis.references.is_empty() && analysis.assignments.is_empty() {
        return Ok(expression.to_string());
    }
    // The wrapper adds one byte before the user expression. Validate and normalize spans.
    let at = |span: usize| -> std::result::Result<usize, String> {
        span.checked_sub(1)
            .filter(|index| *index <= expression.len())
            .ok_or_else(|| "internal reactive expression span mismatch".to_string())
    };
    let mut assignments = Vec::new();
    for assignment in &analysis.assignments {
        assignments.push(AssignmentRewrite {
            start: at(assignment.start)?,
            end: at(assignment.end)?,
            left_start: at(assignment.left_start)?,
            right_start: at(assignment.right_start)?,
            right_end: at(assignment.right_end)?,
            name: assignment.name.clone(),
            operator: assignment.operator.clone(),
        });
    }
    let mut reads = Vec::new();
    for reference in &analysis.references {
        reads.push(StateReference {
            start: at(reference.start)?,
            end: at(reference.end)?,
            name: reference.name.clone(),
            write: reference.write,
            shorthand: reference.shorthand,
            new_callee: reference.new_callee,
        });
    }
    // Any write reference that is not the simple left-hand side of a supported
    // assignment is outside this subset.
    for reference in reads.iter().filter(|reference| reference.write) {
        if !assignments
            .iter()
            .any(|assignment| assignment.left_start == reference.start)
        {
            return Err(
                "reactive writes are currently limited to simple identifier assignments".into(),
            );
        }
    }
    let rewrite_reads_in = |text: &str, base: usize| -> String {
        let mut relevant = reads
            .iter()
            .filter(|reference| {
                !reference.write && reference.start >= base && reference.end <= base + text.len()
            })
            .collect::<Vec<_>>();
        relevant.sort_by_key(|reference| reference.start);
        let mut output = String::new();
        let mut cursor = 0;
        for reference in relevant {
            let start = reference.start - base;
            let end = reference.end - base;
            output.push_str(&text[cursor..start]);
            output.push_str(&state_reference_replacement(reference));
            cursor = end;
        }
        output.push_str(&text[cursor..]);
        output
    };
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    for assignment in &assignments {
        let right = expression
            .get(assignment.right_start..assignment.right_end)
            .ok_or_else(|| "internal reactive assignment span mismatch".to_string())?;
        let right = rewrite_reads_in(right, assignment.right_start);
        let value = if assignment.operator == "=" {
            right
        } else {
            let operator = assignment.operator.trim_end_matches('=');
            format!("$.get({}) {operator} ({right})", assignment.name)
        };
        edits.push((
            assignment.start,
            assignment.end,
            if proxied_states.contains(&assignment.name) {
                format!("$.set({}, {value}, true)", assignment.name)
            } else {
                format!("$.set({}, {value})", assignment.name)
            },
        ));
    }
    for reference in reads.iter().filter(|reference| !reference.write) {
        if assignments.iter().any(|assignment| {
            reference.start >= assignment.start && reference.end <= assignment.end
        }) {
            continue;
        }
        edits.push((
            reference.start,
            reference.end,
            state_reference_replacement(reference),
        ));
    }
    edits.sort_by_key(|(start, _, _)| *start);
    for pair in edits.windows(2) {
        if pair[0].1 > pair[1].0 {
            return Err("overlapping reactive expressions are not yet supported".into());
        }
    }
    let mut output = expression.to_string();
    for (start, end, replacement) in edits.into_iter().rev() {
        output.replace_range(start..end, &replacement);
    }
    Ok(output)
}

struct ScriptVisitor<'s, 'v> {
    scoping: &'s oxc_semantic::Scoping,
    state_vars: &'v BTreeSet<String>,
    state_symbols: &'v [oxc_syntax::symbol::SymbolId],
    rewrite: ExpressionRewrite,
}

impl ScriptVisitor<'_, '_> {
    fn resolved_state(&self, identifier: &oxc_ast::ast::IdentifierReference<'_>) -> bool {
        if !self.state_vars.contains(identifier.name.as_str()) {
            return false;
        }
        identifier
            .reference_id
            .get()
            .and_then(|id| self.scoping.get_reference(id).symbol_id())
            .is_some_and(|symbol| self.state_symbols.contains(&symbol))
    }
}

impl<'a> oxc_ast_visit::Visit<'a> for ScriptVisitor<'_, '_> {
    fn visit_identifier_reference(&mut self, identifier: &oxc_ast::ast::IdentifierReference<'a>) {
        if self.resolved_state(identifier) {
            let write = identifier
                .reference_id
                .get()
                .is_some_and(|id| self.scoping.get_reference(id).is_write());
            self.rewrite.references.push(StateReference {
                start: identifier.span.start as usize,
                end: identifier.span.end as usize,
                name: identifier.name.to_string(),
                write,
                shorthand: false,
                new_callee: false,
            });
        }
    }

    fn visit_new_expression(&mut self, expression: &oxc_ast::ast::NewExpression<'a>) {
        let mut walk_callee = true;
        if let oxc_ast::ast::Expression::Identifier(identifier) = &expression.callee {
            if self.resolved_state(identifier) {
                self.rewrite.references.push(StateReference {
                    start: identifier.span.start as usize,
                    end: identifier.span.end as usize,
                    name: identifier.name.to_string(),
                    write: false,
                    shorthand: false,
                    new_callee: true,
                });
                walk_callee = false;
            }
        }
        if walk_callee {
            self.visit_expression(&expression.callee);
        }
        for argument in expression.arguments.iter() {
            self.visit_argument(argument);
        }
    }

    fn visit_object_property(&mut self, property: &oxc_ast::ast::ObjectProperty<'a>) {
        if property.shorthand {
            if let oxc_ast::ast::Expression::Identifier(identifier) = &property.value {
                if self.resolved_state(identifier) {
                    self.rewrite.references.push(StateReference {
                        start: identifier.span.start as usize,
                        end: identifier.span.end as usize,
                        name: identifier.name.to_string(),
                        write: false,
                        shorthand: true,
                        new_callee: false,
                    });
                    return;
                }
            }
        }
        oxc_ast_visit::walk::walk_object_property(self, property);
    }

    fn visit_assignment_expression(&mut self, assignment: &oxc_ast::ast::AssignmentExpression<'a>) {
        if let oxc_ast::ast::AssignmentTarget::AssignmentTargetIdentifier(identifier) =
            &assignment.left
        {
            if self.resolved_state(identifier) {
                let operator = assignment.operator.as_str().to_string();
                if matches!(
                    operator.as_str(),
                    "=" | "+="
                        | "-="
                        | "*="
                        | "/="
                        | "%="
                        | "**="
                        | "<<="
                        | ">>="
                        | ">>>="
                        | "&="
                        | "|="
                        | "^="
                ) {
                    self.rewrite.assignments.push(AssignmentRewrite {
                        start: assignment.span.start as usize,
                        end: assignment.span.end as usize,
                        left_start: identifier.span.start as usize,
                        right_start: assignment.right.span().start as usize,
                        right_end: assignment.right.span().end as usize,
                        name: identifier.name.to_string(),
                        operator,
                    });
                } else {
                    self.rewrite.unsupported_write = true;
                }
            }
        }
        oxc_ast_visit::walk::walk_assignment_expression(self, assignment);
    }

    fn visit_update_expression(&mut self, update: &oxc_ast::ast::UpdateExpression<'a>) {
        if let oxc_ast::ast::SimpleAssignmentTarget::AssignmentTargetIdentifier(identifier) =
            &update.argument
        {
            if self.resolved_state(identifier) {
                self.rewrite.unsupported_write = true;
            }
        }
        oxc_ast_visit::walk::walk_update_expression(self, update);
    }
}

fn rewrite_script_state_references(
    script: &str,
    state_vars: &BTreeSet<String>,
    proxied_states: &BTreeSet<String>,
) -> std::result::Result<String, String> {
    if state_vars.is_empty() {
        return Ok(script.to_string());
    }
    let allocator = oxc_allocator::Allocator::default();
    let parsed = oxc_parser::Parser::new(&allocator, script, oxc_span::SourceType::mjs()).parse();
    if !parsed.diagnostics.is_empty() {
        return Err("component script is not valid JavaScript after TypeScript stripping".into());
    }
    let scoping = oxc_semantic::SemanticBuilder::new()
        .build(&parsed.program)
        .semantic
        .into_scoping();
    let state_symbols = scoping
        .symbol_ids()
        .filter(|symbol| {
            state_vars.contains(scoping.symbol_name(*symbol))
                && scoping.symbol_scope_id(*symbol) == scoping.root_scope_id()
        })
        .collect::<Vec<_>>();
    if state_symbols.len() != state_vars.len() {
        return Err(
            "state declarations must be unique top-level variables for Rust-native Svelte reactivity"
                .into(),
        );
    }
    let mut visitor = ScriptVisitor {
        scoping: &scoping,
        state_vars,
        state_symbols: &state_symbols,
        rewrite: ExpressionRewrite::default(),
    };
    visitor.visit_program(&parsed.program);
    let analysis = visitor.rewrite;
    if analysis.unsupported_write {
        return Err("reactive assignments currently support simple identifier assignment operators; update expressions, destructuring, logical assignment, and member writes are not yet supported".into());
    }
    if analysis.references.is_empty() && analysis.assignments.is_empty() {
        return Ok(script.to_string());
    }
    let reads = analysis.references;
    let assignments = analysis.assignments;
    for reference in reads.iter().filter(|reference| reference.write) {
        if !assignments
            .iter()
            .any(|assignment| assignment.left_start == reference.start)
        {
            return Err(
                "reactive writes are currently limited to simple identifier assignments".into(),
            );
        }
    }
    let rewrite_reads_in = |text: &str, base: usize| -> String {
        let mut relevant = reads
            .iter()
            .filter(|reference| {
                !reference.write && reference.start >= base && reference.end <= base + text.len()
            })
            .collect::<Vec<_>>();
        relevant.sort_by_key(|reference| reference.start);
        let mut output = String::new();
        let mut cursor = 0;
        for reference in relevant {
            let start = reference.start - base;
            let end = reference.end - base;
            output.push_str(&text[cursor..start]);
            output.push_str(&state_reference_replacement(reference));
            cursor = end;
        }
        output.push_str(&text[cursor..]);
        output
    };
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    for assignment in &assignments {
        let right = script
            .get(assignment.right_start..assignment.right_end)
            .ok_or_else(|| "internal reactive assignment span mismatch".to_string())?;
        let right = rewrite_reads_in(right, assignment.right_start);
        let value = if assignment.operator == "=" {
            right
        } else {
            let operator = assignment.operator.trim_end_matches('=');
            format!("$.get({}) {operator} ({right})", assignment.name)
        };
        edits.push((
            assignment.start,
            assignment.end,
            if proxied_states.contains(&assignment.name) {
                format!("$.set({}, {value}, true)", assignment.name)
            } else {
                format!("$.set({}, {value})", assignment.name)
            },
        ));
    }
    for reference in reads.iter().filter(|reference| !reference.write) {
        if assignments.iter().any(|assignment| {
            reference.start >= assignment.start && reference.end <= assignment.end
        }) {
            continue;
        }
        edits.push((
            reference.start,
            reference.end,
            state_reference_replacement(reference),
        ));
    }
    edits.sort_by_key(|(start, _, _)| *start);
    for pair in edits.windows(2) {
        if pair[0].1 > pair[1].0 {
            return Err("overlapping reactive expressions are not yet supported".into());
        }
    }
    let mut output = script.to_string();
    for (start, end, replacement) in edits.into_iter().rev() {
        output.replace_range(start..end, &replacement);
    }
    Ok(output)
}

fn render_ssr_fragment(
    fragment: &Fragment,
    state_vars: &BTreeSet<String>,
    scope_hash: &str,
    selectors: &[String],
    source: &str,
) -> std::result::Result<String, String> {
    let nodes = significant_nodes(fragment);
    let mut output = String::new();
    for template_node in nodes {
        match template_node {
            TemplateNode::Space => output.push(' '),
            TemplateNode::Node(Node::Text(text)) => output.push_str(&escape_template(&text.raw)),
            TemplateNode::Node(Node::Comment(comment)) => {
                output.push_str(&format!("<!--{}-->", escape_template(&comment.data)))
            }
            TemplateNode::Node(Node::ExpressionTag(tag)) => output.push_str(&format!(
                "${{$.escape({})}}",
                expression_source(source, &tag.expression)
            )),
            TemplateNode::Node(Node::RegularElement(element)) => output.push_str(
                &render_ssr_element(element, state_vars, scope_hash, selectors, source)?,
            ),
            TemplateNode::Node(Node::IfBlock(block)) => output.push_str(&render_ssr_if(
                block, state_vars, scope_hash, selectors, source,
            )?),
            TemplateNode::Node(node) => {
                return Err(format!(
                    "Svelte template construct `{}` is not yet supported",
                    node_name(node)
                ))
            }
        }
    }
    Ok(output)
}

fn render_ssr_if(
    block: &svelte_syntax::ast::modern::IfBlock,
    state_vars: &BTreeSet<String>,
    scope_hash: &str,
    selectors: &[String],
    source: &str,
) -> std::result::Result<String, String> {
    let test = expression_source(source, &block.test);
    let consequent =
        render_ssr_fragment(&block.consequent, state_vars, scope_hash, selectors, source)?;
    let alternate = if let Some(alternate) = block.alternate.as_deref() {
        match alternate {
            svelte_syntax::ast::modern::Alternate::Fragment(fragment) => {
                if let Some(nested) = nested_else_if(fragment) {
                    render_ssr_if(nested, state_vars, scope_hash, selectors, source)?
                } else {
                    render_ssr_fragment(fragment, state_vars, scope_hash, selectors, source)?
                }
            }
            svelte_syntax::ast::modern::Alternate::IfBlock(nested) => {
                render_ssr_if(nested, state_vars, scope_hash, selectors, source)?
            }
        }
    } else {
        String::new()
    };
    Ok(format!(
        "${{({test}) ? `<!--[-->{consequent}` : `<!--[!-->{alternate}`}}<!--]-->"
    ))
}

fn render_ssr_element(
    element: &RegularElement,
    _state_vars: &BTreeSet<String>,
    scope_hash: &str,
    selectors: &[String],
    source: &str,
) -> std::result::Result<String, String> {
    let mut output = String::new();
    output.push('<');
    output.push_str(&element.name);
    let mut class_value = None;
    let mut has_dynamic_class = false;
    for attribute in element.attributes.iter() {
        if let Attribute::Attribute(named) = attribute {
            if named.name.starts_with("on") {
                continue;
            }
            match &named.value {
                AttributeValueKind::Boolean(true) => {
                    output.push(' ');
                    output.push_str(&named.name);
                }
                AttributeValueKind::Values(values) => {
                    if values
                        .iter()
                        .any(|part| matches!(part, AttributeValue::ExpressionTag(_)))
                    {
                        validate_dynamic_attribute_target(&element.name, &named.name)?;
                        if &*named.name == "class" {
                            has_dynamic_class = true;
                        }
                        let expression = attribute_values_expression(
                            values,
                            _state_vars,
                            &BTreeSet::new(),
                            source,
                            false,
                        )?;
                        if &*named.name == "class" {
                            let hash =
                                if element_matches_dynamic_class_selectors(element, selectors) {
                                    format!(", '{}'", scope_hash)
                                } else {
                                    String::new()
                                };
                            output.push_str(&format!(
                                "${{$.attr_class($.clsx({}){})}}",
                                expression, hash
                            ));
                        } else if &*named.name == "style" {
                            output.push_str(&format!("${{$.attr_style({})}}", expression));
                        } else {
                            output.push_str(&format!(
                                "${{$.attr('{}', {}{})}}",
                                dynamic_attribute_output_name(&named.name),
                                expression,
                                if is_boolean_attribute(&named.name) {
                                    ", true"
                                } else {
                                    ""
                                }
                            ));
                        }
                    } else {
                        let mut value = String::new();
                        for part in values.iter() {
                            match part {
                                AttributeValue::Text(text) => value.push_str(&text.raw),
                                AttributeValue::ExpressionTag(_) => unreachable!(),
                            }
                        }
                        if &*named.name == "class" {
                            class_value = Some(value.clone());
                        }
                        output.push_str(&format!(
                            " {}=\"{}\"",
                            named.name,
                            escape_template(&escape_attr(&value))
                        ));
                    }
                }
                AttributeValueKind::ExpressionTag(tag) => {
                    validate_dynamic_attribute_target(&element.name, &named.name)?;
                    if &*named.name == "class" {
                        has_dynamic_class = true;
                        let hash = if element_matches_dynamic_class_selectors(element, selectors) {
                            format!(", '{}'", scope_hash)
                        } else {
                            String::new()
                        };
                        output.push_str(&format!(
                            "${{$.attr_class($.clsx({}){})}}",
                            expression_source(source, &tag.expression),
                            hash
                        ));
                    } else if &*named.name == "style" {
                        output.push_str(&format!(
                            "${{$.attr_style({})}}",
                            expression_source(source, &tag.expression)
                        ));
                    } else {
                        output.push_str(&format!(
                            "${{$.attr('{}', {}{})}}",
                            dynamic_attribute_output_name(&named.name),
                            expression_source(source, &tag.expression),
                            if is_boolean_attribute(&named.name) {
                                ", true"
                            } else {
                                ""
                            }
                        ));
                    }
                }
                AttributeValueKind::Boolean(false) => {}
            }
        } else if !matches!(attribute, Attribute::OnDirective(_)) {
            return Err("advanced attributes are not yet supported".into());
        }
    }
    let matches_scope = if element_has_dynamic_attribute(element, "id") {
        element_matches_dynamic_id_selectors(element, selectors, class_value.as_deref())
    } else {
        element_matches_simple_selectors(element, selectors, class_value.as_deref())
    };
    if !has_dynamic_class && matches_scope {
        if let Some(class_value) = class_value {
            let needle = format!(" class=\"{}\"", escape_template(&escape_attr(&class_value)));
            let replacement = format!(
                " class=\"{} {}\"",
                escape_template(&escape_attr(&class_value)),
                scope_hash
            );
            output = output.replacen(&needle, &replacement, 1);
        } else {
            output.push_str(&format!(" class=\"{scope_hash}\""));
        }
    }
    output.push('>');
    if !is_void(&element.name) {
        output.push_str(&render_ssr_fragment(
            &element.fragment,
            _state_vars,
            scope_hash,
            selectors,
            source,
        )?);
        output.push_str("</");
        output.push_str(&element.name);
        output.push('>');
    }
    Ok(output)
}

fn parse_simple_css_rules(css: &str) -> std::result::Result<Vec<(String, String)>, String> {
    let mut rules = Vec::new();
    let mut rest = css.trim();
    while !rest.is_empty() {
        let Some(open) = rest.find('{') else {
            if rest.trim().is_empty() {
                break;
            }
            return Err("malformed CSS: missing rule block".into());
        };
        let selector = rest[..open].trim().trim_start_matches('}').trim();
        if selector.is_empty() {
            return Err("empty CSS selector".into());
        }
        if selector.starts_with('@') {
            return Err("CSS at-rules are not yet supported".into());
        }
        for part in selector.split(',') {
            let part = part.trim();
            if part.is_empty()
                || part.contains(' ')
                || part.contains('>')
                || part.contains('+')
                || part.contains('~')
                || part.contains('[')
                || part.contains(':')
                || part.contains('&')
            {
                return Err(format!(
                    "complex CSS selector `{part}` is not yet supported"
                ));
            }
        }
        let Some(close) = rest[open..].find('}') else {
            return Err("malformed CSS: unclosed rule block".into());
        };
        let close = open + close;
        rules.push((
            selector.to_string(),
            rest[open + 1..close].trim().to_string(),
        ));
        rest = rest[close + 1..].trim();
    }
    Ok(rules)
}

fn scope_css_rules(rules: &[(String, String)], hash: &str) -> String {
    rules
        .iter()
        .map(|(selector, body)| {
            let scoped = selector
                .split(',')
                .map(|part| format!("{}.{hash}", part.trim()))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{scoped} {{ {body} }}\n")
        })
        .collect()
}

fn element_matches_simple_selectors(
    element: &RegularElement,
    selectors: &[String],
    class_value: Option<&str>,
) -> bool {
    let id_value = element.attributes.iter().find_map(|attribute| {
        if let Attribute::Attribute(named) = attribute {
            if &*named.name == "id" {
                return attribute_text(&named.value);
            }
        }
        None
    });
    selectors.iter().any(|selector| {
        simple_selector_matches(element, selector, class_value, id_value.as_deref())
    })
}

fn element_has_dynamic_attribute(element: &RegularElement, name: &str) -> bool {
    element.attributes.iter().any(|attribute| {
        matches!(attribute, Attribute::Attribute(named)
            if named.name.eq_ignore_ascii_case(name) && attribute_is_dynamic(&named.value))
    })
}

fn element_matches_dynamic_id_selectors(
    element: &RegularElement,
    selectors: &[String],
    class_value: Option<&str>,
) -> bool {
    selectors
        .iter()
        .any(|selector| simple_selector_matches_dynamic_id(element, selector, class_value))
}

fn simple_selector_matches_dynamic_id(
    element: &RegularElement,
    selector: &str,
    class_value: Option<&str>,
) -> bool {
    let mut rest = selector.trim();
    let type_end = rest
        .find(|char| char == '.' || char == '#')
        .unwrap_or(rest.len());
    let tag = &rest[..type_end];
    if !tag.is_empty() && tag != "*" && tag != &*element.name {
        return false;
    }
    rest = &rest[type_end..];
    while !rest.is_empty() {
        let class = rest.starts_with('.');
        let id = rest.starts_with('#');
        if !class && !id {
            return false;
        }
        rest = &rest[1..];
        let end = rest
            .find(|char| char == '.' || char == '#')
            .unwrap_or(rest.len());
        let name = &rest[..end];
        if name.is_empty() {
            return false;
        }
        if class {
            let classes = class_value
                .unwrap_or("")
                .split_whitespace()
                .collect::<Vec<_>>();
            if !classes.contains(&name) {
                return false;
            }
        }
        rest = &rest[end..];
    }
    true
}

fn element_matches_dynamic_class_selectors(element: &RegularElement, selectors: &[String]) -> bool {
    let id_value = element.attributes.iter().find_map(|attribute| {
        if let Attribute::Attribute(named) = attribute {
            if &*named.name == "id" {
                return attribute_text(&named.value);
            }
        }
        None
    });
    selectors.iter().any(|selector| {
        simple_selector_matches_dynamic_class(element, selector, id_value.as_deref())
    })
}

fn simple_selector_matches_dynamic_class(
    element: &RegularElement,
    selector: &str,
    _id_value: Option<&str>,
) -> bool {
    let mut rest = selector.trim();
    let type_end = rest
        .find(|char| char == '.' || char == '#')
        .unwrap_or(rest.len());
    let tag = &rest[..type_end];
    if !tag.is_empty() && tag != "*" && tag != &*element.name {
        return false;
    }
    rest = &rest[type_end..];
    while !rest.is_empty() {
        let class = rest.starts_with('.');
        let id = rest.starts_with('#');
        if !class && !id {
            return false;
        }
        rest = &rest[1..];
        let end = rest
            .find(|char| char == '.' || char == '#')
            .unwrap_or(rest.len());
        let name = &rest[..end];
        if name.is_empty() {
            return false;
        }
        rest = &rest[end..];
    }
    true
}

fn simple_selector_matches(
    element: &RegularElement,
    selector: &str,
    class_value: Option<&str>,
    id_value: Option<&str>,
) -> bool {
    let mut rest = selector.trim();
    let type_end = rest
        .find(|char| char == '.' || char == '#')
        .unwrap_or(rest.len());
    let tag = &rest[..type_end];
    if !tag.is_empty() && tag != "*" && tag != &*element.name {
        return false;
    }
    rest = &rest[type_end..];
    while !rest.is_empty() {
        let class = rest.starts_with('.');
        let id = rest.starts_with('#');
        if !class && !id {
            return false;
        }
        rest = &rest[1..];
        let end = rest
            .find(|char| char == '.' || char == '#')
            .unwrap_or(rest.len());
        let name = &rest[..end];
        if name.is_empty() {
            return false;
        }
        if class {
            let classes = class_value
                .unwrap_or("")
                .split_whitespace()
                .collect::<Vec<_>>();
            if !classes.contains(&name) {
                return false;
            }
        } else if id_value != Some(name) {
            return false;
        }
        rest = &rest[end..];
    }
    true
}

fn attribute_text(value: &AttributeValueKind) -> Option<String> {
    match value {
        AttributeValueKind::Values(values) => values
            .iter()
            .map(|value| match value {
                AttributeValue::Text(text) => text.raw.to_string(),
                AttributeValue::ExpressionTag(_) => String::new(),
            })
            .reduce(|a, b| a + &b),
        _ => None,
    }
}

fn is_void(name: &str) -> bool {
    matches!(
        name,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn escape_template(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('`', "\\`")
        .replace("${", "\\${")
}

fn escape_attr(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn indent(code: &str) -> String {
    code.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| format!("\t{line}\n"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler_host::CompileTarget;

    const APP: &str = r#"<script lang="ts">
let count: number = $state(0);
</script>
<h1>Hello Ferrite + Svelte</h1><button id="counter" onclick={() => count += 1}>count: {count}</button>
<style>button { padding: .5rem 1rem; color: rgb(128, 0, 0); }</style>
"#;

    fn request(target: CompileTarget, source: &str) -> CompileRequest {
        CompileRequest {
            framework: Framework::Svelte,
            filename: Path::new("/project/src/App.svelte").to_path_buf(),
            source: source.into(),
            target,
            development: false,
            module: false,
        }
    }

    #[test]
    fn compiles_scaffold_client_without_javascript_runtime() {
        let result =
            compile_svelte_core(Path::new("/project"), request(CompileTarget::Client, APP))
                .unwrap();
        assert!(
            result.code.contains("$.state($.proxy(0))"),
            "{}",
            result.code
        );
        assert!(
            result.code.contains("$.template_effect(() => $.set_text"),
            "{}",
            result.code
        );
        assert!(
            result.code.contains("`count: ${($.get(count)) ?? ''}`"),
            "{}",
            result.code
        );
        assert!(
            result
                .code
                .contains("addEventListener(\"click\", function (...$$args) { (() => $.set(count, $.get(count) + (1), true))?.apply(this, $$args); })"),
            "{}",
            result.code
        );
        assert!(result.code.contains("class=\"svelte-"), "{}", result.code);
        assert_eq!(result.css.len(), 1);
        assert!(
            result.css[0].code.starts_with("button.svelte-"),
            "{}",
            result.css[0].code
        );
        assert!(
            !result.code.contains("import.meta.hot.accept"),
            "{}",
            result.code
        );
    }

    #[test]
    fn compiles_scaffold_server_without_javascript_runtime() {
        let result =
            compile_svelte_core(Path::new("/project"), request(CompileTarget::Server, APP))
                .unwrap();
        assert!(
            result.code.contains("let count = (0);") || result.code.contains("let count = 0;"),
            "{}",
            result.code
        );
        assert!(
            result.code.contains("count: ${$.escape(count)}"),
            "{}",
            result.code
        );
        assert!(!result.code.contains("addEventListener"), "{}", result.code);
    }

    #[test]
    fn unsupported_constructs_fail_loudly() {
        for source in [
            "<script>export const x = 1;</script><p>{x}</p>",
            "{#each items as item}<p>{item}</p>{/each}",
        ] {
            let error = compile_svelte_core(
                Path::new("/project"),
                request(CompileTarget::Client, source),
            )
            .unwrap_err()
            .to_string();
            assert!(error.contains("not yet supported"), "{error}");
        }
    }

    #[test]
    fn complex_scoped_css_fails_loudly() {
        let source = "<button>x</button><style>div button { color: red; }</style>";
        let error = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Client, source),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("complex CSS selector"), "{error}");
    }

    #[test]
    fn generated_names_do_not_shadow_imported_utilities() {
        let source = "<script>import { fragment } from './util.js';</script><p>{fragment()}</p>";
        let result = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Client, source),
        )
        .unwrap();
        assert!(
            result.code.contains("var $$fragment = $$root()"),
            "{}",
            result.code
        );
        assert!(
            result.code.contains("${(fragment()) ?? ''}"),
            "{}",
            result.code
        );
        assert!(!result.code.contains("function App("), "{}", result.code);
    }

    #[test]
    fn component_script_imports_are_hoisted() {
        let source = "<script>import { format } from './util.js'; let count = $state(0);</script><p>{format(count)}</p>";
        let result = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Client, source),
        )
        .unwrap();
        let import_at = result
            .code
            .find("import { format } from './util.js';")
            .unwrap();
        let factory_at = result.code.find("var $$root").unwrap();
        assert!(import_at < factory_at, "{}", result.code);
        let function_at = result.code.find("export default function").unwrap();
        assert!(import_at < function_at, "{}", result.code);
        assert!(
            result.code.contains("format($.get(count))"),
            "{}",
            result.code
        );
    }

    #[test]
    fn new_state_constructor_reads_are_parenthesized() {
        let source = "<script>let Model = $state(null);</script><button onclick={() => new Model()}>x</button>";
        let result = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Client, source),
        )
        .unwrap();
        assert!(
            result.code.contains("new ($.get(Model))()"),
            "{}",
            result.code
        );
    }

    #[test]
    fn division_after_string_literals_is_not_scanned_as_regex() {
        let source = "<script>let half = $state(\"8\" / 2); // mitad</script><p>{half}</p>";
        let result = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Client, source),
        )
        .unwrap();
        assert!(
            result.code.contains("$.state($.proxy(\"8\" / 2))"),
            "{}",
            result.code
        );
    }

    #[test]
    fn unicode_identifiers_before_division_do_not_panic_scanner() {
        let source = "<script>let half = $state(caféTotal / 2);</script><p>{half}</p>";
        let result = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Client, source),
        )
        .unwrap();
        assert!(result.code.contains("caféTotal / 2"), "{}", result.code);
    }

    #[test]
    fn dynamic_attributes_compile_for_client_and_ssr() {
        let source = "<script>let id = $state('a');</script><button id={id} data-label=\"value {id}\">x</button>";
        let client = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Client, source),
        )
        .unwrap();
        assert!(
            client
                .code
                .contains("$.set_attribute(el_1, \"id\", $.get(id))"),
            "{}",
            client.code
        );
        assert!(
            client.code.contains("`value ${($.get(id)) ?? ''}`"),
            "{}",
            client.code
        );
        assert!(
            client.code.contains("<button>x</button>"),
            "{}",
            client.code
        );
        let server = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Server, source),
        )
        .unwrap();
        assert!(
            server.code.contains("${$.attr('id', id)}"),
            "{}",
            server.code
        );
        assert!(
            server
                .code
                .contains("${$.attr('data-label', `value ${$.stringify(id)}`)}"),
            "{}",
            server.code
        );

        let boolean_source =
            "<script>let disabled = $state(false);</script><button disabled={disabled}>x</button>";
        let boolean = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Client, boolean_source),
        )
        .unwrap();
        assert!(
            boolean.code.contains("el_1.disabled = $.get(disabled)"),
            "{}",
            boolean.code
        );
        let boolean_server = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Server, boolean_source),
        )
        .unwrap();
        assert!(
            boolean_server
                .code
                .contains("$.attr('disabled', disabled, true)"),
            "{}",
            boolean_server.code
        );
    }

    #[test]
    fn reassigned_proxy_state_uses_proxying_set() {
        let source = "<script>let obj = $state({ value: 0 }); function reset() { obj = { value: 2 } }</script><button onclick={reset}>{obj.value}</button>";
        let result = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Client, source),
        )
        .unwrap();
        assert!(
            result.code.contains("$.set(obj, { value: 2 }, true)"),
            "{}",
            result.code
        );
    }

    #[test]
    fn regex_after_comment_ending_in_quote_compiles() {
        let source = "<script>// comentario '
let pattern = $state(/[(]/);</script><p>{pattern.source}</p>";
        let result = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Client, source),
        )
        .unwrap();
        assert!(
            result.code.contains("$.state($.proxy(/[(]/))"),
            "{}",
            result.code
        );
    }

    #[test]
    fn regex_literals_in_state_initializers_compile() {
        let source =
            "<script>let pattern = $state(/[{(]+\\/text/);</script><p>{pattern.source}</p>";
        let result = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Client, source),
        )
        .unwrap();
        assert!(
            result.code.contains("$.state($.proxy(/[{(]+\\/text/))"),
            "{}",
            result.code
        );
    }

    #[test]
    fn object_state_is_proxied_for_property_mutation() {
        let source = "<script>let count = $state({ value: 0 });</script><button onclick={() => count.value += 1}>{count.value}</button>";
        let result = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Client, source),
        )
        .unwrap();
        assert!(
            result.code.contains("$.state($.proxy({ value: 0 }))"),
            "{}",
            result.code
        );
        assert!(
            result.code.contains("$.get(count).value += 1"),
            "{}",
            result.code
        );
        let array = compile_svelte_core(
            Path::new("/project"),
            request(
                CompileTarget::Client,
                "<script>let items = $state([1]);</script><p>{items.length}</p>",
            ),
        )
        .unwrap();
        assert!(
            array.code.contains("$.state($.proxy([1]))"),
            "{}",
            array.code
        );
        let calculated = compile_svelte_core(
            Path::new("/project"),
            request(
                CompileTarget::Client,
                "<script>let items = $state([1].slice());</script><p>{items.length}</p>",
            ),
        )
        .unwrap();
        assert!(
            calculated.code.contains("$.state($.proxy([1].slice()))"),
            "{}",
            calculated.code
        );
    }

    #[test]
    fn state_call_whitespace_and_empty_values_compile() {
        let spaced = compile_svelte_core(
            Path::new("/project"),
            request(
                CompileTarget::Client,
                "<script>let count = $state (0);</script><p>{count}</p>",
            ),
        )
        .unwrap();
        assert!(
            spaced.code.contains("$.state($.proxy(0))"),
            "{}",
            spaced.code
        );
        let empty = compile_svelte_core(
            Path::new("/project"),
            request(
                CompileTarget::Server,
                "<script>let count = $state();</script><p>{count}</p>",
            ),
        )
        .unwrap();
        assert!(
            empty.code.contains("let count = (void 0);"),
            "{}",
            empty.code
        );
    }

    #[test]
    fn shorthand_object_state_properties_remain_valid() {
        let source = "<script>let count = $state(0);</script><p>{JSON.stringify({ count })}</p>";
        let result = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Client, source),
        )
        .unwrap();
        assert!(
            result.code.contains("{ count: $.get(count) }"),
            "{}",
            result.code
        );
        assert!(!result.code.contains("{ $.get(count) }"), "{}", result.code);
    }

    #[test]
    fn event_handler_expressions_are_evaluated_when_events_fire() {
        let source =
            "<script>let handler = $state(null);</script><button onclick={handler?.a}>x</button>";
        let result = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Client, source),
        )
        .unwrap();
        assert!(
            result
                .code
                .contains("function (...$$args) { ($.get(handler)?.a)?.apply(this, $$args); }"),
            "{}",
            result.code
        );
    }

    #[test]
    fn dynamic_siblings_are_anchored_to_prior_sibling_for_hydration() {
        let source = "<script>let a = $state(0); let b = $state(0);</script><div><button onclick={() => a += 1}>{a}</button><button onclick={() => b += 1}>{b}</button></div>";
        let result = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Client, source),
        )
        .unwrap();
        assert!(
            result.code.contains("var el_2 = $.child(el_1);"),
            "{}",
            result.code
        );
        assert!(
            result.code.contains("var el_4 = $.sibling(el_2);"),
            "{}",
            result.code
        );
        assert!(
            !result
                .code
                .contains("var el_4 = $.sibling($.child(el_1), 1)"),
            "{}",
            result.code
        );
    }

    #[test]
    fn user_root_binding_does_not_collide_with_template_factory() {
        let source = "<script>const root = 'Inicio';</script><h1>{root}</h1>";
        let result = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Client, source),
        )
        .unwrap();
        assert!(
            result.code.contains("var $$root = $.from_html"),
            "{}",
            result.code
        );
        assert!(
            result.code.contains("var $$fragment = $$root()"),
            "{}",
            result.code
        );
    }

    #[test]
    fn collapses_inter_element_whitespace_for_hydration_positions() {
        let source = "<script>let count = $state(0);</script>\n\n<div>\n  <h1>Hello</h1>\n  <button onclick={() => count += 1}>count: {count}</button>\n</div>\n";
        let result = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Client, source),
        )
        .unwrap();
        assert!(
            result.code.contains("<div><h1>Hello</h1> <button"),
            "{}",
            result.code
        );
        assert!(
            result.code.contains("$.sibling($.child(el_1), 2)"),
            "{}",
            result.code
        );
    }

    #[test]
    fn reactive_rewrite_uses_javascript_semantics() {
        let states = BTreeSet::from(["count".to_string()]);
        assert_eq!(
            rewrite_state_expression_with_empty_proxies("count + 1", &states).unwrap(),
            "$.get(count) + 1"
        );
        assert_eq!(
            rewrite_state_expression_with_empty_proxies("obj.count + 'count'", &states).unwrap(),
            "obj.count + 'count'"
        );
        assert_eq!(
            rewrite_state_expression_with_empty_proxies("({ count: count })", &states).unwrap(),
            "({ count: $.get(count) })"
        );
        assert_eq!(
            rewrite_state_expression_with_empty_proxies("(count) => count + 1", &states).unwrap(),
            "(count) => count + 1"
        );
        assert_eq!(
            rewrite_state_expression_with_empty_proxies("`count: ${count}`", &states).unwrap(),
            "`count: ${$.get(count)}`"
        );
        assert_eq!(
            rewrite_state_expression_with_empty_proxies("() => count += 1", &states).unwrap(),
            "() => $.set(count, $.get(count) + (1))"
        );
        assert!(rewrite_state_expression_with_empty_proxies("() => count++", &states).is_err());
        assert_eq!(
            rewrite_state_expression_with_empty_proxies("() => count.value = 1", &states).unwrap(),
            "() => $.get(count).value = 1"
        );
    }

    #[test]
    fn legacy_event_directive_compiles() {
        let source = "<script>let count = $state(0);</script><button on:click={() => count += 1}>{count}</button>";
        let result = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Client, source),
        )
        .unwrap();
        assert!(
            result
                .code
                .contains("addEventListener(\"click\", function (...$$args) { (() => $.set(count"),
            "{}",
            result.code
        );
    }

    #[test]
    fn script_state_access_and_mutation_are_rewritten() {
        let source = "<script>let count = $state(0); function inc() { count += 1 } function read() { return count * 2 } function shadow(count) { return count + 1 }</script><button onclick={inc}>{count}</button>";
        let result = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Client, source),
        )
        .unwrap();
        assert!(
            result
                .code
                .contains("$.set(count, $.get(count) + (1), true)"),
            "{}",
            result.code
        );
        assert!(
            result.code.contains("return $.get(count) * 2"),
            "{}",
            result.code
        );
        assert!(
            result
                .code
                .contains("function shadow(count) { return count + 1 }"),
            "{}",
            result.code
        );
    }

    #[test]
    fn trailing_static_sibling_after_dynamic_child_fails_loudly() {
        let source = "<script>let count = $state(0);</script><div><button>{count}</button><span>static</span></div>";
        let error = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Client, source),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("trailing static siblings"), "{error}");
    }

    #[test]
    fn simple_compound_selector_matches_correct_element() {
        let source = "<main><button id=\"counter\" class=\"primary\">x</button></main><style>button.primary { color: red; } h1 { color: blue; } * { box-sizing: border-box; }</style>";
        let result = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Client, source),
        )
        .unwrap();
        assert!(
            result.code.contains("class=\"primary svelte-"),
            "{}",
            result.code
        );
        assert!(
            result.code.contains("<main class=\"svelte-"),
            "{}",
            result.code
        );
        assert!(
            result.css[0].code.contains("button.primary.svelte-"),
            "{}",
            result.css[0].code
        );
        assert!(
            result.css[0].code.contains("h1.svelte-"),
            "{}",
            result.css[0].code
        );
    }
    #[test]
    fn dynamic_class_uses_scoped_class_runtime() {
        let source = "<script>let cls = $state('active');</script><button class={cls}>x</button><style>button.active { color: red; }</style>";
        let client = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Client, source),
        )
        .unwrap();
        assert!(
            client.code.contains(
                "$.set_class(el_1, el_1 instanceof SVGElement ? 0 : 1, $.clsx($.get(cls))"
            ),
            "{}",
            client.code
        );
        assert!(client.code.contains(", 'svelte-"), "{}", client.code);
        let server = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Server, source),
        )
        .unwrap();
        assert!(
            server.code.contains("$.attr_class($.clsx(cls), 'svelte-"),
            "{}",
            server.code
        );
        assert!(!server.code.contains(" class=\"svelte-"), "{}", server.code);
    }
    #[test]
    fn dynamic_form_attributes_use_form_runtime_or_fail_explicitly() {
        let input = compile_svelte_core(
            Path::new("/project"),
            request(
                CompileTarget::Client,
                "<script>let value = $state('x'); let checked = $state(false);</script><input value={value} checked={checked}>",
            ),
        )
        .unwrap();
        assert!(
            input.code.contains("$.remove_input_defaults"),
            "{}",
            input.code
        );
        assert!(input.code.contains("$.set_value"), "{}", input.code);
        assert!(input.code.contains("$.set_checked"), "{}", input.code);
        let option = compile_svelte_core(
            Path::new("/project"),
            request(
                CompileTarget::Client,
                "<script>let selected = $state(true);</script><option selected={selected}>x</option>",
            ),
        )
        .unwrap();
        assert!(option.code.contains("$.set_selected"), "{}", option.code);
        for source in [
            "<script>let value = $state('x');</script><textarea value={value}></textarea>",
            "<script>let value = $state('x');</script><select value={value}></select>",
        ] {
            let error = compile_svelte_core(
                Path::new("/project"),
                request(CompileTarget::Client, source),
            )
            .unwrap_err()
            .to_string();
            assert!(
                error.contains("not yet supported") || error.contains("only supported"),
                "{error}"
            );
        }
    }
    #[test]
    fn dynamic_xlink_and_boolean_case_are_normalized() {
        let xlink = compile_svelte_core(
            Path::new("/project"),
            request(
                CompileTarget::Client,
                "<script>let icon = $state('#a');</script><svg><use xlink:href={icon}/></svg>",
            ),
        )
        .unwrap();
        assert!(
            xlink.code.contains("$.set_xlink_attribute"),
            "{}",
            xlink.code
        );
        let uppercase = compile_svelte_core(
            Path::new("/project"),
            request(
                CompileTarget::Client,
                "<script>let off = $state(false);</script><button DISABLED={off}>x</button>",
            ),
        )
        .unwrap();
        assert!(
            uppercase.code.contains(".disabled = $.get(off)"),
            "{}",
            uppercase.code
        );
        let uppercase_server = compile_svelte_core(
            Path::new("/project"),
            request(
                CompileTarget::Server,
                "<script>let off = $state(false);</script><button DISABLED={off}>x</button>",
            ),
        )
        .unwrap();
        assert!(
            uppercase_server
                .code
                .contains("$.attr('disabled', off, true)"),
            "{}",
            uppercase_server.code
        );
    }
    #[test]
    fn mixed_dynamic_attributes_decode_entities_and_empty_nullish_parts() {
        let source = "<script>let part = $state(null);</script><a href=\"x{part}&amp;y\">x</a>";
        let client = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Client, source),
        )
        .unwrap();
        assert!(
            client.code.contains("`x${($.get(part)) ?? ''}&y`"),
            "{}",
            client.code
        );
        let server = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Server, source),
        )
        .unwrap();
        assert!(
            server.code.contains("`x${$.stringify(part)}&y`"),
            "{}",
            server.code
        );
    }
    #[test]
    fn dynamic_id_keeps_scoped_css_class() {
        let source = "<script>let id = $state('closed');</script><div id={id}>x</div><style>#closed { display: none; }</style>";
        let client = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Client, source),
        )
        .unwrap();
        assert!(
            client.code.contains("<div class=\"svelte-"),
            "{}",
            client.code
        );
        let server = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Server, source),
        )
        .unwrap();
        assert!(server.code.contains(" class=\"svelte-"), "{}", server.code);
    }
    #[test]
    fn dynamic_svg_class_uses_namespace_aware_class_mode() {
        let result = compile_svelte_core(
            Path::new("/project"),
            request(
                CompileTarget::Client,
                "<script>let cls = $state('on');</script><svg><circle class={cls}/></svg>",
            ),
        )
        .unwrap();
        assert!(
            result.code.contains("instanceof SVGElement ? 0 : 1"),
            "{}",
            result.code
        );
    }
    #[test]
    fn dynamic_button_value_compiles() {
        let result = compile_svelte_core(
            Path::new("/project"),
            request(
                CompileTarget::Client,
                "<script>let action = $state('save');</script><button value={action}>x</button>",
            ),
        )
        .unwrap();
        assert!(result.code.contains("$.set_value"), "{}", result.code);
        assert!(
            !result.code.contains("remove_input_defaults"),
            "{}",
            result.code
        );
    }
    #[test]
    fn dynamic_style_uses_style_runtime() {
        let source = "<script>let style = $state('color: red');</script><p style={style}>x</p>";
        let client = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Client, source),
        )
        .unwrap();
        assert!(client.code.contains("$.set_style"), "{}", client.code);
        let server = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Server, source),
        )
        .unwrap();
        assert!(
            server.code.contains("$.attr_style(style)"),
            "{}",
            server.code
        );
    }
    #[test]
    fn module_scripts_are_emitted_outside_component() {
        let source = "<script module>export const answer = 42;</script><script>let count = $state(answer);</script><p>{count}</p>";
        let client = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Client, source),
        )
        .unwrap();
        let export_pos = client.code.find("export const answer").unwrap();
        let component_pos = client.code.find("export default function").unwrap();
        assert!(export_pos < component_pos, "{}", client.code);
        let server = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Server, source),
        )
        .unwrap();
        assert!(
            server.code.contains("export const answer = 42"),
            "{}",
            server.code
        );
    }
    #[test]
    fn derived_state_is_reactive_and_readonly() {
        let source = "<script>let count = $state(1); let double = $derived(count * 2); function inc() { count += 1 }</script><button onclick={inc}>{double}</button>";
        let client = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Client, source),
        )
        .unwrap();
        assert!(
            client.code.contains("$.derived(() => ($.get(count) * 2))"),
            "{}",
            client.code
        );
        assert!(client.code.contains("$.get(double)"), "{}", client.code);
        let server = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Server, source),
        )
        .unwrap();
        assert!(
            server.code.contains("let double = (count * 2)"),
            "{}",
            server.code
        );
        let error = compile_svelte_core(
            Path::new("/project"),
            request(
                CompileTarget::Client,
                "<script>let x = $derived(1); function bad() { x = 2 }</script><p>{x}</p>",
            ),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("read-only"), "{error}");
    }
    #[test]
    fn derived_objects_and_trailing_commas_compile() {
        let source = "<script>let obj = $derived({ value: 1 },);</script><p>{obj.value}</p>";
        let client = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Client, source),
        )
        .unwrap();
        assert!(
            client.code.contains("$.derived(() => ({ value: 1 }))"),
            "{}",
            client.code
        );
        let server = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Server, source),
        )
        .unwrap();
        assert!(
            server.code.contains("let obj = ({ value: 1 })"),
            "{}",
            server.code
        );
    }
    #[test]
    fn module_script_rune_mentions_in_strings_do_not_fail() {
        let source =
            "<script module>export const text = '$state is not used';</script><p>{text}</p>";
        let result = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Client, source),
        );
        assert!(
            result.is_ok(),
            "{}",
            result.err().map(|e| e.to_string()).unwrap_or_default()
        );
    }
    #[test]
    fn module_script_indirect_runes_fail_loudly() {
        for rune in ["$state.raw(1)", "($state)(1)"] {
            let source = format!("<script module>const x = {rune};</script><p>x</p>");
            let error = compile_svelte_core(
                Path::new("/project"),
                request(CompileTarget::Client, &source),
            )
            .unwrap_err()
            .to_string();
            assert!(error.contains("module scripts"), "{error}");
        }
    }
    #[test]
    fn if_blocks_compile_client_and_ssr() {
        let source = "<script>let show = $state(true); function toggle() { show = !show }</script><button onclick={toggle}>t</button>{#if show}<p>yes</p>{:else}<p>no</p>{/if}";
        let client = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Client, source),
        )
        .unwrap();
        assert!(client.code.contains("$.if("), "{}", client.code);
        assert!(client.code.contains("_consequent ="), "{}", client.code);
        assert!(client.code.contains("_alternate ="), "{}", client.code);
        let nested = compile_svelte_core(
            Path::new("/project"),
            request(
                CompileTarget::Client,
                "<script>let show = $state(true);</script><div>{#if show}<p>yes</p>{/if}</div>",
            ),
        )
        .unwrap();
        assert!(nested.code.contains("$.child(el_"), "{}", nested.code);
        let server = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Server, source),
        )
        .unwrap();
        assert!(server.code.contains("<!--[-->"), "{}", server.code);
        assert!(server.code.contains("<!--[!-->"), "{}", server.code);
    }

    #[test]
    fn else_if_blocks_compile_nested_client_and_ssr_branches() {
        let source = "<script>let count = $state(0);</script>{#if count > 0}<p>positive</p>{:else if count === 0}<p>zero {count}</p>{:else}<p>negative</p>{/if}";
        let client = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Client, source),
        )
        .unwrap();
        assert!(client.code.contains("$.comment()"), "{}", client.code);
        assert!(client.code.contains("}, true);"), "{}", client.code);
        assert!(
            client.code.contains("zero ${($.get(count)) ?? ''}"),
            "{}",
            client.code
        );
        let server = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Server, source),
        )
        .unwrap();
        assert!(server.code.contains("count === 0"), "{}", server.code);
        assert!(
            server.code.matches("<!--[-->").count() >= 2,
            "{}",
            server.code
        );
    }
    #[test]
    fn sequential_if_blocks_do_not_share_branch_bindings() {
        let source = "<script>let value = $state(0);</script>{#if value === 0}<p>zero</p>{/if}{#if value > 0}<p>positive</p>{/if}";
        let client = compile_svelte_core(
            Path::new("/project"),
            request(CompileTarget::Client, source),
        )
        .unwrap();
        let first = client.code.find("_consequent =").unwrap();
        let second = client.code.rfind("_consequent =").unwrap();
        assert_ne!(first, second, "{}", client.code);
    }
}
