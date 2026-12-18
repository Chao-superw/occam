pub mod queries;
pub mod specs;

use crate::ir::{
    CallSiteIr, CommentIr, FileIr, FunctionIr, Language, MagicLiteralIr, ParamIr, Span,
    SubtreeHashIr, TypeDeclIr, TypeEscapeIr, VerboseIdentifierIr,
};
use anyhow::{Context, Result};
use queries::ts_language;
use specs::{
    compact_snippet, contains_any, inspect_defensive_guard, inspect_exception_trap,
    inspect_type_escape, is_block_container, is_branch_node, is_call_node,
    is_closure_or_anon_fn_node, is_comment_node, is_else_if_continuation, is_function_node,
    node_span, node_text, query_function_boundaries_and_io, GuardInspectCtx,
};
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::Path;
use tree_sitter::{Node, Parser};

const MIN_CLONE_BLOCK_LINES: usize = 5;
const MIN_CLONE_BRANCHING_AST_NODES: usize = 22;
const MIN_CLONE_LINEAR_AST_NODES: usize = 38;
const MIN_VERBOSE_IDENTIFIER_CHARS: usize = 42;
const MIN_VERBOSE_IDENTIFIER_WORDS: usize = 8;

#[derive(Debug, Clone, Copy, Default)]
pub struct ParseOptions {
    pub ts_strict_null_checks: bool,
}

pub fn parse_file(path: &Path, display_path: &str, source: &str) -> Result<Option<FileIr>> {
    parse_file_with_options(path, display_path, source, ParseOptions::default())
}

pub fn parse_file_with_options(
    path: &Path,
    display_path: &str,
    source: &str,
    opts: ParseOptions,
) -> Result<Option<FileIr>> {
    let Some(lang) = Language::from_path(path) else {
        return Ok(None);
    };

    let mut parser = Parser::new();
    parser
        .set_language(&ts_language(lang, path))
        .context("failed to load tree-sitter grammar")?;

    let tree = parser
        .parse(source, None)
        .context("tree-sitter failed to parse source")?;

    let root = tree.root_node();
    let lines: Vec<&str> = source.lines().collect();
    let is_test_file = is_test_path(display_path);

    let python_dunder_all = (lang == Language::Python)
        .then(|| extract_python_dunder_all_ast(root, source))
        .flatten();
    let ts_file_exports = if matches!(lang, Language::TypeScript | Language::JavaScript) {
        extract_ts_file_exports_ast(root, source)
    } else {
        HashSet::new()
    };
    let go_struct_names = if lang == Language::Go {
        extract_go_struct_names_ast(root, source)
    } else {
        HashSet::new()
    };

    let python_typevars = if lang == Language::Python {
        extract_python_typevars_ast(root, source)
    } else {
        HashSet::new()
    };

    let mut ctx = FileParseCtx {
        path,
        display_path,
        lang,
        source,
        lines: &lines,
        is_test_file,
        opts,
        python_dunder_all,
        ts_file_exports,
        go_struct_names,
        functions: Vec::new(),
        type_decls: Vec::new(),
        file_level_escapes: Vec::new(),
        comments: Vec::new(),
    };

    let root_scope = ScopeState {
        type_params: python_typevars,
        ..Default::default()
    };
    collect_top_level(root, &mut ctx, &root_scope);

    let mut ident_mentions = HashMap::new();
    collect_file_ident_mentions(root, source, &mut ident_mentions);

    Ok(Some(FileIr {
        path: display_path.to_string(),
        language: lang,
        total_lines: lines.len(),
        functions: ctx.functions,
        type_decls: ctx.type_decls,
        file_level_escapes: ctx.file_level_escapes,
        comments: ctx.comments,
        ident_mentions,
    }))
}

struct FileParseCtx<'a> {
    path: &'a Path,
    display_path: &'a str,
    lang: Language,
    source: &'a str,
    lines: &'a [&'a str],
    is_test_file: bool,
    opts: ParseOptions,
    python_dunder_all: Option<HashSet<String>>,
    ts_file_exports: HashSet<String>,
    go_struct_names: HashSet<String>,
    functions: Vec<FunctionIr>,
    type_decls: Vec<TypeDeclIr>,
    file_level_escapes: Vec<TypeEscapeIr>,
    comments: Vec<CommentIr>,
}

#[derive(Clone, Default)]
struct ScopeState {
    inside_fn: bool,
    enclosing_type: Option<String>,
    enclosing_type_exported: bool,
    in_trait_impl: bool,
    in_test_mod: bool,
    type_params: HashSet<String>,
}

fn collect_top_level(node: Node, ctx: &mut FileParseCtx<'_>, scope: &ScopeState) {
    let kind = node.kind();
    let in_test_here = ctx.is_test_file || scope.in_test_mod;

    if is_comment_node(kind) {
        let span = node_span(node);
        let adjacent_code = resolve_comment_adjacent_code(node, span.clone(), ctx.lines);
        ctx.comments.push(CommentIr {
            span,
            text: node_text(node, ctx.source).trim().to_string(),
            adjacent_code,
        });
        record_top_level_escape_if_needed(node, ctx, scope.inside_fn, in_test_here);
        return;
    }

    // Rust `#[cfg(test)] mod tests { ... }` detection
    if ctx.lang == Language::Rust && kind == "mod_item" && is_rust_cfg_test_item(node, ctx.source) {
        let mut test_scope = scope.clone();
        test_scope.in_test_mod = true;
        walk_children_top_level(node, ctx, &test_scope);
        return;
    }

    if let Some(next_scope) = inspect_type_container(node, ctx, scope) {
        walk_children_top_level(node, ctx, &next_scope);
        return;
    }

    if is_function_node(ctx.lang, kind) {
        if let Some(fn_ir) = build_function_ir(node, ctx, scope) {
            ctx.functions.push(fn_ir);
        }
        let mut fn_scope = scope.clone();
        fn_scope.inside_fn = true;
        walk_children_top_level(node, ctx, &fn_scope);
        return;
    }

    record_top_level_escape_if_needed(node, ctx, scope.inside_fn, in_test_here);
    walk_children_top_level(node, ctx, scope);
}

fn walk_children_top_level(node: Node, ctx: &mut FileParseCtx<'_>, scope: &ScopeState) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_top_level(child, ctx, scope);
    }
}

fn record_top_level_escape_if_needed(
    node: Node,
    ctx: &mut FileParseCtx<'_>,
    inside_fn: bool,
    in_test_here: bool,
) {
    if !inside_fn
        && let Some(esc) = inspect_type_escape(ctx.lang, node, ctx.source, in_test_here)
    {
        ctx.file_level_escapes.push(esc);
    }
}

fn resolve_comment_adjacent_code(comment_node: Node, span: Span, lines: &[&str]) -> Option<String> {
    if let Some(same_line) = lines.get(span.start_line.saturating_sub(1)) {
        let col = comment_node.start_position().column;
        let prefix = same_line.get(..col).unwrap_or("").trim();
        if !prefix.is_empty() {
            return Some(prefix.to_string());
        }
    }
    lines
        .iter()
        .skip(span.end_line)
        .map(|l| l.trim())
        .find(|l| {
            !l.is_empty()
                && !l.starts_with("//")
                && !l.starts_with('#')
                && !l.starts_with("/*")
                && !l.starts_with('*')
        })
        .map(ToString::to_string)
}

