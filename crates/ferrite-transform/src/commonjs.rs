//! AST-based CommonJS analysis and lazy ESM factories.
//!
//! Named exports are snapshots of statically discoverable properties. Factories
//! are separate from ESM facades so importing a dependency does not execute its
//! CommonJS body before the corresponding require call.

use ferrite_core::{FerriteError, ModuleId, Result};
use oxc_allocator::Allocator;
use oxc_ast::ast::*;
use oxc_ast_visit::{walk, Visit};
use oxc_parser::Parser;
use oxc_semantic::{Scoping, SemanticBuilder};
use oxc_span::SourceType;
use oxc_syntax::scope::ScopeFlags;
use std::collections::{BTreeMap, BTreeSet};

pub const CJS_FACTORY_QUERY: &str = "ferrite-cjs-factory";
pub const CJS_REQUIRE_EXPORT: &str = "__ferrite_cjs_require__";

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct CommonJsAnalysis {
    pub is_commonjs: bool,
    pub requires: BTreeSet<String>,
    /// Literal requires lexically inside a `try` block with a `catch` handler.
    /// Resolution failures for these are emitted as runtime require errors so
    /// user catch blocks can provide the same fallback behavior as Node.
    pub caught_requires: BTreeSet<String>,
    /// Literal `require.resolve` specifiers. These are resolved without
    /// executing or bundling the target as a dependency.
    pub resolve_requires: BTreeSet<String>,
    pub caught_resolve_requires: BTreeSet<String>,
    pub named_exports: BTreeSet<String>,
    pub reexports: BTreeSet<String>,
    /// Unsupported global require references, with source byte locations.
    pub unsupported: Vec<(usize, String)>,
}

pub fn analyze_commonjs(id: &str, code: &str) -> Result<CommonJsAnalysis> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, code, SourceType::mjs()).parse();
    if parsed.fatal_error || !parsed.diagnostics.is_empty() {
        return Err(FerriteError::Parse {
            id: id.into(),
            message: "CommonJS analysis requires valid lowered JavaScript".into(),
            frame: None,
        });
    }
    let scoping = SemanticBuilder::new()
        .build(&parsed.program)
        .semantic
        .into_scoping();
    let mut visitor = Analyzer {
        scoping: &scoping,
        analysis: CommonJsAnalysis::default(),
        allowed_require: BTreeSet::new(),
        require_refs: Vec::new(),
        protected_try_depth: 0,
    };
    visitor.visit_program(&parsed.program);
    for span in visitor.require_refs {
        if !visitor.allowed_require.contains(&span) {
            visitor.analysis.unsupported.push((
                span,
                "aliased or indirect require; use a literal require('package') or an ESM import"
                    .into(),
            ));
        }
    }
    for specifier in visitor.analysis.requires.clone() {
        visitor.analysis.caught_requires.remove(&specifier);
    }
    for specifier in visitor.analysis.resolve_requires.clone() {
        visitor.analysis.caught_resolve_requires.remove(&specifier);
    }
    visitor.analysis.named_exports.remove("default");
    visitor.analysis.named_exports.remove(CJS_REQUIRE_EXPORT);
    Ok(visitor.analysis)
}

struct Analyzer<'s> {
    scoping: &'s Scoping,
    analysis: CommonJsAnalysis,
    allowed_require: BTreeSet<usize>,
    require_refs: Vec<usize>,
    protected_try_depth: usize,
}
impl Analyzer<'_> {
    fn global(&self, expr: &Expression<'_>, name: &str) -> bool {
        match expr.without_parentheses() {
            Expression::Identifier(identifier) if identifier.name == name => {
                self.global_id(identifier)
            }
            _ => false,
        }
    }
    fn global_id(&self, identifier: &IdentifierReference<'_>) -> bool {
        identifier
            .reference_id
            .get()
            .is_some_and(|id| self.scoping.get_reference(id).symbol_id().is_none())
    }
    fn exports(&self, expr: &Expression<'_>) -> bool {
        self.global(expr, "exports")
            || expr.as_member_expression().is_some_and(|member| {
                self.global(member.object(), "module")
                    && member
                        .static_property_name()
                        .is_some_and(|name| name == "exports")
            })
    }
    fn record_require(&mut self, specifier: &str) {
        if self.protected_try_depth > 0 {
            self.analysis.caught_requires.insert(specifier.into());
        } else {
            self.analysis.requires.insert(specifier.into());
        }
    }

    fn record_resolve_require(&mut self, specifier: &str) {
        if self.protected_try_depth > 0 {
            self.analysis
                .caught_resolve_requires
                .insert(specifier.into());
        } else {
            self.analysis.resolve_requires.insert(specifier.into());
        }
    }

    fn require_resolve_callee(&self, expr: &Expression<'_>) -> bool {
        let Some(member) = expr.get_member_expr() else {
            return false;
        };
        if !member
            .static_property_name()
            .is_some_and(|name| name == "resolve")
        {
            return false;
        }
        if self.global(member.object(), "require") {
            return true;
        }
        member.object().get_member_expr().is_some_and(|inner| {
            self.global(inner.object(), "module")
                && inner
                    .static_property_name()
                    .is_some_and(|name| name == "require")
        })
    }

    fn require_specifier(&self, expr: &Expression<'_>) -> Option<String> {
        let call = match expr.without_parentheses() {
            Expression::CallExpression(call) => call,
            Expression::ChainExpression(chain) => match &chain.expression {
                ChainElement::CallExpression(call) => call,
                _ => return None,
            },
            _ => return None,
        };
        let direct = self.global(&call.callee, "require");
        let module_require = call.callee.get_member_expr().is_some_and(|member| {
            self.global(member.object(), "module")
                && member
                    .static_property_name()
                    .is_some_and(|name| name == "require")
        });
        if !(direct || module_require) || call.arguments.len() != 1 {
            return None;
        }
        match &call.arguments[0] {
            Argument::StringLiteral(value) => Some(value.value.to_string()),
            _ => None,
        }
    }
    fn names_from_value(&mut self, expr: &Expression<'_>) {
        if let Expression::ObjectExpression(object) = expr.without_parentheses() {
            for property in &object.properties {
                if let ObjectPropertyKind::ObjectProperty(property) = property {
                    if !property.computed || matches!(property.key, PropertyKey::StringLiteral(_)) {
                        if let Some(name) = property.key.static_name() {
                            self.analysis.named_exports.insert(name.into_owned());
                        }
                    }
                }
            }
        }
        if let Some(specifier) = self.require_specifier(expr) {
            self.analysis.reexports.insert(specifier);
        }
    }
}
impl<'a> Visit<'a> for Analyzer<'_> {
    fn visit_identifier_reference(&mut self, identifier: &IdentifierReference<'a>) {
        if self.global_id(identifier) {
            match identifier.name.as_str() {
                "module" | "exports" => self.analysis.is_commonjs = true,
                "require" => {
                    self.analysis.is_commonjs = true;
                    self.require_refs.push(identifier.span.start as usize);
                }
                _ => (),
            }
        }
    }
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if self.global(&call.callee, "require") {
            if let Expression::Identifier(identifier) = call.callee.without_parentheses() {
                self.allowed_require.insert(identifier.span.start as usize);
            }
            if call.arguments.len() != 1 {
                self.analysis.unsupported.push((
                    call.span.start as usize,
                    "require needs exactly one static string argument".into(),
                ));
            } else if let Argument::StringLiteral(specifier) = &call.arguments[0] {
                if specifier.value.ends_with(".node") && self.protected_try_depth == 0 {
                    self.analysis.unsupported.push((call.span.start as usize, "native .node addons are unavailable in the browser/embedded module pipeline; use an explicitly configured Node runtime".into()));
                }
                self.record_require(&specifier.value);
            } else {
                self.analysis.unsupported.push((call.span.start as usize, "dynamic require is unavailable; use a literal require('package') or an ESM import".into()));
            }
        }
        if self.require_resolve_callee(&call.callee) {
            if let Some(member) = call.callee.get_member_expr() {
                if let Expression::Identifier(identifier) = member.object().without_parentheses() {
                    if identifier.name == "require" {
                        self.allowed_require.insert(identifier.span.start as usize);
                    }
                }
            }
            if call.arguments.len() != 1 {
                self.analysis.unsupported.push((
                    call.span.start as usize,
                    "require.resolve needs exactly one static string argument".into(),
                ));
            } else if let Argument::StringLiteral(specifier) = &call.arguments[0] {
                self.record_resolve_require(&specifier.value);
            } else {
                self.analysis.unsupported.push((call.span.start as usize, "dynamic require.resolve is unavailable; use a literal require.resolve('package')".into()));
            }
        }
        if call.callee.get_member_expr().is_some_and(|member| {
            self.global(member.object(), "module")
                && member
                    .static_property_name()
                    .is_some_and(|name| name == "require")
        }) {
            if call.arguments.len() != 1 {
                self.analysis.unsupported.push((
                    call.span.start as usize,
                    "module.require needs exactly one static string argument".into(),
                ));
            } else if let Argument::StringLiteral(specifier) = &call.arguments[0] {
                if specifier.value.ends_with(".node") && self.protected_try_depth == 0 {
                    self.analysis.unsupported.push((call.span.start as usize, "native .node addons are unavailable in the browser/embedded module pipeline; use an explicitly configured Node runtime".into()));
                }
                self.record_require(&specifier.value);
            } else {
                self.analysis.unsupported.push((call.span.start as usize, "dynamic module.require is unavailable; use a literal module.require('package') or an ESM import".into()));
            }
        }
        if call
            .callee
            .is_specific_member_access("Object", "defineProperty")
            && call
                .callee
                .get_member_expr()
                .is_some_and(|member| self.global(member.object(), "Object"))
        {
            if let (Some(object), Some(Argument::StringLiteral(name))) = (
                call.arguments.first().and_then(Argument::as_expression),
                call.arguments.get(1),
            ) {
                if self.exports(object) {
                    self.analysis.named_exports.insert(name.value.to_string());
                }
            }
        }
        if call.callee.is_specific_member_access("Object", "assign")
            && call
                .callee
                .get_member_expr()
                .is_some_and(|member| self.global(member.object(), "Object"))
            && call
                .arguments
                .first()
                .and_then(Argument::as_expression)
                .is_some_and(|object| self.exports(object))
        {
            for value in call
                .arguments
                .iter()
                .skip(1)
                .filter_map(Argument::as_expression)
            {
                self.names_from_value(value);
            }
        }
        walk::walk_call_expression(self, call);
    }
    fn visit_assignment_expression(&mut self, assignment: &AssignmentExpression<'a>) {
        if let Some(member) = assignment.left.as_member_expression() {
            if self.exports(member.object()) {
                if let Some(name) = member.static_property_name() {
                    self.analysis.named_exports.insert(name.to_string());
                }
            } else if self.global(member.object(), "module")
                && member
                    .static_property_name()
                    .is_some_and(|name| name == "exports")
            {
                self.names_from_value(&assignment.right);
            }
        }
        walk::walk_assignment_expression(self, assignment);
    }
    fn visit_member_expression(&mut self, member: &MemberExpression<'a>) {
        if member
            .static_property_name()
            .is_some_and(|name| name == "cache")
            && self.global(member.object(), "require")
        {
            if let Expression::Identifier(identifier) = member.object().without_parentheses() {
                self.allowed_require.insert(identifier.span.start as usize);
            }
        }
        walk::walk_member_expression(self, member);
    }

    fn visit_try_statement(&mut self, statement: &TryStatement<'a>) {
        if statement.handler.is_some() {
            self.protected_try_depth += 1;
        }
        self.visit_block_statement(&statement.block);
        if statement.handler.is_some() {
            self.protected_try_depth -= 1;
        }
        if let Some(handler) = &statement.handler {
            self.visit_catch_clause(handler);
        }
        if let Some(finalizer) = &statement.finalizer {
            self.visit_block_statement(finalizer);
        }
    }

    fn visit_unary_expression(&mut self, expr: &UnaryExpression<'a>) {
        if expr.operator == oxc_syntax::operator::UnaryOperator::Typeof
            && self.global(&expr.argument, "require")
        {
            if let Expression::Identifier(identifier) = expr.argument.without_parentheses() {
                self.allowed_require.insert(identifier.span.start as usize);
            }
        }
        walk::walk_unary_expression(self, expr);
    }
}