fn inspect_type_container(
    node: Node,
    ctx: &mut FileParseCtx<'_>,
    parent_scope: &ScopeState,
) -> Option<ScopeState> {
    let kind = node.kind();
    let source = ctx.source;

    match ctx.lang {
        Language::Rust if kind == "impl_item" => {
            let ty_raw = node
                .child_by_field_name("type")
                .map(|t| node_text(t, source).trim().to_string())?;
            let base_ty = ty_raw.split('<').next().unwrap_or(&ty_raw).trim().to_string();
            let is_trait = node.child_by_field_name("trait").is_some();
            let mut next = parent_scope.clone();
            next.enclosing_type = Some(base_ty);
            next.in_trait_impl = parent_scope.in_trait_impl || is_trait;
            extract_type_parameters(node, source, &mut next.type_params);
            Some(next)
        }
        Language::Go if kind == "type_spec" => {
            let name = node
                .child_by_field_name("name")
                .map(|n| node_text(n, source).trim().to_string())?;
            let ty_node = node.child_by_field_name("type")?;
            if ty_node.kind() == "interface_type" {
                let methods = collect_go_interface_methods(ty_node, source);
                let is_exported = name.chars().next().is_some_and(|ch| ch.is_ascii_uppercase());
                ctx.type_decls.push(TypeDeclIr {
                    name,
                    span: node_span(node),
                    is_interface: true,
                    is_struct: false,
                    is_exported,
                    method_names: methods,
                    implemented_interfaces: Vec::new(),
                });
            }
            None
        }
        Language::Java | Language::TypeScript | Language::JavaScript
            if matches!(kind, "class_declaration" | "interface_declaration") =>
        {
            let name = node
                .child_by_field_name("name")
                .map(|n| node_text(n, source).trim().to_string())?;
            let is_interface = kind == "interface_declaration";
            let is_exported =
                detect_type_exported(ctx.lang, node, source, &name, &ctx.ts_file_exports);
            let method_names = collect_class_method_names(node, source);
            let implemented_interfaces = extract_implemented_interfaces(node, source);
            ctx.type_decls.push(TypeDeclIr {
                name: name.clone(),
                span: node_span(node),
                is_interface,
                is_struct: false,
                is_exported,
                method_names,
                implemented_interfaces,
            });
            let mut next = parent_scope.clone();
            next.enclosing_type = Some(name);
            next.enclosing_type_exported = is_exported;
            extract_type_parameters(node, source, &mut next.type_params);
            Some(next)
        }
        Language::Python if kind == "class_definition" => {
            let name = node
                .child_by_field_name("name")
                .map(|n| node_text(n, source).trim().to_string())?;
            let class_public = !name.starts_with('_')
                && ctx
                    .python_dunder_all
                    .as_ref()
                    .is_none_or(|all| all.contains(&name));
            let mut next = parent_scope.clone();
            next.enclosing_type = Some(name);
            next.enclosing_type_exported = class_public;
            Some(next)
        }
        _ => None,
    }
}

fn collect_go_interface_methods(ty_node: Node, source: &str) -> Vec<String> {
    let mut methods = Vec::new();
    let mut c = ty_node.walk();
    for child in ty_node.named_children(&mut c) {
        if matches!(child.kind(), "method_elem" | "method_spec")
            && let Some(mname) = child
                .child_by_field_name("name")
                .or_else(|| child.named_child(0))
        {
            methods.push(node_text(mname, source).trim().to_string());
        }
    }
    methods
}

fn collect_class_method_names(type_node: Node, source: &str) -> Vec<String> {
    let mut names = Vec::new();
    if let Some(body) = type_node.child_by_field_name("body") {
        let mut c = body.walk();
        for child in body.named_children(&mut c) {
            if matches!(
                child.kind(),
                "method_declaration" | "method_definition" | "method_signature"
            ) && let Some(mn) = child.child_by_field_name("name")
            {
                names.push(node_text(mn, source).trim().to_string());
            }
        }
    }
    names
}

fn extract_implemented_interfaces(class_node: Node, source: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(ifaces) = class_node.child_by_field_name("interfaces") {
        push_uppercase_type_tokens(
            node_text(ifaces, source).trim_start_matches("implements"),
            &mut out,
        );
        return out;
    }
    let mut c = class_node.walk();
    for child in class_node.named_children(&mut c) {
        if matches!(child.kind(), "super_interfaces" | "class_heritage") {
            let txt = node_text(child, source);
            if let Some(idx) = txt.find("implements ") {
                push_uppercase_type_tokens(&txt[idx + "implements ".len()..], &mut out);
            }
        }
    }
    out
}

fn push_uppercase_type_tokens(raw: &str, out: &mut Vec<String>) {
    for tok in raw.split([',', '<', '>', ' ', '{']) {
        let t = tok.trim();
        if !t.is_empty() && t.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
            out.push(t.to_string());
        }
    }
}

fn extract_type_parameters(node: Node, source: &str, out: &mut HashSet<String>) {
    if let Some(tp_node) = node.child_by_field_name("type_parameters") {
        let mut c = tp_node.walk();
        for param in tp_node.named_children(&mut c) {
            let name_node = param
                .child_by_field_name("name")
                .unwrap_or(param);
            let ident: String = node_text(name_node, source)
                .trim()
                .chars()
                .take_while(|ch| ch.is_alphanumeric() || *ch == '_')
                .collect();
            if !ident.is_empty() {
                out.insert(ident);
            }
        }
    }
}

fn build_function_ir(
    node: Node,
    ctx: &FileParseCtx<'_>,
    scope: &ScopeState,
) -> Option<FunctionIr> {
    let name = extract_function_name(node, ctx.source)?;
    let span = node_span(node);
    let go_receiver = (ctx.lang == Language::Go && node.kind() == "method_declaration")
        .then(|| extract_go_receiver_type(node, ctx.source))
        .flatten();
    let effective_enclosing = scope.enclosing_type.clone().or(go_receiver);

    let id_key = match &effective_enclosing {
        Some(enc) => format!("{}::{}::{}#{}", ctx.display_path, enc, name, span.start_line),
        None => format!("{}::{}#{}", ctx.display_path, name, span.start_line),
    };

    let mut fn_type_params = scope.type_params.clone();
    extract_type_parameters(node, ctx.source, &mut fn_type_params);

    let params = extract_params(
        ctx.lang,
        node,
        ctx.source,
        &fn_type_params,
        &ctx.go_struct_names,
    );
    let is_exported = detect_exported(
        ctx,
        node,
        &name,
        scope,
    );
    let has_decorators_or_modifiers = detect_fn_decorators_or_async(ctx.lang, node, ctx.source);

    let bq = query_function_boundaries_and_io(
        ctx.lang,
        ctx.path,
        node,
        &name,
        &params,
        is_exported,
        ctx.source,
    );

    let in_test_fn = ctx.is_test_file
        || scope.in_test_mod
        || is_test_function(ctx.lang, node, &name, ctx.source);
    let body_node = node.child_by_field_name("body").unwrap_or(node);

    let mut acc = FnWalkAcc {
        params: &params,
        deserialized_inputs: &bq.deserialized_inputs,
        ts_strict_null_checks: ctx.opts.ts_strict_null_checks,
        in_test_fn,
        ..Default::default()
    };

    let mut header_cursor = node.walk();
    for child in node.children(&mut header_cursor) {
        if child.id() != body_node.id()
            && let Some(esc) = inspect_type_escape(ctx.lang, child, ctx.source, in_test_fn)
        {
            acc.type_escapes.push(esc);
        }
    }

    let mut initial_shadow = HashSet::new();
    if body_node.id() != node.id() {
        let empty_closure_params = HashSet::new();
        collect_body_rebound_idents(
            ctx.lang,
            body_node,
            ctx.source,
            &empty_closure_params,
            &mut initial_shadow,
        );
    }
    walk_function_body(
        ctx.lang,
        body_node,
        ctx.source,
        0,
        &initial_shadow,
        &mut acc,
    );

    if !in_test_fn
        && let Some(verbose) = check_verbose_identifier(&name, span.clone())
    {
        acc.verbose_identifiers.push(verbose);
    }

    let forwards_directly_to = if has_decorators_or_modifiers {
        None
    } else {
        detect_pass_through(ctx.lang, body_node, ctx.source, &params)
    };

    let FnWalkAcc {
        max_nesting_depth,
        branch_count,
        calls,
        value_ident_refs,
        exception_traps,
        defensive_guards,
        type_escapes,
        magic_literals,
        verbose_identifiers,
        subtree_hashes,
        ..
    } = acc;

    let is_private_member = detect_private_member(
        ctx.lang,
        node,
        &name,
        effective_enclosing.is_some(),
        is_exported,
        scope.in_trait_impl,
        ctx.source,
    );

    Some(FunctionIr {
        id_key,
        name,
        enclosing_type: effective_enclosing,
        is_trait_impl: scope.in_trait_impl,
        in_test_context: in_test_fn,
        has_decorators_or_modifiers,
        span,
        params,
        is_exported,
        is_private_member,
        max_nesting_depth,
        branch_count,
        direct_boundaries: bq.boundaries,
        io_call_spans: bq.io_spans,
        deserialized_inputs: bq.deserialized_inputs,
        calls,
        value_ident_refs,
        forwards_directly_to,
        exception_traps,
        defensive_guards,
        type_escapes,
        magic_literals,
        verbose_identifiers,
        subtree_hashes,
    })
}