pub fn validate_commonjs(id: &str, code: &str, analysis: &CommonJsAnalysis) -> Result<()> {
    if let Some((offset, reason)) = analysis.unsupported.first() {
        return Err(FerriteError::Transform {
            id: id.into(),
            message: format!("{reason}\n{}", ferrite_core::code_frame(code, *offset, 2)),
        });
    }
    Ok(())
}

pub fn commonjs_factory_id(id: &str) -> String {
    ModuleId::new(id).with_query_flag(CJS_FACTORY_QUERY).0
}

struct AwaitFinder {
    found: bool,
    function_depth: usize,
}

impl<'a> Visit<'a> for AwaitFinder {
    fn visit_function(&mut self, function: &Function<'a>, flags: ScopeFlags) {
        self.function_depth += 1;
        walk::walk_function(self, function, flags);
        self.function_depth -= 1;
    }

    fn visit_arrow_function_expression(&mut self, function: &ArrowFunctionExpression<'a>) {
        self.function_depth += 1;
        walk::walk_arrow_function_expression(self, function);
        self.function_depth -= 1;
    }

    fn visit_await_expression(&mut self, expression: &AwaitExpression<'a>) {
        if self.function_depth == 0 {
            self.found = true;
        }
        walk::walk_await_expression(self, expression);
    }
}