fn detect_fn_decorators_or_async(lang: Language, node: Node, source: &str) -> bool {
    if node.parent().is_some_and(|p| p.kind() == "decorated_definition") {
        return true;
    }
    let header = node_text(node, source).lines().next().unwrap_or("").trim();
    if header.starts_with("async ") || header.contains(" async ") {
        return true;
    }
    let mut c = node.walk();
    for ch in node.children(&mut c) {
        if matches!(ch.kind(), "decorator" | "annotation" | "marker_annotation" | "attribute_item") {
            return true;
        }
        if lang == Language::Java && ch.kind() == "modifiers" {
            let m = node_text(ch, source);
            if m.contains('@') || m.contains("synchronized") {
                return true;
            }
        }
    }
    if lang == Language::Rust
        && let Some(prev) = node.prev_named_sibling()
        && prev.kind() == "attribute_item"
    {
        return true;
    }
    false
}

#[derive(Default)]
struct FnWalkAcc<'a> {
    params: &'a [ParamIr],
    deserialized_inputs: &'a [String],
    ts_strict_null_checks: bool,
    in_test_fn: bool,
    max_nesting_depth: usize,
    branch_count: usize,
    calls: Vec<CallSiteIr>,
    value_ident_refs: Vec<String>,
    exception_traps: Vec<crate::ir::ExceptionTrapIr>,
    defensive_guards: Vec<crate::ir::DefensiveGuardIr>,
    type_escapes: Vec<TypeEscapeIr>,
    magic_literals: Vec<MagicLiteralIr>,
    verbose_identifiers: Vec<VerboseIdentifierIr>,
    subtree_hashes: Vec<SubtreeHashIr>,
}

fn walk_function_body(
    lang: Language,
    node: Node,
    source: &str,
    nesting: usize,
    shadowed_names: &HashSet<String>,
    acc: &mut FnWalkAcc<'_>,
) {
    let kind = node.kind();

    let next_nesting = if is_branch_node(kind) {
        acc.branch_count += 1;
        if is_else_if_continuation(node) {
            nesting
        } else {
            let d = nesting + 1;
            acc.max_nesting_depth = acc.max_nesting_depth.max(d);
            d
        }
    } else {
        nesting
    };

    if is_call_node(lang, kind) {
        if let Some(call_site) = extract_call_site(node, source) {
            acc.calls.push(call_site);
        }
        collect_callback_value_refs(node, source, &mut acc.value_ident_refs);
    }

    if let Some(trap) = inspect_exception_trap(lang, node, source, acc.in_test_fn) {
        acc.exception_traps.push(trap);
    }

    let guard_ctx = GuardInspectCtx {
        lang,
        params: acc.params,
        shadowed_names,
        deserialized_inputs: acc.deserialized_inputs,
        ts_strict_null_checks: acc.ts_strict_null_checks,
    };
    if let Some(guard) = inspect_defensive_guard(&guard_ctx, node, source) {
        acc.defensive_guards.push(guard);
    }
    if let Some(esc) = inspect_type_escape(lang, node, source, acc.in_test_fn) {
        acc.type_escapes.push(esc);
    }

    if !acc.in_test_fn
        && is_numeric_literal(kind)
        && let Some(magic) = check_magic_number(node, source)
    {
        acc.magic_literals.push(magic);
    }

    if !acc.in_test_fn
        && is_variable_declarator(kind)
        && let Some(name_node) = node
            .child_by_field_name("name")
            .or_else(|| node.child_by_field_name("pattern"))
            .or_else(|| node.named_child(0))
    {
        let ident = node_text(name_node, source).trim();
        if ident.chars().all(|c| c.is_alphanumeric() || c == '_')
            && let Some(v) = check_verbose_identifier(ident, node_span(name_node))
        {
            acc.verbose_identifiers.push(v);
        }
    }

    let span = node_span(node);
    if is_block_container(kind) && span.line_count() >= MIN_CLONE_BLOCK_LINES {
        let mut hasher = DefaultHasher::new();
        let mut count = 0usize;
        let mut has_branch = false;
        let mut ident_slots = HashMap::new();
        hash_normalized_ast(
            node,
            source,
            &mut hasher,
            &mut count,
            &mut has_branch,
            &mut ident_slots,
        );
        let min_nodes = if has_branch {
            MIN_CLONE_BRANCHING_AST_NODES
        } else {
            MIN_CLONE_LINEAR_AST_NODES
        };
        if count >= min_nodes {
            acc.subtree_hashes.push(SubtreeHashIr {
                span,
                structural_hash: hasher.finish(),
                node_count: count,
                preview: compact_snippet(node_text(node, source)),
            });
        }
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        let ckind = child.kind();
        if is_function_node(lang, ckind) && extract_function_name(child, source).is_some() {
            continue;
        }
        // Isolate anonymous closures/lambdas so shadowed parameter names do not bind to outer typed params!
        if is_closure_or_anon_fn_node(lang, ckind) {
            let mut closure_shadow = shadowed_names.clone();
            collect_closure_param_names(child, source, &mut closure_shadow);
            walk_function_body(lang, child, source, next_nesting, &closure_shadow, acc);
            continue;
        }
        walk_function_body(lang, child, source, next_nesting, shadowed_names, acc);
    }
}

fn collect_closure_param_names(closure_node: Node, source: &str, out: &mut HashSet<String>) {
    if let Some(p) = closure_node
        .child_by_field_name("parameters")
        .or_else(|| closure_node.child_by_field_name("parameter"))
    {
        for tok in node_text(p, source)
            .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '$')
        {
            if !tok.is_empty() {
                out.insert(tok.to_string());
            }
        }
    }
}

/// Counts every lexical identifier leaf across the entire file AST (excluding comments)
/// so `SingleUseWrapper` can enforce the exact reference-conservation invariant (`mentions == 2`).
fn collect_file_ident_mentions(node: Node, source: &str, out: &mut HashMap<String, usize>) {
    let kind = node.kind();
    if is_comment_node(kind) {
        return;
    }
    if node.is_named() && node.named_child_count() == 0 && kind.contains("identifier") {
        let name = node_text(node, source).trim();
        if !name.is_empty() {
            *out.entry(name.to_string()).or_insert(0) += 1;
        }
        return;
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_file_ident_mentions(child, source, out);
    }
}

/// Pre-scans a function body for parameter reassignments (`u = find_opt(u)`), destructuring/walrus
/// bindings (`u := ...`, `u, err := ...`), and block-scoped variable redeclarations (`const u = ...`),
/// invalidating entry-parameter non-null proofs without flagging property writes (`u.score = 1`).
fn collect_body_rebound_idents(
    lang: Language,
    node: Node,
    source: &str,
    closure_params: &HashSet<String>,
    out: &mut HashSet<String>,
) {
    let target = match node.kind() {
        "assignment"
        | "augmented_assignment"
        | "assignment_expression"
        | "augmented_assignment_expression"
        | "compound_assignment_expr"
        | "assignment_statement"
        | "short_var_declaration"
        | "for_statement"
        | "for_in_statement" => node.child_by_field_name("left"),
        "update_expression" | "inc_statement" | "dec_statement" => node
            .child_by_field_name("argument")
            .or_else(|| node.named_child(0)),
        "named_expression"
        | "variable_declarator"
        | "var_spec"
        | "enhanced_for_statement"
        | "catch_formal_parameter" => node.child_by_field_name("name"),
        "let_declaration" | "for_expression" => node.child_by_field_name("pattern"),
        "catch_clause" => node.child_by_field_name("parameter"),
        "as_pattern_target" => Some(node),
        _ => None,
    };
    if let Some(lhs) = target {
        extract_binding_target_idents(lhs, source, closure_params, out);
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        let ckind = child.kind();
        if is_function_node(lang, ckind) && extract_function_name(child, source).is_some() {
            continue;
        }
        if is_closure_or_anon_fn_node(lang, ckind) {
            let mut next_closure = closure_params.clone();
            collect_closure_param_names(child, source, &mut next_closure);
            collect_body_rebound_idents(lang, child, source, &next_closure, out);
            continue;
        }
        collect_body_rebound_idents(lang, child, source, closure_params, out);
    }
}

fn extract_binding_target_idents(
    lhs: Node,
    source: &str,
    closure_params: &HashSet<String>,
    out: &mut HashSet<String>,
) {
    let kind = lhs.kind();
    if matches!(
        kind,
        "member_expression"
            | "subscript_expression"
            | "attribute"
            | "subscript"
            | "slice"
            | "field_expression"
            | "index_expression"
            | "selector_expression"
            | "field_access"
            | "array_access"
            | "call_expression"
            | "call"
    ) {
        return;
    }
    if matches!(
        kind,
        "identifier" | "shorthand_property_identifier" | "shorthand_property_identifier_pattern"
    ) {
        let ident = node_text(lhs, source).trim();
        if !ident.is_empty() && !closure_params.contains(ident) {
            out.insert(ident.to_string());
        }
        return;
    }
    let mut cursor = lhs.walk();
    for child in lhs.named_children(&mut cursor) {
        extract_binding_target_idents(child, source, closure_params, out);
    }
}

/// Preserves anonymous operators AND method/property/callee names literally while normalizing
/// local variable identifiers via De Bruijn slots (`#0`, `#1`, ...) so `logger.info` vs `db.delete` never collide!
fn hash_normalized_ast<'a>(
    node: Node,
    source: &'a str,
    hasher: &mut DefaultHasher,
    count: &mut usize,
    has_branch: &mut bool,
    ident_slots: &mut HashMap<&'a str, usize>,
) {
    let kind = node.kind();
    if is_comment_node(kind) {
        return;
    }
    // Skip leading docstring literal statements (e.g. Python `"""..."""` at top of function body)
    // so multi-paragraph docstrings do not inflate AST node counts into false structural clones.
    if kind == "expression_statement"
        && node.named_child_count() == 1
        && node.prev_named_sibling().is_none()
        && node.named_child(0).is_some_and(|c| c.kind() == "string")
    {
        return;
    }
    if !node.is_named() {
        if !matches!(kind, "{" | "}" | "(" | ")" | "[" | "]" | ";" | "," | ":" | ".") {
            kind.hash(hasher);
        }
        return;
    }
    if is_branch_node(kind) {
        *has_branch = true;
    }
    *count += 1;
    kind.hash(hasher);

    if matches!(kind, "property_identifier" | "field_identifier") {
        // Method and property names carry domain semantics (`logger.info` != `db.delete`) — hash literally!
        node_text(node, source).trim().hash(hasher);
    } else if kind == "identifier" {
        let name = node_text(node, source).trim();
        let is_semantic_symbol = node.parent().is_some_and(|p| match p.kind() {
            "call_expression" | "call" | "method_invocation" => {
                p.child_by_field_name("function")
                    .or_else(|| p.child_by_field_name("name"))
                    == Some(node)
            }
            "attribute" => p.child_by_field_name("attribute") == Some(node),
            "field_access" => p.child_by_field_name("field") == Some(node),
            "scoped_identifier" => p.child_by_field_name("name") == Some(node),
            _ => false,
        });
        if is_semantic_symbol {
            name.hash(hasher);
        } else {
            let next_idx = ident_slots.len();
            let slot = *ident_slots.entry(name).or_insert(next_idx);
            slot.hash(hasher);
        }
    }

    node.named_child_count().hash(hasher);
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        hash_normalized_ast(child, source, hasher, count, has_branch, ident_slots);
    }
}

fn extract_function_name(node: Node, source: &str) -> Option<String> {
    if let Some(name_node) = node.child_by_field_name("name") {
        let raw = node_text(name_node, source).trim();
        if !raw.is_empty() {
            return Some(raw.to_string());
        }
    }
    if let Some(parent) = node.parent()
        && matches!(
            parent.kind(),
            "variable_declarator" | "lexical_declaration" | "pair" | "assignment_expression"
        )
        && let Some(lhs) = parent
            .child_by_field_name("name")
            .or_else(|| parent.child_by_field_name("key"))
            .or_else(|| parent.child_by_field_name("left"))
    {
        let raw = node_text(lhs, source).trim();
        if !raw.is_empty()
            && raw
                .chars()
                .all(|c| c.is_alphanumeric() || c == '_' || c == '$')
        {
            return Some(raw.to_string());
        }
    }
    None
}

fn extract_go_receiver_type(method_node: Node, source: &str) -> Option<String> {
    let recv = method_node.child_by_field_name("receiver")?;
    let txt = node_text(recv, source);
    let ty = txt
        .trim_start_matches('(')
        .trim_end_matches(')')
        .split_whitespace()
        .last()?
        .trim_start_matches('*')
        .trim();
    (!ty.is_empty()).then(|| ty.to_string())
}

fn extract_params(
    lang: Language,
    node: Node,
    source: &str,
    generic_type_params: &HashSet<String>,
    go_struct_names: &HashSet<String>,
) -> Vec<ParamIr> {
    let params_opt = node.child_by_field_name("parameters").or_else(|| {
        let mut cursor = node.walk();
        node.named_children(&mut cursor).find(|c| {
            matches!(
                c.kind(),
                "parameters" | "formal_parameters" | "parameter_list"
            )
        })
    });
    let Some(params_node) = params_opt else {
        return Vec::new();
    };

    let mut out = Vec::new();
    let mut cursor = params_node.walk();

    for child in params_node.named_children(&mut cursor) {
        let ck = child.kind();
        if is_comment_node(ck) || matches!(ck, "self" | "this" | "self_parameter") {
            continue;
        }
        let full = node_text(child, source).trim();
        if matches!(full, "self" | "cls" | "this" | "&self" | "&mut self" | "mut self") {
            continue;
        }
        parse_single_param(
            lang,
            child,
            full,
            source,
            generic_type_params,
            go_struct_names,
            &mut out,
        );
    }

    out
}