fn logical_commonjs_id(id: &str) -> String {
    let module_id = ModuleId::new(id);
    module_id
        .without_query_flag(CJS_FACTORY_QUERY)
        .unwrap_or(module_id)
        .0
}

/// Wrap the original body without touching comments, strings or scoped calls.
/// `dependencies` maps literal require strings to factory URLs.
pub fn commonjs_factory(
    id: &str,
    code: &str,
    dependencies: &BTreeMap<String, String>,
    resolutions: &BTreeMap<String, String>,
    resolution_errors: &BTreeMap<String, (String, String)>,
    sourcemap: bool,
) -> Result<(String, Option<String>)> {
    let mut prefix = String::new();
    let mut cases = String::new();
    let mut resolve_cases = String::new();
    let mut resolution_error_cases = String::new();
    for (index, (specifier, target)) in dependencies.iter().enumerate() {
        let specifier = serde_json::to_string(specifier)?;
        let target = serde_json::to_string(target)?;
        prefix.push_str(&format!(
            "import * as __ferrite_dep{index} from {target};\n"
        ));
        cases.push_str(&format!(
            "case {specifier}: return __ferrite_dep{index}.{CJS_REQUIRE_EXPORT}();\n"
        ));
    }
    for (specifier, target) in resolutions {
        let specifier = serde_json::to_string(specifier)?;
        let target = serde_json::to_string(target)?;
        resolve_cases.push_str(&format!("case {specifier}: return {target};\n"));
    }
    for (specifier, (code, message)) in resolution_errors {
        let specifier = serde_json::to_string(specifier)?;
        let code = serde_json::to_string(code)?;
        let message = serde_json::to_string(message)?;
        resolution_error_cases.push_str(&format!(
            "case {specifier}: throw Object.assign(new Error({message}), {{ code: {code} }});\n"
        ));
    }
    let module_id = ModuleId::new(id);
    let (file_path, _, _) = module_id.split_query_fragment();
    let cache_id = logical_commonjs_id(id);
    let cache_key = serde_json::to_string(&cache_id)?;
    let file = serde_json::to_string(file_path)?;
    let dir = serde_json::to_string(file_path.rsplit_once('/').map_or("/", |(dir, _)| dir))?;
    prefix.push_str(&format!("var __ferrite_cache = globalThis.__ferrite_cjs_cache__ || (globalThis.__ferrite_cjs_cache__ = Object.create(null));\nvar __ferrite_cache_key = {cache_key};\nvar __ferrite_owner_key = Symbol.for('ferrite-cjs-owner');\nvar __ferrite_owner = {{}};\nvar __ferrite_local;\nexport function {CJS_REQUIRE_EXPORT}() {{\nvar __ferrite_public = __ferrite_cache[__ferrite_cache_key];\nif (__ferrite_public && __ferrite_public[__ferrite_owner_key] === __ferrite_owner) return __ferrite_public.exports;\nif (__ferrite_public && !__ferrite_public[__ferrite_owner_key]) return __ferrite_public.exports;\nif (__ferrite_local) {{\nif (!__ferrite_public) __ferrite_local = undefined;\nelse return __ferrite_local.exports;\n}}\nvar module = {{ exports: {{ }}, id: {file}, filename: {file}, loaded: false }};\nObject.defineProperty(module, __ferrite_owner_key, {{ value: __ferrite_owner }});\n__ferrite_local = module;\n__ferrite_cache[__ferrite_cache_key] = module;\nfunction require(specifier) {{ switch (specifier) {{\n{cases}{resolution_error_cases}}}\nvar error = new Error('Cannot find module ' + specifier + ' required by ' + {file}); error.code = 'MODULE_NOT_FOUND'; throw error; }}\nrequire.resolve = function(specifier) {{ switch (specifier) {{\n{resolve_cases}{resolution_error_cases}}}\nvar error = new Error('Cannot find module ' + specifier + ' required by ' + {file}); error.code = 'MODULE_NOT_FOUND'; throw error; }};\nrequire.cache = __ferrite_cache;\nmodule.require = require;\ntry {{ (function(module, exports, require, __filename, __dirname) {{\n"));
    let suffix = format!("\n}}).call(module.exports, module, module.exports, require, {file}, {dir});\nmodule.loaded = true; return module.exports;\n}} catch (error) {{ if (__ferrite_cache[__ferrite_cache_key] === module) delete __ferrite_cache[__ferrite_cache_key]; if (__ferrite_local === module) __ferrite_local = undefined; throw error; }}\n}}\n");
    let start = if code.starts_with("#!") {
        code.find('\n').unwrap_or(code.len())
    } else {
        0
    };
    crate::apply_text_edits(
        file_path,
        code,
        &[(0, start, prefix), (code.len(), code.len(), suffix)],
        sourcemap,
    )
}