fn parse_single_param(
    lang: Language,
    child: Node,
    full: &str,
    source: &str,
    generic_type_params: &HashSet<String>,
    go_struct_names: &HashSet<String>,
    out: &mut Vec<ParamIr>,
) {
    let ck = child.kind();
    match lang {
        Language::TypeScript | Language::JavaScript => {
            let is_opt_param = ck == "optional_parameter" || full.contains("?:");
            let name = child
                .child_by_field_name("pattern")
                .or_else(|| child.child_by_field_name("name"))
                .map(|n| node_text(n, source).trim().to_string())
                .unwrap_or_else(|| {
                    full.split([':', '?', '='])
                        .next()
                        .unwrap_or("")
                        .trim()
                        .to_string()
                });
            if name.is_empty() || name.starts_with('{') || name.starts_with('[') {
                return;
            }
            let raw_type = child.child_by_field_name("type").map(|t| {
                node_text(t, source)
                    .trim()
                    .trim_start_matches(':')
                    .trim()
                    .to_string()
            });
            let (concrete, nullable_or_union) = match &raw_type {
                None => (false, is_opt_param),
                Some(ty) => {
                    let is_generic =
                        type_expr_depends_on_generic(Language::TypeScript, ty, generic_type_params);
                    let is_weak =
                        is_generic || matches!(ty.as_str(), "any" | "unknown" | "object" | "Object");
                    let is_union_or_null = is_opt_param
                        || is_generic
                        || ty.contains('|')
                        || contains_any(
                            ty,
                            &[
                                "null",
                                "undefined",
                                "Partial<",
                                "Maybe<",
                                "Nullable<",
                                "Nullish<",
                                "Option<",
                            ],
                        );
                    (!is_weak && !is_union_or_null, is_union_or_null)
                }
            };
            out.push(ParamIr {
                name,
                raw_type,
                has_concrete_non_null_type: concrete,
                is_nullable_or_union: nullable_or_union,
            });
        }
        Language::Python => {
            let name = child
                .child_by_field_name("name")
                .or_else(|| {
                    let mut c = child.walk();
                    child.named_children(&mut c).find(|n| n.kind() == "identifier")
                })
                .map(|n| node_text(n, source).trim().to_string())
                .unwrap_or_default();
            if name.is_empty() || matches!(name.as_str(), "self" | "cls") {
                return;
            }
            let raw_type = child
                .child_by_field_name("type")
                .map(|t| unwrap_python_annotated(node_text(t, source).trim()).to_string());
            let default_none = child
                .child_by_field_name("value")
                .is_some_and(|v| node_text(v, source).trim() == "None");
            let (concrete, nullable_or_union) = match &raw_type {
                None => (false, default_none),
                Some(ty) => {
                    let is_generic =
                        type_expr_depends_on_generic(Language::Python, ty, generic_type_params);
                    let is_weak =
                        is_generic || ty == "Any" || ty.ends_with(".Any") || ty == "object";
                    let is_union = default_none
                        || is_generic
                        || ty.contains('|')
                        || ty.starts_with("Optional[")
                        || ty.starts_with("Union[")
                        || ty.contains("None");
                    (!is_weak && !is_union, is_union)
                }
            };
            out.push(ParamIr {
                name,
                raw_type,
                has_concrete_non_null_type: concrete,
                is_nullable_or_union: nullable_or_union,
            });
        }
        Language::Go => {
            let Some(ty_node) = child.child_by_field_name("type") else {
                return;
            };
            let ty = node_text(ty_node, source).trim().to_string();
            // Whitelist ONLY primitive Go value types and locally declared Go structs;
            // named interfaces (`io.Reader`, `error`, `context.Context`), `<-chan T`, `*T`, `[]T`, `map` are nilable!
            let is_proven_value = is_go_builtin_value_type(&ty) || go_struct_names.contains(&ty);
            let mut c = child.walk();
            for n in child
                .named_children(&mut c)
                .filter(|n| n.kind() == "identifier")
            {
                out.push(ParamIr {
                    name: node_text(n, source).trim().to_string(),
                    raw_type: Some(ty.clone()),
                    has_concrete_non_null_type: is_proven_value,
                    is_nullable_or_union: !is_proven_value,
                });
            }
        }
        Language::Rust => {
            let name = child
                .child_by_field_name("pattern")
                .map(|n| {
                    node_text(n, source)
                        .trim()
                        .trim_start_matches("mut ")
                        .trim()
                        .to_string()
                })
                .unwrap_or_default();
            if name.is_empty() {
                return;
            }
            let raw_type = child
                .child_by_field_name("type")
                .map(|t| node_text(t, source).trim().to_string());
            let stripped_ref = raw_type
                .as_deref()
                .map(strip_rust_leading_refs)
                .unwrap_or("");
            let is_generic =
                type_expr_depends_on_generic(Language::Rust, stripped_ref, generic_type_params);
            let is_opt =
                stripped_ref.starts_with("Option<") || stripped_ref.contains("::Option<");
            out.push(ParamIr {
                name,
                raw_type,
                has_concrete_non_null_type: !is_opt && !is_generic,
                is_nullable_or_union: is_opt || is_generic,
            });
        }
        Language::Java => {
            let name = child
                .child_by_field_name("name")
                .map(|n| node_text(n, source).trim().to_string())
                .unwrap_or_default();
            if name.is_empty() {
                return;
            }
            let raw_type = child
                .child_by_field_name("type")
                .map(|t| node_text(t, source).trim().to_string());
            let is_primitive_or_nonnull = raw_type.as_deref().is_some_and(|t| {
                matches!(
                    t,
                    "int" | "long" | "short" | "byte" | "double" | "float" | "boolean" | "char"
                )
            }) || contains_any(full, &["@NonNull", "@NotNull", "Nonnull"]);
            let is_nullable = contains_any(full, &["@Nullable", "Optional<"]);
            out.push(ParamIr {
                name,
                raw_type,
                has_concrete_non_null_type: is_primitive_or_nonnull,
                is_nullable_or_union: is_nullable,
            });
        }
    }
}

/// Returns `true` when `ty` references an active generic type parameter (`T`, `T[K]`, `Awaited<T>`,
/// `NonNullable<T>`, `Exclude<T, ...>`, `Array<T>[number]`, `T::Item`) whose runtime nullability or
/// `typeof` tag remains polymorphic, while exempting fixed-shape outer containers (`T[]`, `Array<T>`,
/// `Set<T>`, `Map<K, V>`, `Promise<T>`, `Record<K, V>`, `Vec<T>`, `list[T]`).
fn type_expr_depends_on_generic(
    lang: Language,
    ty: &str,
    generic_type_params: &HashSet<String>,
) -> bool {
    let trimmed = ty.trim();
    if generic_type_params.is_empty() || trimmed.is_empty() {
        return false;
    }
    if generic_type_params.contains(trimmed) {
        return true;
    }
    let mentions_type_param = trimmed
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '$')
        .any(|tok| !tok.is_empty() && generic_type_params.contains(tok));
    if !mentions_type_param {
        return false;
    }

    match lang {
        Language::TypeScript | Language::JavaScript => {
            let no_readonly = trimmed.strip_prefix("readonly ").unwrap_or(trimmed).trim();
            if no_readonly.ends_with("[]") && !no_readonly.contains('|') {
                return false;
            }
            if let Some(ctor) = extract_pure_outer_generic_ctor(no_readonly, '<', '>') {
                return !matches!(
                    ctor,
                    "Array"
                        | "ReadonlyArray"
                        | "Set"
                        | "ReadonlySet"
                        | "WeakSet"
                        | "Map"
                        | "ReadonlyMap"
                        | "WeakMap"
                        | "Promise"
                        | "Record"
                );
            }
            true
        }
        Language::Python => {
            if let Some(ctor) = extract_pure_outer_generic_ctor(trimmed, '[', ']') {
                let short = ctor.rsplit('.').next().unwrap_or(ctor);
                return !matches!(
                    short,
                    "list"
                        | "List"
                        | "dict"
                        | "Dict"
                        | "set"
                        | "Set"
                        | "frozenset"
                        | "FrozenSet"
                        | "tuple"
                        | "Tuple"
                        | "Sequence"
                        | "Mapping"
                );
            }
            true
        }
        Language::Rust => {
            if trimmed.starts_with('[') && trimmed.ends_with(']') {
                return false;
            }
            if let Some(ctor) = extract_pure_outer_generic_ctor(trimmed, '<', '>') {
                let short = ctor.rsplit("::").next().unwrap_or(ctor);
                return !matches!(
                    short,
                    "Vec"
                        | "VecDeque"
                        | "Box"
                        | "Arc"
                        | "Rc"
                        | "HashMap"
                        | "BTreeMap"
                        | "HashSet"
                        | "BTreeSet"
                );
            }
            true
        }
        Language::Go | Language::Java => true,
    }
}

fn extract_pure_outer_generic_ctor(ty: &str, open_ch: char, close_ch: char) -> Option<&str> {
    let (head, rest) = ty.split_once(open_ch)?;
    let head = head.trim();
    if head.is_empty()
        || !head
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '$' | '.' | ':'))
    {
        return None;
    }
    let mut depth = 1usize;
    let mut prev = open_ch;
    let mut chars = rest.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == open_ch {
            depth += 1;
        } else if ch == close_ch && !(close_ch == '>' && prev == '=') {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                // Any trailing syntax (e.g. `Array<T>[number]` or `Record<K, T> | null`) unwraps or alters the container!
                return chars.all(char::is_whitespace).then_some(head);
            }
        }
        prev = ch;
    }
    None
}

fn is_go_builtin_value_type(ty: &str) -> bool {
    matches!(
        ty,
        "bool"
            | "string"
            | "int"
            | "int8"
            | "int16"
            | "int32"
            | "int64"
            | "uint"
            | "uint8"
            | "uint16"
            | "uint32"
            | "uint64"
            | "uintptr"
            | "byte"
            | "rune"
            | "float32"
            | "float64"
            | "complex64"
            | "complex128"
    )
}

fn strip_rust_leading_refs(mut ty: &str) -> &str {
    ty = ty.trim();
    while let Some(rest) = ty.strip_prefix('&') {
        let mut r = rest.trim_start();
        if r.starts_with('\'') {
            r = r
                .split_once(char::is_whitespace)
                .map(|(_, after)| after)
                .unwrap_or("");
        }
        if let Some(after_mut) = r.strip_prefix("mut")
            && after_mut.starts_with(char::is_whitespace)
        {
            r = after_mut.trim_start();
        }
        ty = r.trim_start();
    }
    ty
}

fn detect_exported(
    ctx: &FileParseCtx<'_>,
    node: Node,
    fn_name: &str,
    scope: &ScopeState,
) -> bool {
    if scope.in_trait_impl {
        return true;
    }
    let source = ctx.source;
    match ctx.lang {
        Language::Go => fn_name.chars().next().is_some_and(|c| c.is_ascii_uppercase()),
        Language::Python => {
            if fn_name.starts_with('_') {
                return false;
            }
            if scope.enclosing_type.is_some() {
                return scope.enclosing_type_exported;
            }
            match &ctx.python_dunder_all {
                Some(all) => all.contains(fn_name),
                None => true,
            }
        }
        Language::Rust => is_rust_externally_pub(node, source),
        Language::Java => {
            has_java_modifier(node, source, "public")
                || has_java_modifier(node, source, "protected")
        }
        Language::TypeScript | Language::JavaScript => {
            if ctx.ts_file_exports.contains(fn_name) {
                return true;
            }
            let mut cur = Some(node);
            while let Some(n) = cur {
                if matches!(n.kind(), "program" | "statement_block") {
                    break;
                }
                if n.kind() == "method_definition" && is_ts_private_or_protected_method(n, source)
                {
                    return false;
                }
                if n.kind() == "export_statement" {
                    return true;
                }
                cur = n.parent();
            }
            scope.enclosing_type.is_some() && scope.enclosing_type_exported && !is_ts_private_or_protected_method(node, source)
        }
    }
}

fn detect_private_member(
    lang: Language,
    node: Node,
    fn_name: &str,
    has_enclosing_type: bool,
    is_exported: bool,
    in_trait_impl: bool,
    source: &str,
) -> bool {
    if in_trait_impl || is_exported {
        return false;
    }
    if !has_enclosing_type {
        // For Rust free functions, `pub(crate)` / `pub(super)` is crate/module-visible, not strictly file-private.
        if lang == Language::Rust && has_any_rust_visibility_modifier(node) {
            return false;
        }
        return true;
    }
    match lang {
        Language::TypeScript | Language::JavaScript => is_ts_explicit_private_method(node, source),
        Language::Java => has_java_modifier(node, source, "private"),
        Language::Python => {
            fn_name.starts_with('_') && !(fn_name.starts_with("__") && fn_name.ends_with("__"))
        }
        Language::Rust => !has_any_rust_visibility_modifier(node),
        Language::Go => fn_name.chars().next().is_some_and(|c| c.is_ascii_lowercase()),
    }
}

fn is_ts_explicit_private_method(method_node: Node, source: &str) -> bool {
    let mut c = method_node.walk();
    for ch in method_node.children(&mut c) {
        if ch.kind() == "accessibility_modifier" && node_text(ch, source).trim() == "private" {
            return true;
        }
        if ch.kind() == "private_property_identifier" {
            return true;
        }
    }
    false
}

fn has_any_rust_visibility_modifier(node: Node) -> bool {
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .any(|child| child.kind() == "visibility_modifier")
}

fn is_ts_private_or_protected_method(method_node: Node, source: &str) -> bool {
    let mut c = method_node.walk();
    for ch in method_node.children(&mut c) {
        if ch.kind() == "accessibility_modifier" {
            let m = node_text(ch, source).trim();
            if matches!(m, "private" | "protected") {
                return true;
            }
        }
        if ch.kind() == "private_property_identifier" {
            return true;
        }
    }
    false
}

fn is_rust_externally_pub(node: Node, source: &str) -> bool {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "visibility_modifier" {
            // Only bare `pub` is external PublicApiSurface; `pub(crate)` / `pub(super)` are crate-internal!
            return node_text(child, source).trim() == "pub";
        }
    }
    false
}

fn detect_type_exported(
    lang: Language,
    node: Node,
    source: &str,
    type_name: &str,
    ts_file_exports: &HashSet<String>,
) -> bool {
    match lang {
        Language::Java => has_java_modifier(node, source, "public"),
        Language::TypeScript | Language::JavaScript => {
            ts_file_exports.contains(type_name)
                || node.parent().is_some_and(|p| p.kind() == "export_statement")
        }
        Language::Go => type_name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_uppercase()),
        Language::Rust => is_rust_externally_pub(node, source),
        Language::Python => !type_name.starts_with('_'),
    }
}

fn has_java_modifier(node: Node, source: &str, keyword: &str) -> bool {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "modifiers" {
            return node_text(child, source)
                .split_whitespace()
                .any(|tok| tok == keyword);
        }
    }
    false
}

fn extract_call_site(call_node: Node, source: &str) -> Option<CallSiteIr> {
    if call_node.kind() == "method_invocation" {
        let name_node = call_node.child_by_field_name("name")?;
        let callee_short = node_text(name_node, source).trim().to_string();
        let qualifier = call_node
            .child_by_field_name("object")
            .map(|o| node_text(o, source).trim().to_string());
        let is_method_call = qualifier.is_some();
        return Some(CallSiteIr {
            callee_short,
            qualifier,
            is_method_call,
        });
    }

    let target = call_node
        .child_by_field_name("function")
        .or_else(|| call_node.child_by_field_name("name"))
        .or_else(|| call_node.named_child(0))?;

    let raw = node_text(target, source).trim();
    if let Some((qual, tail)) = raw.rsplit_once(['.', ':']) {
        let clean_tail = tail.trim();
        let clean_qual = qual.trim_end_matches(':').trim();
        if clean_tail.is_empty() {
            return None;
        }
        Some(CallSiteIr {
            callee_short: clean_tail.to_string(),
            qualifier: Some(clean_qual.to_string()),
            is_method_call: raw.contains('.'),
        })
    } else if raw.is_empty() {
        None
    } else {
        Some(CallSiteIr {
            callee_short: raw.to_string(),
            qualifier: None,
            is_method_call: false,
        })
    }
}

fn collect_callback_value_refs(call_node: Node, source: &str, refs: &mut Vec<String>) {
    let Some(args) = call_node.child_by_field_name("arguments") else {
        return;
    };
    let mut c = args.walk();
    for arg in args.named_children(&mut c) {
        if arg.kind() == "identifier" {
            let name = node_text(arg, source).trim();
            if !name.is_empty() {
                refs.push(name.to_string());
            }
        }
    }
}

/// Strictly detects 1-to-1 positional parameter pass-through wrappers (`(a, b) => g(a, b)`),
/// rejecting reordered args (`swap(a, b) => sub(b, a)`), dropped args, enum/type constructors (`Ok(v)`),
/// primitive conversions (`int64(x)`), and field delegation (`self._store.get(k)`).
fn detect_pass_through(
    lang: Language,
    body_node: Node,
    source: &str,
    params: &[ParamIr],
) -> Option<String> {
    if params.is_empty() || node_span(body_node).line_count() > 5 {
        return None;
    }

    let call_node = find_single_forwarded_call(body_node)?;
    let call_site = extract_call_site(call_node, source)?;

    if let Some(q) = &call_site.qualifier
        && (q.contains('.') || (q != "self" && q != "this"))
    {
        return None;
    }

    if is_constructor_or_type_cast(lang, &call_site.callee_short) {
        return None;
    }

    let args_node = call_node.child_by_field_name("arguments")?;
    let mut cursor = args_node.walk();
    let arg_nodes: Vec<Node> = args_node
        .named_children(&mut cursor)
        .filter(|n| !is_comment_node(n.kind()))
        .collect();

    if arg_nodes.len() != params.len() {
        return None;
    }

    let exact_positional_forward = arg_nodes.iter().zip(params.iter()).all(|(arg, param)| {
        if arg.kind() == "identifier" {
            node_text(*arg, source).trim() == param.name
        } else if matches!(arg.kind(), "reference_expression" | "unary_expression") {
            node_text(*arg, source)
                .trim()
                .strip_prefix('&')
                .map(str::trim)
                .is_some_and(|inner| inner == param.name)
        } else {
            false
        }
    });

    exact_positional_forward.then_some(call_site.callee_short)
}