fn commonjs_exports(names: &BTreeSet<String>) -> Result<String> {
    let mut output = format!("const __ferrite_value = {CJS_REQUIRE_EXPORT}();\nexport default __ferrite_value;\nexport {{ __ferrite_value as 'module.exports' }};\n");
    for (index, name) in names
        .iter()
        .filter(|name| {
            name.as_str() != "default"
                && name.as_str() != "module.exports"
                && name.as_str() != CJS_REQUIRE_EXPORT
        })
        .enumerate()
    {
        let name = serde_json::to_string(name)?;
        output.push_str(&format!("const __ferrite_export{index} = __ferrite_value == null ? undefined : __ferrite_value[{name}];\nexport {{ __ferrite_export{index} as {name} }};\n"));
    }
    Ok(output)
}

pub fn commonjs_facade(
    id: &str,
    code: &str,
    names: &BTreeSet<String>,
    sourcemap: bool,
) -> Result<(String, Option<String>)> {
    let target = serde_json::to_string(&commonjs_factory_id(id))?;
    let output = format!(
        "import {{ {CJS_REQUIRE_EXPORT} }} from {target};\n{}",
        commonjs_exports(names)?
    );
    crate::apply_text_edits(id, code, &[(0, code.len(), output)], sourcemap)
}

/// Transform APIs receiving source text keep the source body in their output.
/// There is no invented filesystem resource for code supplied by the caller.
pub fn commonjs_inline(
    id: &str,
    code: &str,
    names: &BTreeSet<String>,
    dependencies: &BTreeMap<String, String>,
    resolutions: &BTreeMap<String, String>,
    resolution_errors: &BTreeMap<String, (String, String)>,
    sourcemap: bool,
) -> Result<(String, Option<String>)> {
    let (factory, input_map) = commonjs_factory(
        id,
        code,
        dependencies,
        resolutions,
        resolution_errors,
        sourcemap,
    )?;
    let (output, outer_map) = crate::apply_text_edits(
        id,
        &factory,
        &[(factory.len(), factory.len(), commonjs_exports(names)?)],
        sourcemap,
    )?;
    let map = match (outer_map, input_map) {
        (Some(outer), Some(inner)) => Some(crate::chain_source_maps(&outer, &inner)?),
        _ => None,
    };
    Ok((output, map))
}