fn is_constructor_or_type_cast(lang: Language, callee: &str) -> bool {
    match lang {
        Language::Rust => callee.chars().next().is_some_and(|c| c.is_ascii_uppercase()),
        Language::Go => {
            is_go_builtin_value_type(callee)
                || matches!(callee, "error" | "any" | "panic" | "len" | "cap")
        }
        Language::Python => matches!(
            callee,
            "int" | "str" | "float" | "bool" | "list" | "dict" | "set" | "tuple" | "bytes"
        ) || callee.chars().next().is_some_and(|c| c.is_ascii_uppercase()),
        Language::TypeScript | Language::JavaScript => matches!(
            callee,
            "String" | "Number" | "Boolean" | "BigInt" | "Symbol" | "Object" | "Array" | "Error"
        ),
        Language::Java => false,
    }
}

fn find_single_forwarded_call(body_node: Node) -> Option<Node> {
    let kind = body_node.kind();
    if matches!(kind, "call_expression" | "call" | "method_invocation") {
        return Some(body_node);
    }
    if is_block_container(kind) {
        let mut cursor = body_node.walk();
        let stmts: Vec<Node> = body_node
            .named_children(&mut cursor)
            .filter(|c| !is_comment_node(c.kind()))
            .collect();
        if stmts.len() != 1 {
            return None;
        }
        let stmt = stmts[0];
        if matches!(stmt.kind(), "call_expression" | "call" | "method_invocation") {
            return Some(stmt);
        }
        if matches!(stmt.kind(), "return_statement" | "expression_statement") {
            let mut sc = stmt.walk();
            let exprs: Vec<Node> = stmt
                .named_children(&mut sc)
                .filter(|c| !is_comment_node(c.kind()))
                .collect();
            if exprs.len() == 1
                && matches!(
                    exprs[0].kind(),
                    "call_expression" | "call" | "method_invocation"
                )
            {
                return Some(exprs[0]);
            }
        }
    }
    None
}

/// AST-based Python `T = TypeVar("T")` / `T = typing.TypeVar(...)` collection so classic Python <3.12 generics
/// are recognized alongside PEP 695 `def f[T](x: T)`.
fn extract_python_typevars_ast(root: Node, source: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut cursor = root.walk();
    for child in root.named_children(&mut cursor) {
        let assign = if child.kind() == "assignment" {
            Some(child)
        } else if child.kind() == "expression_statement" {
            child.named_child(0).filter(|n| n.kind() == "assignment")
        } else {
            None
        };
        let Some(assign_node) = assign else {
            continue;
        };
        let (Some(lhs), Some(rhs)) = (
            assign_node.child_by_field_name("left"),
            assign_node.child_by_field_name("right"),
        ) else {
            continue;
        };
        if lhs.kind() == "identifier"
            && rhs.kind() == "call"
            && rhs
                .child_by_field_name("function")
                .is_some_and(|f| {
                    let fn_txt = node_text(f, source).trim();
                    fn_txt == "TypeVar" || fn_txt.ends_with(".TypeVar")
                })
        {
            let name = node_text(lhs, source).trim();
            if !name.is_empty() {
                out.insert(name.to_string());
            }
        }
    }
    out
}

/// AST-based Python `__all__ = [...]` extraction (never fooled by comments or docstrings!).
fn extract_python_dunder_all_ast(root: Node, source: &str) -> Option<HashSet<String>> {
    let mut cursor = root.walk();
    for child in root.named_children(&mut cursor) {
        let assign = if child.kind() == "assignment" {
            Some(child)
        } else if child.kind() == "expression_statement" {
            child
                .named_child(0)
                .filter(|n| n.kind() == "assignment")
        } else {
            None
        };
        let Some(assign_node) = assign else {
            continue;
        };
        let lhs = assign_node.child_by_field_name("left")?;
        if node_text(lhs, source).trim() == "__all__" {
            let rhs = assign_node.child_by_field_name("right")?;
            let mut set = HashSet::new();
            let mut rc = rhs.walk();
            for item in rhs.named_children(&mut rc) {
                if item.kind() == "string" {
                    let s = node_text(item, source)
                        .trim()
                        .trim_matches(['"', '\''])
                        .to_string();
                    if !s.is_empty() {
                        set.insert(s);
                    }
                }
            }
            return Some(set);
        }
    }
    None
}

/// AST-based TS/JS file-level export collection (`export { foo, bar as baz }`, `export default foo`, `module.exports = { foo }`).
fn extract_ts_file_exports_ast(root: Node, source: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut cursor = root.walk();
    for child in root.named_children(&mut cursor) {
        if child.kind() == "export_statement" {
            let mut ec = child.walk();
            for sub in child.named_children(&mut ec) {
                if sub.kind() == "identifier" {
                    out.insert(node_text(sub, source).trim().to_string());
                } else if sub.kind() == "export_clause" {
                    let mut sc = sub.walk();
                    for spec in sub.named_children(&mut sc) {
                        if let Some(orig) = spec
                            .child_by_field_name("name")
                            .or_else(|| spec.named_child(0))
                        {
                            out.insert(node_text(orig, source).trim().to_string());
                        }
                    }
                }
            }
        } else if child.kind() == "expression_statement" {
            let txt = node_text(child, source).trim();
            if let Some(rest) = txt
                .strip_prefix("module.exports")
                .or_else(|| txt.strip_prefix("exports."))
            {
                for tok in rest.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '$') {
                    if !tok.is_empty() {
                        out.insert(tok.to_string());
                    }
                }
            }
        }
    }
    out
}

fn extract_go_struct_names_ast(root: Node, source: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut cursor = root.walk();
    for child in root.named_children(&mut cursor) {
        if child.kind() == "type_declaration" {
            let mut tc = child.walk();
            for spec in child.named_children(&mut tc) {
                if spec.kind() == "type_spec"
                    && spec
                        .child_by_field_name("type")
                        .is_some_and(|t| t.kind() == "struct_type")
                    && let Some(n) = spec.child_by_field_name("name")
                {
                    out.insert(node_text(n, source).trim().to_string());
                }
            }
        }
    }
    out
}

fn is_rust_cfg_test_item(node: Node, source: &str) -> bool {
    let mut prev = node.prev_named_sibling();
    while let Some(sib) = prev {
        if sib.kind() == "attribute_item" {
            if node_text(sib, source).contains("cfg(test)") {
                return true;
            }
            prev = sib.prev_named_sibling();
        } else {
            break;
        }
    }
    false
}

pub fn is_test_path(display_path: &str) -> bool {
    let lower = display_path.to_ascii_lowercase();
    lower.contains("/test/")
        || lower.contains("/tests/")
        || lower.starts_with("tests/")
        || lower.starts_with("test/")
        || lower.contains("__tests__")
        || lower.ends_with("_test.go")
        || lower.ends_with("_test.py")
        || lower.starts_with("test_")
        || lower.contains("/test_")
        || lower.ends_with(".test.ts")
        || lower.ends_with(".test.tsx")
        || lower.ends_with(".test.js")
        || lower.ends_with(".test.jsx")
        || lower.ends_with(".spec.ts")
        || lower.ends_with(".spec.tsx")
        || lower.ends_with(".spec.js")
        || lower.ends_with(".spec.jsx")
}

/// Unwraps PEP 593 `Annotated[InnerType, ...]` (e.g. FastAPI `Annotated[Any, Doc(...)]`) to `InnerType`.
fn unwrap_python_annotated(ty: &str) -> &str {
    let trimmed = ty.trim();
    let Some((head, rest)) = trimmed.split_once('[') else {
        return trimmed;
    };
    let short_head = head.trim().rsplit('.').next().unwrap_or("");
    if short_head != "Annotated" || !rest.ends_with(']') {
        return trimmed;
    }
    let inner_body = &rest[..rest.len() - 1];
    let mut bracket_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut in_quote: Option<char> = None;
    for (idx, ch) in inner_body.char_indices() {
        if let Some(q) = in_quote {
            if ch == q {
                in_quote = None;
            }
            continue;
        }
        match ch {
            '\'' | '"' => in_quote = Some(ch),
            '[' => bracket_depth += 1,
            ']' => bracket_depth = bracket_depth.saturating_sub(1),
            '(' => paren_depth += 1,
            ')' => paren_depth = paren_depth.saturating_sub(1),
            ',' if bracket_depth == 0 && paren_depth == 0 => {
                return inner_body[..idx].trim();
            }
            _ => {}
        }
    }
    trimmed
}

fn is_test_function(lang: Language, node: Node, name: &str, source: &str) -> bool {
    match lang {
        Language::Go => name.starts_with("Test") || name.starts_with("Benchmark"),
        Language::Python => name.starts_with("test_"),
        Language::Rust => {
            let mut prev = node.prev_named_sibling();
            while let Some(sib) = prev {
                if sib.kind() == "attribute_item" {
                    let attr = node_text(sib, source);
                    if attr.contains("test]") || attr.contains("test(") {
                        return true;
                    }
                    prev = sib.prev_named_sibling();
                } else {
                    break;
                }
            }
            false
        }
        Language::Java => node_text(node, source).contains("@Test"),
        _ => false,
    }
}

fn is_numeric_literal(kind: &str) -> bool {
    matches!(
        kind,
        "number"
            | "integer"
            | "float"
            | "int_literal"
            | "float_literal"
            | "integer_literal"
            | "decimal_integer_literal"
            | "hex_integer_literal"
            | "decimal_floating_point_literal"
    )
}

fn is_variable_declarator(kind: &str) -> bool {
    matches!(
        kind,
        "variable_declarator"
            | "short_var_declaration"
            | "var_spec"
            | "let_declaration"
            | "assignment"
    )
}

fn check_magic_number(node: Node, source: &str) -> Option<MagicLiteralIr> {
    let raw = node_text(node, source).trim();
    // Explicit hex/binary/octal literals (`0xFF`, `0b1010`, `0o755`) are self-documenting bitmasks/permissions.
    if raw.starts_with("0x")
        || raw.starts_with("0X")
        || raw.starts_with("0b")
        || raw.starts_with("0B")
        || raw.starts_with("0o")
        || raw.starts_with("0O")
    {
        return None;
    }
    if let Some(int_val) = parse_any_int_literal(raw)
        && ((-10..=10).contains(&int_val)
            || matches!(
                int_val,
                12 | 15 | 16 | 20 | 24 | 30 | 32 | 60 | 63 | 64 | 80 | 90 | 100 | 127 | 128
                    | 200 | 201 | 204 | 255 | 256 | 365 | 400 | 401 | 403 | 404 | 500 | 512
                    | 1000 | 1024 | 4096 | 8192 | 65535
            ))
    {
        return None;
    }
    if let Ok(fval) = raw.replace('_', "").parse::<f64>()
        && ((-10.0..=10.0).contains(&fval) || fval == 100.0)
    {
        return None;
    }

    let parent = node.parent()?;
    let pkind = parent.kind();
    let parent_txt = node_text(parent, source);
    // Idiomatic power-of-two byte-unit bit shifts (`1 << 20`) or unit/math multipliers (`20 * MiB`, `2.0 * np.pi`)
    if pkind.contains("binary")
        && (parent_txt.contains("<<")
            || contains_any(
                parent_txt,
                &["KiB", "MiB", "GiB", "TiB", "KB", "MB", "GB", ".pi", "PI"],
            ))
    {
        return None;
    }
    // Config/env fallback defaults paired directly with an UPPER_SNAKE_CASE key string (`env(s, 'CACHE_TTL_MS', 3_600_000)`)
    if pkind.contains("argument") && has_screaming_string_key_sibling(parent, source) {
        return None;
    }
    let mut anc = Some(parent);
    for _ in 0..4 {
        let Some(a) = anc else { break };
        let ak = a.kind();
        if ak.contains("const")
            || ak == "static_item"
            || ak.contains("enum")
            || ak == "constructor_body"
            || ak == "constructor_declaration"
        {
            return None;
        }
        // Stop immediately at statement/block boundaries so uppercase strings/identifiers elsewhere in an `if` or function block never blind magic numbers!
        if matches!(
            ak,
            "statement_block"
                | "block"
                | "if_statement"
                | "for_statement"
                | "while_statement"
                | "switch_statement"
                | "match_expression"
                | "return_statement"
                | "expression_statement"
                | "function_declaration"
                | "function_definition"
                | "method_definition"
                | "method_declaration"
                | "arrow_function"
        ) {
            break;
        }
        if is_variable_declarator(ak)
            && a.child_by_field_name("name")
                .or_else(|| a.child_by_field_name("left"))
                .or_else(|| a.child_by_field_name("pattern"))
                .is_some_and(|lhs| is_screaming_const_ident(node_text(lhs, source).trim()))
        {
            return None;
        }
        if (ak.contains("binary") || ak.contains("comparison"))
            && has_direct_screaming_const_operand(a, source)
        {
            return None;
        }
        anc = a.parent();
    }

    if pkind.contains("binary") || pkind.contains("comparison") || pkind.contains("argument") {
        return Some(MagicLiteralIr {
            span: node_span(node),
            value: raw.to_string(),
            context: compact_snippet(node_text(parent, source)),
        });
    }
    None
}

fn parse_any_int_literal(raw: &str) -> Option<i64> {
    let clean = raw
        .trim_end_matches(['u', 'i', 'l', 'L', 'n', 'z'])
        .trim_end_matches("size")
        .trim_end_matches("32")
        .trim_end_matches("64")
        .replace('_', "");
    if let Some(hex) = clean.strip_prefix("0x").or_else(|| clean.strip_prefix("0X")) {
        return i64::from_str_radix(hex, 16).ok();
    }
    if let Some(bin) = clean.strip_prefix("0b").or_else(|| clean.strip_prefix("0B")) {
        return i64::from_str_radix(bin, 2).ok();
    }
    if let Some(oct) = clean.strip_prefix("0o").or_else(|| clean.strip_prefix("0O")) {
        return i64::from_str_radix(oct, 8).ok();
    }
    clean.parse::<i64>().ok()
}

fn has_direct_screaming_const_operand(expr_node: Node, source: &str) -> bool {
    let mut c = expr_node.walk();
    expr_node.named_children(&mut c).any(|ch| {
        ch.kind() == "identifier" && is_screaming_const_ident(node_text(ch, source).trim())
    })
}

fn has_screaming_string_key_sibling(args_node: Node, source: &str) -> bool {
    let mut c = args_node.walk();
    args_node.named_children(&mut c).any(|ch| {
        let raw = node_text(ch, source).trim();
        let unquoted = raw.trim_matches(['"', '\'', '`']);
        unquoted.len() != raw.len()
            && unquoted.contains('_')
            && is_screaming_const_ident(unquoted)
    })
}

fn is_screaming_const_ident(tok: &str) -> bool {
    tok.len() >= 2
        && tok.chars().any(|c| c.is_ascii_uppercase())
        && tok
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

fn check_verbose_identifier(name: &str, span: Span) -> Option<VerboseIdentifierIr> {
    let segments = count_identifier_words(name);
    let lower = name.to_ascii_lowercase();
    let has_ai_filler_suffix = [
        "fallbackstringvalue",
        "fallbackvalue",
        "ifpresentordefault",
        "helperutility",
        "managerhelper",
        "validatedandnormalized",
    ]
    .iter()
    .any(|pat| lower.contains(pat));

    if name.len() >= MIN_VERBOSE_IDENTIFIER_CHARS
        || segments >= MIN_VERBOSE_IDENTIFIER_WORDS
        || (segments >= 6 && has_ai_filler_suffix)
    {
        Some(VerboseIdentifierIr {
            span,
            name: name.to_string(),
            word_segments: segments,
        })
    } else {
        None
    }
}

fn count_identifier_words(name: &str) -> usize {
    if name.contains('_') {
        return name.split('_').filter(|s| !s.is_empty()).count();
    }
    let mut words = 0usize;
    let mut prev_lower = false;
    for (idx, ch) in name.chars().enumerate() {
        if idx == 0 {
            words = 1;
        } else if ch.is_ascii_uppercase() && prev_lower {
            words += 1;
        }
        prev_lower = ch.is_ascii_lowercase();
    }
    words
}