/// JSON's already-lowered single default expression can be a synchronous factory.
pub fn commonjs_json_factory(
    id: &str,
    code: &str,
    sourcemap: bool,
) -> Result<(String, Option<String>)> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, code, SourceType::mjs()).parse();
    let statement = parsed
        .program
        .body
        .first()
        .filter(|_| parsed.program.body.len() == 1);
    let Some(Statement::ExportDefaultDeclaration(declaration)) = statement else {
        return Err(FerriteError::Transform { id: id.into(), message: "require(JSON) needs a single lowered default expression; a plugin changed its module contract".into() });
    };
    let Some(expression) = declaration.declaration.as_expression() else {
        return Err(FerriteError::Transform {
            id: id.into(),
            message: "require(JSON) cannot wrap a declaration".into(),
        });
    };
    let mut await_finder = AwaitFinder {
        found: false,
        function_depth: 0,
    };
    await_finder.visit_expression(expression);
    if await_finder.found {
        return Err(FerriteError::Transform {
            id: id.into(),
            message: "require(JSON) cannot wrap an asynchronous expression".into(),
        });
    }
    use oxc_span::GetSpan;
    let span = expression.span();
    let module_id = ModuleId::new(id);
    let (file_path, _, _) = module_id.split_query_fragment();
    let cache_key = serde_json::to_string(&logical_commonjs_id(id))?;
    let file = serde_json::to_string(file_path)?;
    crate::apply_text_edits(
        id,
        code,
        &[
            (0, span.start as usize, "const __ferrite_json_factory = () => (".into()),
            (
                span.end as usize,
                code.len(),
                format!(");\nvar __ferrite_cache = globalThis.__ferrite_cjs_cache__ || (globalThis.__ferrite_cjs_cache__ = Object.create(null));\nvar __ferrite_cache_key = {cache_key};\nvar __ferrite_owner_key = Symbol.for('ferrite-cjs-owner');\nvar __ferrite_owner = {{}};\nvar __ferrite_local;\nexport function {CJS_REQUIRE_EXPORT}() {{\nvar __ferrite_public = __ferrite_cache[__ferrite_cache_key];\nif (__ferrite_public && __ferrite_public[__ferrite_owner_key] === __ferrite_owner) return __ferrite_public.exports;\nif (__ferrite_public && !__ferrite_public[__ferrite_owner_key]) return __ferrite_public.exports;\nif (__ferrite_local) {{\nif (!__ferrite_public) __ferrite_local = undefined;\nelse return __ferrite_local.exports;\n}}\nvar module = {{ exports: {{ }}, id: {file}, filename: {file}, loaded: false }};\nObject.defineProperty(module, __ferrite_owner_key, {{ value: __ferrite_owner }});\n__ferrite_local = module;\n__ferrite_cache[__ferrite_cache_key] = module;\ntry {{\nmodule.exports = __ferrite_json_factory();\nmodule.loaded = true;\nreturn module.exports;\n}} catch (error) {{ if (__ferrite_cache[__ferrite_cache_key] === module) delete __ferrite_cache[__ferrite_cache_key]; if (__ferrite_local === module) __ferrite_local = undefined; throw error; }}\n}}\n"),
            ),
        ],
        sourcemap,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_async_json_factory_expressions() {
        let error = commonjs_json_factory(
            "/x.json?ferrite-cjs-factory",
            "export default await Promise.resolve({});",
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("asynchronous"), "{error}");
    }

    #[test]
    fn allows_deferred_await_inside_json_callbacks() {
        commonjs_json_factory(
            "/x.json?ferrite-cjs-factory",
            "export default { callback: async () => await Promise.resolve(1) };",
            false,
        )
        .unwrap();
    }
    #[test]
    fn analyzes_ast_and_scope_instead_of_strings() {
        let source = r#"
        // require('ignored-comment'); module.exports.nope = 1;
        const text = "require('ignored-string')";
        function local(require, exports, module) { require(dynamic); exports.local = 1; module.exports = {}; }
        const a = require /* space */ ('./a');
        const b = require('\x2e/b');
        const c = module.require('./c');
        const optionalAccess = module?.require('./optional-access');
        const optionalCall = module.require?.('./optional-call');
        const optionalDirect = require?.('./optional-direct');
        try { require('./optional'); } catch {}
        const resolved = require.resolve('./resolved');
        try { require.resolve('./optional-resolution'); } catch {}
        exports.answer = a;
        module['exports']['hyphen-name'] = b;
        Object.defineProperty(exports, 'getter', { get() { return 1; } });
        Object.assign(module.exports, { extra: true });
        module.exports = { hello: 1, ['literal']: 2, [dynamic]: 3 };
        "#;
        let facts = analyze_commonjs("/fixture.cjs", source).unwrap();
        assert_eq!(
            facts.requires,
            BTreeSet::from([
                "./a".into(),
                "./b".into(),
                "./c".into(),
                "./optional-access".into(),
                "./optional-call".into(),
                "./optional-direct".into(),
            ])
        );
        assert_eq!(facts.caught_requires, BTreeSet::from(["./optional".into()]));
        assert_eq!(
            facts.resolve_requires,
            BTreeSet::from(["./resolved".into()])
        );
        assert_eq!(
            facts.caught_resolve_requires,
            BTreeSet::from(["./optional-resolution".into()])
        );
        assert_eq!(
            facts.named_exports,
            BTreeSet::from(
                [
                    "answer",
                    "hyphen-name",
                    "getter",
                    "extra",
                    "hello",
                    "literal"
                ]
                .map(str::to_owned)
            )
        );
        validate_commonjs("/fixture.cjs", source, &facts).unwrap();
        assert!(
            !analyze_commonjs(
                "/plain.js",
                "const text = 'module.exports'; function f(exports) { exports.x = 1; }"
            )
            .unwrap()
            .is_commonjs
        );
    }
    #[test]
    fn caught_native_require_can_fall_back_at_runtime() {
        let facts = analyze_commonjs(
            "/optional-native.cjs",
            "try { require('./binding.node'); } catch { module.exports = 'fallback'; }",
        )
        .unwrap();
        assert_eq!(
            facts.caught_requires,
            BTreeSet::from(["./binding.node".into()])
        );
        validate_commonjs("/optional-native.cjs", "", &facts).unwrap();
    }

    #[test]
    fn optional_static_require_reexports_are_discovered() {
        for source in [
            "module.exports = require?.('./dep');",
            "module.exports = module.require?.('./dep');",
            "module.exports = module?.require('./dep');",
        ] {
            let facts = analyze_commonjs("/reexport.cjs", source).unwrap();
            assert_eq!(facts.reexports, BTreeSet::from(["./dep".into()]));
        }
    }

    #[test]
    fn unsupported_require_is_actionable() {
        for source in [
            "module.exports = require(path);",
            "const r = require; r('x');",
            "module.exports = require('./binding.node');",
            "module.require(path);",
        ] {
            let facts = analyze_commonjs("/bad.cjs", source).unwrap();
            let error = validate_commonjs("/bad.cjs", source, &facts)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("require") || error.contains("native"),
                "{error}"
            );
            assert!(error.contains("/bad.cjs"));
        }
    }
    #[test]
    fn factory_ids_keep_query_before_fragment() {
        assert_eq!(
            commonjs_factory_id("/a.cjs#fragment"),
            "/a.cjs?ferrite-cjs-factory#fragment"
        );
        assert_eq!(
            commonjs_factory_id("/a.cjs?raw#fragment"),
            "/a.cjs?raw&ferrite-cjs-factory#fragment"
        );
    }

    #[test]
    fn reexports_and_factory_maps_are_preserved() {
        let source =
            "#!/usr/bin/env node\nmodule.exports = require('./base');\nexports.answer = 42;";
        let facts = analyze_commonjs("/a.cjs", source).unwrap();
        assert_eq!(facts.reexports, BTreeSet::from(["./base".into()]));
        let (code, map) = commonjs_factory(
            "/a.cjs?ferrite-cjs-factory",
            source,
            &BTreeMap::from([("./base".into(), "/base.cjs?ferrite-cjs-factory".into())]),
            &BTreeMap::new(),
            &BTreeMap::new(),
            true,
        )
        .unwrap();
        crate::parse::parse_module("/factory.mjs", &code, &ferrite_core::ModuleType::Js).unwrap();
        let map_json = map.unwrap();
        let map = oxc_sourcemap::SourceMap::from_json_string(&map_json).unwrap();
        let generated = code
            .lines()
            .position(|line| line.contains("exports.answer = 42"))
            .unwrap() as u32;
        let token = map
            .get_tokens()
            .find(|token| token.get_dst_line() == generated && token.get_dst_col() == 0)
            .unwrap();
        assert_eq!(token.get_src_line(), 2);
        assert_eq!(
            map.get_source(token.get_source_id().unwrap()),
            Some("/a.cjs")
        );
    }
}
