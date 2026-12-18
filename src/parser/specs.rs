use crate::ir::{
    BoundaryKind, DefensiveGuardIr, ExceptionTrapIr, GuardPattern, Language, ParamIr, Span,
    TrapPattern, TypeEscapeIr,
};
use crate::parser::queries::compiled_query;
use std::collections::HashSet;
use std::path::Path;
use tree_sitter::{Node, QueryCursor, StreamingIterator};

const MAX_SNIPPET_CHARS: usize = 160;
const TRUNCATED_SNIPPET_CHARS: usize = 157;

fn make_guard(
    span: Span,
    pattern: GuardPattern,
    subject: Option<String>,
    proven_non_null_param: bool,
    raw_snippet: &str,
) -> DefensiveGuardIr {
    DefensiveGuardIr {
        span,
        pattern,
        subject,
        proven_non_null_param,
        snippet: compact_snippet(raw_snippet),
    }
}

pub fn make_escape(
    span: Span,
    kind: &str,
    is_unsafe_or_structural: bool,
    raw_snippet: &str,
) -> TypeEscapeIr {
    TypeEscapeIr {
        span,
        kind: kind.to_string(),
        is_unsafe_or_structural,
        snippet: compact_snippet(raw_snippet),
    }
}

pub fn is_function_node(lang: Language, kind: &str) -> bool {
    match lang {
        Language::TypeScript | Language::JavaScript => matches!(
            kind,
            "function_declaration" | "method_definition" | "arrow_function" | "function_expression"
        ),
        Language::Python => kind == "function_definition",
        Language::Go => matches!(kind, "function_declaration" | "method_declaration"),
        Language::Rust => kind == "function_item",
        Language::Java => matches!(kind, "method_declaration" | "constructor_declaration"),
    }
}

pub fn is_closure_or_anon_fn_node(lang: Language, kind: &str) -> bool {
    match lang {
        Language::TypeScript | Language::JavaScript => {
            matches!(kind, "arrow_function" | "function_expression")
        }
        Language::Python => kind == "lambda",
        Language::Go => kind == "func_literal",
        Language::Rust => kind == "closure_expression",
        Language::Java => kind == "lambda_expression",
    }
}

pub fn is_call_node(lang: Language, kind: &str) -> bool {
    match lang {
        Language::Python => kind == "call",
        Language::Java => kind == "method_invocation",
        _ => kind == "call_expression",
    }
}

pub fn is_comment_node(kind: &str) -> bool {
    matches!(kind, "comment" | "line_comment" | "block_comment")
}

pub fn is_branch_node(kind: &str) -> bool {
    matches!(
        kind,
        "if_statement"
            | "if_expression"
            | "elif_clause"
            | "for_statement"
            | "for_in_statement"
            | "for_expression"
            | "enhanced_for_statement"
            | "while_statement"
            | "while_expression"
            | "loop_expression"
            | "switch_case"
            | "match_arm"
            | "conditional_expression"
            | "ternary_expression"
            | "catch_clause"
            | "except_clause"
    )
}

pub fn is_else_if_continuation(node: Node) -> bool {
    if !matches!(node.kind(), "if_statement" | "if_expression") {
        return false;
    }
    let Some(parent) = node.parent() else {
        return false;
    };
    parent.kind() == "else_clause"
        || (matches!(parent.kind(), "if_statement" | "if_expression")
            && parent.child_by_field_name("alternative") == Some(node))
}

pub fn is_block_container(kind: &str) -> bool {
    matches!(kind, "statement_block" | "block" | "compound_statement")
}

pub struct BoundaryQueryResult {
    pub boundaries: Vec<BoundaryKind>,
    pub io_spans: Vec<Span>,
    pub deserialized_inputs: Vec<String>,
}

pub fn query_function_boundaries_and_io(
    lang: Language,
    path: &Path,
    fn_node: Node,
    fn_name: &str,
    params: &[ParamIr],
    is_exported: bool,
    source: &str,
) -> BoundaryQueryResult {
    let mut boundaries = Vec::new();
    let mut io_spans = Vec::new();
    let mut deserialized_inputs = Vec::new();

    if fn_name == "main" {
        boundaries.push(BoundaryKind::CliEntrypoint);
    }

    if params.iter().any(|p| {
        p.raw_type
            .as_deref()
            .is_some_and(|ty| is_exact_http_param_type(lang, ty))
    }) {
        boundaries.push(BoundaryKind::HttpOrRpcHandler);
    }

    let scope_node = fn_node
        .parent()
        .filter(|p| p.kind() == "decorated_definition")
        .unwrap_or(fn_node);

    let query = compiled_query(lang, path);
    let capture_names = query.capture_names();
    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches(query, scope_node, source.as_bytes());

    while let Some(m) = matches.next() {
        process_query_match(
            lang,
            fn_node,
            capture_names,
            m.captures,
            source,
            &mut boundaries,
            &mut io_spans,
            &mut deserialized_inputs,
        );
    }

    if is_exported && !boundaries.contains(&BoundaryKind::PublicApiSurface) {
        boundaries.push(BoundaryKind::PublicApiSurface);
    }

    BoundaryQueryResult {
        boundaries,
        io_spans,
        deserialized_inputs,
    }
}

#[allow(clippy::too_many_arguments)]
fn process_query_match(
    lang: Language,
    fn_node: Node,
    capture_names: &[&str],
    captures: &[tree_sitter::QueryCapture<'_>],
    source: &str,
    boundaries: &mut Vec<BoundaryKind>,
    io_spans: &mut Vec<Span>,
    deserialized_inputs: &mut Vec<String>,
) {
    let mut io_fn: Option<&str> = None;
    let mut io_obj: Option<&str> = None;
    let mut io_prop: Option<&str> = None;
    let mut io_scoped: Option<&str> = None;
    let mut io_args_node: Option<Node> = None;
    let mut io_call_node: Option<Node> = None;

    for cap in captures {
        if is_inside_nested_fn(lang, cap.node, fn_node, source) {
            continue;
        }
        let cap_name = capture_names[cap.index as usize];
        let text = node_text(cap.node, source).trim();

        match cap_name {
            "boundary.decorator" | "ann.node" | "attr.item" => {
                if is_http_decorator(lang, text)
                    && !boundaries.contains(&BoundaryKind::HttpOrRpcHandler)
                {
                    boundaries.push(BoundaryKind::HttpOrRpcHandler);
                }
                if is_cli_decorator(text) && !boundaries.contains(&BoundaryKind::CliEntrypoint) {
                    boundaries.push(BoundaryKind::CliEntrypoint);
                }
            }
            "io.call" => io_call_node = Some(cap.node),
            "io.fn" => io_fn = Some(text),
            "io.obj" => io_obj = Some(text),
            "io.prop" => io_prop = Some(text),
            "io.scoped" => io_scoped = Some(text),
            "io.args" => io_args_node = Some(cap.node),
            _ => {}
        }
    }

    let Some(call_node) = io_call_node else {
        return;
    };
    let call_span = node_span(call_node);

    if is_io_or_deser_call(lang, io_fn, io_obj, io_prop, io_scoped) {
        if !io_spans.contains(&call_span) {
            io_spans.push(call_span);
        }
        collect_enclosing_binding_lhs(call_node, fn_node, source, deserialized_inputs);
        if is_deserialization_call(lang, io_obj, io_prop, io_scoped)
            && let Some(args_n) = io_args_node
        {
            collect_ident_args(args_n, source, deserialized_inputs);
        }
    }

    if is_cli_arg_call(lang, io_obj, io_prop, io_scoped)
        && !boundaries.contains(&BoundaryKind::CliEntrypoint)
    {
        boundaries.push(BoundaryKind::CliEntrypoint);
    }
}

fn collect_enclosing_binding_lhs(
    mut cur: Node,
    fn_node: Node,
    source: &str,
    out: &mut Vec<String>,
) {
    while let Some(parent) = cur.parent() {
        if parent.id() == fn_node.id() {
            break;
        }
        let lhs = match parent.kind() {
            "variable_declarator" => parent.child_by_field_name("name"),
            "let_declaration" => parent.child_by_field_name("pattern"),
            "assignment_expression"
            | "assignment"
            | "short_var_declaration"
            | "assignment_statement" => parent.child_by_field_name("left"),
            "var_spec" => parent.child_by_field_name("name"),
            _ => None,
        };
        if let Some(lhs_node) = lhs {
            if let Some(bare) = extract_bare_binding_identifier(lhs_node, source)
                && !out.contains(&bare)
            {
                out.push(bare);
            }
            break;
        }
        cur = parent;
    }
}

fn extract_bare_binding_identifier(node: Node, source: &str) -> Option<String> {
    if node.kind() == "identifier" {
        let name = node_text(node, source).trim();
        return (!name.is_empty()).then(|| name.to_string());
    }
    if node.kind() == "mut_pattern" {
        let txt = node_text(node, source).trim();
        let inner = txt.strip_prefix("mut ")?.trim();
        if !inner.is_empty() && inner.chars().all(|c| c.is_alphanumeric() || c == '_') {
            return Some(inner.to_string());
        }
    }
    None
}

fn collect_ident_args(args_node: Node, source: &str, out: &mut Vec<String>) {
    let mut c = args_node.walk();
    for arg in args_node.named_children(&mut c) {
        let bare = if arg.kind() == "identifier" {
            Some(node_text(arg, source).trim())
        } else if matches!(arg.kind(), "unary_expression" | "reference_expression") {
            node_text(arg, source)
                .trim()
                .strip_prefix('&')
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.chars().all(|ch| ch.is_alphanumeric() || ch == '_'))
        } else {
            None
        };
        if let Some(ident) = bare
            && !ident.is_empty()
            && !out.contains(&ident.to_string())
        {
            out.push(ident.to_string());
        }
    }
}

fn is_inside_nested_fn(lang: Language, mut cur: Node, outer_fn: Node, source: &str) -> bool {
    while let Some(parent) = cur.parent() {
        if parent.id() == outer_fn.id() {
            return false;
        }
        // Only isolate nested functions that actually form their own named `FunctionIr`!
        // Anonymous callbacks (`retry(() => fetch(url))`) belong to `outer_fn`'s execution & IO boundary!
        if is_function_node(lang, parent.kind()) && has_named_function_identity(parent, source) {
            return true;
        }
        cur = parent;
    }
    false
}

fn has_named_function_identity(node: Node, source: &str) -> bool {
    if node
        .child_by_field_name("name")
        .is_some_and(|n| !node_text(n, source).trim().is_empty())
    {
        return true;
    }
    node.parent().is_some_and(|parent| {
        matches!(
            parent.kind(),
            "variable_declarator" | "lexical_declaration" | "pair" | "assignment_expression"
        ) && parent
            .child_by_field_name("name")
            .or_else(|| parent.child_by_field_name("key"))
            .or_else(|| parent.child_by_field_name("left"))
            .is_some_and(|lhs| {
                let raw = node_text(lhs, source).trim();
                !raw.is_empty()
                    && raw
                        .chars()
                        .all(|c| c.is_alphanumeric() || c == '_' || c == '$')
            })
    })
}

fn is_exact_http_param_type(lang: Language, raw_type: &str) -> bool {
    let base = raw_type
        .trim()
        .trim_start_matches(':')
        .trim()
        .trim_start_matches('&')
        .trim_start_matches('*')
        .trim();
    let head = base.split(['<', '[']).next().unwrap_or(base).trim();
    let short = head.rsplit(['.', ':']).next().unwrap_or(head).trim();

    match lang {
        Language::TypeScript | Language::JavaScript => matches!(
            short,
            "Request"
                | "Response"
                | "NextRequest"
                | "NextApiRequest"
                | "IncomingMessage"
                | "FastifyRequest"
                | "HonoRequest"
        ),
        Language::Python => matches!(short, "Request" | "HttpRequest" | "WebSocket"),
        Language::Go => matches!(
            base,
            "http.ResponseWriter"
                | "http.Request"
                | "gin.Context"
                | "echo.Context"
                | "fiber.Ctx"
        ),
        Language::Rust => {
            matches!(short, "HttpRequest" | "Json" | "Query" | "Path" | "Form" | "HeaderMap")
        }
        Language::Java => matches!(
            short,
            "HttpServletRequest" | "HttpServletResponse" | "ServerHttpRequest"
        ),
    }
}

fn is_http_decorator(lang: Language, text: &str) -> bool {
    let t = text.trim();
    let prefixes: &[&str] = match lang {
        Language::TypeScript | Language::JavaScript => &[
            "@Get(", "@Post(", "@Put(", "@Delete(", "@Patch(", "@Controller(",
        ],
        Language::Python => &[
            "@app.get", "@app.post", "@app.put", "@app.delete", "@app.route", "@router.get",
            "@router.post", "@router.put", "@router.delete", "@bp.route",
        ],
        Language::Rust => &["#[get(", "#[post(", "#[put(", "#[delete(", "#[axum::debug_handler"],
        Language::Java => &[
            "@GetMapping", "@PostMapping", "@PutMapping", "@DeleteMapping", "@PatchMapping",
            "@RequestMapping", "@GrpcService",
        ],
        Language::Go => &[],
    };
    prefixes
        .iter()
        .any(|p| t.starts_with(p) || t == p.trim_end_matches('('))
}

fn is_cli_decorator(text: &str) -> bool {
    let t = text.trim();
    t.starts_with("@click.command")
        || t.starts_with("@app.command")
        || t.starts_with("#[tokio::main")
        || t.starts_with("#[async_std::main")
}

fn is_cli_arg_call(
    lang: Language,
    obj: Option<&str>,
    prop: Option<&str>,
    scoped: Option<&str>,
) -> bool {
    match lang {
        Language::Python => matches!((obj, prop), (Some("argparse"), Some("ArgumentParser"))),
        Language::Go => matches!((obj, prop), (Some("flag"), Some("Parse"))),
        Language::Rust => scoped.is_some_and(|s| {
            s == "std::env::args" || s == "env::args" || s.ends_with("Parser::parse")
        }),
        _ => false,
    }
}

fn is_deserialization_call(
    lang: Language,
    obj: Option<&str>,
    prop: Option<&str>,
    scoped: Option<&str>,
) -> bool {
    match lang {
        Language::TypeScript | Language::JavaScript => matches!(
            (obj, prop),
            (Some("JSON" | "YAML" | "TOML"), Some("parse"))
                | (_, Some("safeParse" | "parseAsync"))
        ),
        Language::Python => matches!(
            (obj, prop),
            (Some("json"), Some("loads" | "load"))
                | (_, Some("model_validate" | "model_validate_json" | "parse_raw"))
        ),
        Language::Go => matches!((obj, prop), (Some("json"), Some("Unmarshal" | "NewDecoder"))),
        Language::Rust => scoped.is_some_and(|s| s.starts_with("serde_json::from_") || s.starts_with("toml::from_")),
        Language::Java => matches!(prop, Some("readValue" | "readTree" | "fromJson")),
    }
}

fn is_io_or_deser_call(
    lang: Language,
    bare_fn: Option<&str>,
    obj: Option<&str>,
    prop: Option<&str>,
    scoped: Option<&str>,
) -> bool {
    if is_deserialization_call(lang, obj, prop, scoped) {
        return true;
    }
    match lang {
        Language::TypeScript | Language::JavaScript => {
            bare_fn == Some("fetch")
                || matches!(
                    (obj, prop),
                    (Some("axios"), Some("get" | "post" | "put" | "delete" | "request"))
                        | (Some("fs" | "fsPromises"), Some("readFile" | "readFileSync"))
                )
        }
        Language::Python => {
            matches!(bare_fn, Some("open" | "input"))
                || matches!(
                    (obj, prop),
                    (Some("requests" | "httpx"), Some("get" | "post" | "put" | "delete" | "request"))
                )
        }
        Language::Go => matches!(
            (obj, prop),
            (Some("io"), Some("ReadAll"))
                | (Some("os"), Some("ReadFile" | "Getenv"))
                | (Some("http"), Some("Get" | "Post"))
        ),
        Language::Rust => scoped.is_some_and(|s| s.starts_with("std::fs::read") || s.starts_with("fs::read")),
        Language::Java => false,
    }
}

pub fn inspect_exception_trap(
    lang: Language,
    node: Node,
    source: &str,
    in_test_context: bool,
) -> Option<ExceptionTrapIr> {
    match lang {
        Language::TypeScript | Language::JavaScript => inspect_ts_catch(node, source),
        Language::Python => inspect_py_except(node, source),
        Language::Go => inspect_go_trap(node, source),
        Language::Rust => inspect_rust_trap(node, source, in_test_context),
        Language::Java => inspect_java_catch(node, source),
    }
}

fn inspect_ts_catch(node: Node, source: &str) -> Option<ExceptionTrapIr> {
    if node.kind() != "catch_clause" {
        return None;
    }
    let body_node = node.child_by_field_name("body")?;
    let body_text = node_text(body_node, source);
    let caught_var = node
        .child_by_field_name("parameter")
        .map(|p| node_text(p, source).trim().to_string());
    let try_span = node
        .parent()
        .filter(|p| p.kind() == "try_statement")
        .map(node_span);

    // Detect selective exception filtering (`if (!(e instanceof NotFoundError)) throw e; return null;`) via AST!
    if has_conditional_throw_ast(body_node) {
        return None;
    }

    let pattern = classify_brace_catch_body(body_text, caught_var.as_deref(), None)?;
    Some(ExceptionTrapIr {
        span: node_span(node),
        try_span,
        pattern,
        caught_type: caught_var,
        snippet: compact_snippet(node_text(node, source)),
    })
}

fn inspect_py_except(node: Node, source: &str) -> Option<ExceptionTrapIr> {
    if node.kind() != "except_clause" {
        return None;
    }
    let text = node_text(node, source);
    let try_span = node
        .parent()
        .filter(|p| p.kind() == "try_statement")
        .map(node_span);
    let header = text.lines().next().unwrap_or("").trim();
    let is_broad = header == "except:"
        || header.starts_with("except Exception")
        || header.starts_with("except BaseException");

    let body_lines: Vec<&str> = text
        .lines()
        .skip(1)
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    let body_joined = body_lines.join("\n");

    if has_conditional_stmt_ast(node, "raise_statement") {
        return None;
    }

    let rethrows = body_lines
        .iter()
        .any(|l| *l == "raise" || l.starts_with("raise "));
    let bare_rethrow = body_lines.len() == 1 && body_lines[0] == "raise";

    let pattern = if body_lines.is_empty()
        || body_lines.iter().all(|l| *l == "pass" || *l == "...")
    {
        TrapPattern::EmptyCatch
    } else if bare_rethrow {
        // `except Exception: raise` with zero side effects or translation is pure dead ceremony!
        TrapPattern::CatchLogAndRethrowSame
    } else if rethrows {
        if contains_log_call(&body_joined) {
            if body_lines.contains(&"raise") {
                TrapPattern::CatchLogAndRethrowSame
            } else {
                TrapPattern::CatchLogAndWrapRethrow
            }
        } else {
            return None;
        }
    } else if has_exact_silent_return(&body_joined) {
        if contains_log_call(&body_joined) {
            TrapPattern::CatchLogAndSwallow
        } else if is_broad {
            // Only flag silent fallback return on broad `except Exception:`, preserving narrow `except ValueError: return None`!
            TrapPattern::SilentFallbackReturn
        } else {
            return None;
        }
    } else if is_broad && contains_log_call(&body_joined) && !body_joined.contains("return") {
        TrapPattern::CatchLogAndSwallow
    } else {
        return None;
    };

    if matches!(pattern, TrapPattern::CatchLogAndRethrowSame)
        && has_following_catch_or_except_sibling(node)
    {
        // e.g. `except HTTPException: raise` before `except Exception as e:` prevents broad catch capture!
        return None;
    }

    Some(ExceptionTrapIr {
        span: node_span(node),
        try_span,
        pattern,
        caught_type: Some(header.to_string()),
        snippet: compact_snippet(text),
    })
}

fn has_following_catch_or_except_sibling(node: Node) -> bool {
    let mut next = node.next_named_sibling();
    while let Some(sib) = next {
        if matches!(sib.kind(), "except_clause" | "catch_clause") {
            return true;
        }
        next = sib.next_named_sibling();
    }
    false
}

fn inspect_go_trap(node: Node, source: &str) -> Option<ExceptionTrapIr> {
    let kind = node.kind();
    let text = node_text(node, source);
    let span = node_span(node);

    if kind == "if_statement" {
        let cond = node
            .child_by_field_name("condition")
            .map(|c| node_text(c, source))
            .unwrap_or("");
        if !cond.contains("err != nil") {
            return None;
        }
        let body = node
            .child_by_field_name("consequence")
            .map(|b| node_text(b, source))
            .unwrap_or("");
        let clean = strip_braces_and_comments(body);

        if contains_any(
            &clean,
            &[
                "panic(", "Fatal(", "Fatalf(", "Fatalln(", "os.Exit(", "http.Error(",
                "AbortWith", "t.Fatal", "b.Fatal",
            ],
        ) {
            return None;
        }

        let pattern = if clean.is_empty() {
            TrapPattern::EmptyCatch
        } else if !clean.contains("return") {
            if contains_log_call(&clean) {
                TrapPattern::CatchLogAndSwallow
            } else {
                return None;
            }
        } else {
            let ret_line = clean
                .lines()
                .rev()
                .map(str::trim)
                .find(|l| l.starts_with("return"))
                .unwrap_or("");
            let swallows = ret_line == "return nil"
                || ret_line.ends_with(", nil")
                || (!ret_line.contains("err")
                    && !ret_line.contains("Err")
                    && is_exact_silent_return_line(ret_line));
            if swallows {
                if contains_log_call(&clean) {
                    TrapPattern::CatchLogAndSwallow
                } else {
                    TrapPattern::SilentFallbackReturn
                }
            } else {
                return None;
            }
        };

        return Some(ExceptionTrapIr {
            span,
            try_span: None,
            pattern,
            caught_type: Some("err != nil".to_string()),
            snippet: compact_snippet(text),
        });
    }

    if matches!(kind, "assignment_statement" | "short_var_declaration") {
        return inspect_go_blank_assignment(node, source, span, text);
    }

    None
}

fn inspect_go_blank_assignment(
    node: Node,
    source: &str,
    span: Span,
    text: &str,
) -> Option<ExceptionTrapIr> {
    let lhs = node.child_by_field_name("left")?;
    let rhs = node.child_by_field_name("right")?;
    let mut l_cursor = lhs.walk();
    let lhs_items: Vec<&str> = lhs
        .named_children(&mut l_cursor)
        .map(|c| node_text(c, source).trim())
        .collect();
    if lhs_items.last() != Some(&"_") {
        return None;
    }

    let mut r_cursor = rhs.walk();
    let call_node = rhs
        .named_children(&mut r_cursor)
        .find(|c| c.kind() == "call_expression")?;

    // Single `_ = someCall()` explicitly discards the entire return value;
    // multi-value `v, _ := call()` may be `(v, ok bool)` (e.g. `m.Get(k)`, `sync.Map.Load(k)`),
    // so only flag multi-value trailing `_` when callee matches known error-returning packages/verbs!
    if lhs_items.len() >= 2 {
        let callee_txt = call_node
            .child_by_field_name("function")
            .map(|f| node_text(f, source).trim())
            .unwrap_or("");
        if !is_probable_go_error_call(callee_txt) {
            return None;
        }
    }

    Some(ExceptionTrapIr {
        span,
        try_span: None,
        pattern: TrapPattern::DiscardedResultOrError,
        caught_type: None,
        snippet: compact_snippet(text),
    })
}

fn is_probable_go_error_call(callee: &str) -> bool {
    let tail = callee.rsplit('.').next().unwrap_or(callee);
    // Explicitly exclude idiomatic Go `(val, ok bool)` lookup/map/sync methods!
    if matches!(
        tail,
        "Get"
            | "Load"
            | "LoadOrStore"
            | "LoadAndDelete"
            | "Lookup"
            | "Find"
            | "Pop"
            | "TryLock"
            | "TryRLock"
            | "Cut"
            | "CutPrefix"
            | "CutSuffix"
    ) || tail.starts_with("Lookup")
        || tail.starts_with("Try")
    {
        return false;
    }

    let err_pkgs = [
        "strconv.", "json.", "xml.", "yaml.", "os.", "io.", "ioutil.", "filepath.", "regexp.",
        "sql.", "http.", "net.", "fmt.Sscanf", "time.Parse", "url.Parse",
    ];
    if err_pkgs.iter().any(|p| callee.starts_with(p)) {
        return true;
    }

    let err_verbs = [
        "Parse", "Read", "Write", "Marshal", "Unmarshal", "Open", "Create", "Decode", "Encode",
        "Exec", "Query", "Save", "Update", "Delete", "Insert", "Send", "Dial", "Close",
    ];
    err_verbs.iter().any(|v| tail.starts_with(v))
}

fn inspect_rust_trap(node: Node, source: &str, in_test_context: bool) -> Option<ExceptionTrapIr> {
    let kind = node.kind();
    let text = node_text(node, source);
    let span = node_span(node);

    if kind == "let_declaration" && !in_test_context {
        let pat = node
            .child_by_field_name("pattern")
            .map(|p| node_text(p, source).trim())
            .unwrap_or("");
        let val_kind = node.child_by_field_name("value").map(|v| v.kind()).unwrap_or("");
        if pat == "_" && val_kind == "call_expression" {
            return Some(ExceptionTrapIr {
                span,
                try_span: None,
                pattern: TrapPattern::DiscardedResultOrError,
                caught_type: None,
                snippet: compact_snippet(text),
            });
        }
    }

    if kind == "match_arm" {
        let pat = node
            .child_by_field_name("pattern")
            .map(|p| node_text(p, source).trim())
            .unwrap_or("");
        let val = node
            .child_by_field_name("value")
            .map(|v| node_text(v, source).trim())
            .unwrap_or("");
        if pat.starts_with("Err(") {
            let stripped = strip_braces_and_comments(val);
            let pattern = if stripped.is_empty() || stripped == "()" {
                Some(TrapPattern::EmptyCatch)
            } else if matches!(
                stripped.as_str(),
                "Default::default()" | "None" | "Vec::new()" | "0" | "\"\"" | "false"
            ) {
                Some(TrapPattern::SilentFallbackReturn)
            } else {
                None
            }?;
            return Some(ExceptionTrapIr {
                span,
                try_span: None,
                pattern,
                caught_type: Some("Result::Err".to_string()),
                snippet: compact_snippet(text),
            });
        }
    }

    None
}

fn inspect_java_catch(node: Node, source: &str) -> Option<ExceptionTrapIr> {
    if node.kind() != "catch_clause" {
        return None;
    }
    let body_node = node.child_by_field_name("body")?;
    if has_conditional_throw_ast(body_node) {
        return None;
    }
    let body = node_text(body_node, source);
    let param_node = node
        .children(&mut node.walk())
        .find(|c| c.kind() == "catch_formal_parameter");
    let caught_var = param_node
        .and_then(|p| p.child_by_field_name("name"))
        .map(|n| node_text(n, source).trim().to_string());
    let param_text = param_node
        .map(|p| node_text(p, source).trim().to_string())
        .unwrap_or_default();
    let cleaned_type = param_text.trim_start_matches("final ").trim();
    let is_broad = cleaned_type.split('|').any(|part| {
        let first_tok = part.split_whitespace().next().unwrap_or("");
        matches!(first_tok, "Exception" | "Throwable" | "RuntimeException")
    });
    let try_span = node
        .parent()
        .filter(|p| p.kind().starts_with("try"))
        .map(node_span);
    let pattern = classify_brace_catch_body(body, caught_var.as_deref(), Some(is_broad))?;
    if matches!(pattern, TrapPattern::CatchLogAndRethrowSame)
        && has_following_catch_or_except_sibling(node)
    {
        return None;
    }

    Some(ExceptionTrapIr {
        span: node_span(node),
        try_span,
        pattern,
        caught_type: (!param_text.is_empty()).then_some(param_text),
        snippet: compact_snippet(node_text(node, source)),
    })
}

fn has_conditional_throw_ast(node: Node) -> bool {
    has_conditional_stmt_ast(node, "throw_statement")
}

fn has_conditional_stmt_ast(node: Node, stmt_kind: &str) -> bool {
    if node.kind() == "if_statement" && subtree_contains_kind(node, stmt_kind) {
        return true;
    }
    let mut c = node.walk();
    node.named_children(&mut c)
        .any(|ch| has_conditional_stmt_ast(ch, stmt_kind))
}

fn subtree_contains_kind(node: Node, target: &str) -> bool {
    if node.kind() == target {
        return true;
    }
    let mut c = node.walk();
    node.named_children(&mut c)
        .any(|ch| subtree_contains_kind(ch, target))
}

pub struct GuardInspectCtx<'a> {
    pub lang: Language,
    pub params: &'a [ParamIr],
    pub shadowed_names: &'a HashSet<String>,
    pub deserialized_inputs: &'a [String],
    pub ts_strict_null_checks: bool,
}

impl<'a> GuardInspectCtx<'a> {
    fn lookup_unshadowed_param(&self, expr: &str) -> Option<&'a ParamIr> {
        let root = extract_root_identifier(expr)?;
        if self.shadowed_names.contains(&root) || self.deserialized_inputs.contains(&root) {
            return None;
        }
        self.params.iter().find(|p| p.name == root)
    }
}

pub fn inspect_defensive_guard(
    ctx: &GuardInspectCtx<'_>,
    node: Node,
    source: &str,
) -> Option<DefensiveGuardIr> {
    match ctx.lang {
        Language::TypeScript | Language::JavaScript => inspect_ts_guard(ctx, node, source),
        Language::Python => inspect_py_guard(ctx, node, source),
        Language::Go => inspect_go_guard(ctx, node, source),
        Language::Rust => inspect_rust_guard(node, source),
        Language::Java => inspect_java_guard(ctx, node, source),
    }
}

fn inspect_ts_guard(
    ctx: &GuardInspectCtx<'_>,
    node: Node,
    source: &str,
) -> Option<DefensiveGuardIr> {
    let kind = node.kind();
    let text = node_text(node, source).trim();
    let span = node_span(node);

    if kind == "unary_expression" && text.starts_with("typeof ") {
        let arg = node
            .child_by_field_name("argument")
            .map(|a| node_text(a, source).trim())
            .unwrap_or("");
        let param = ctx.lookup_unshadowed_param(arg)?;
        if param.has_concrete_non_null_type && !param.is_nullable_or_union {
            // Note: in TS with `strictNullChecks: false`, `typeof null === 'object'`, so only mark proven L1 when strictNullChecks is verified!
            let proven = ctx.ts_strict_null_checks && arg == param.name;
            let snippet = node
                .parent()
                .filter(|p| p.kind() == "binary_expression")
                .map(|p| node_text(p, source))
                .unwrap_or(text);
            return Some(make_guard(
                span,
                GuardPattern::RuntimeTypeCheck,
                Some(arg.to_string()),
                proven,
                snippet,
            ));
        }
        return None;
    }

    if kind == "binary_expression" {
        let op = node
            .child_by_field_name("operator")
            .map(|o| node_text(o, source))
            .unwrap_or("");
        if matches!(op, "??" | "||") {
            let parent_same = node.parent().is_some_and(|p| {
                p.kind() == "binary_expression"
                    && p.child_by_field_name("operator")
                        .map(|o| node_text(o, source))
                        .is_some_and(|po| matches!(po, "??" | "||"))
            });
            if !parent_same {
                let lhs = node
                    .child_by_field_name("left")
                    .map(|l| node_text(l, source).trim())
                    .unwrap_or("");
                let deep = lhs
                    .replace("??", "|")
                    .split(['|', '&'])
                    .any(|seg| seg.matches("?.").count() >= 2);
                if deep {
                    let subj = extract_root_identifier(lhs);
                    if subj
                        .as_ref()
                        .is_some_and(|s| ctx.deserialized_inputs.contains(s))
                    {
                        return None;
                    }
                    return Some(make_guard(
                        span,
                        GuardPattern::SilentDefaultFallback,
                        subj,
                        false,
                        text,
                    ));
                }
            }
        }
    }

    if kind == "if_statement"
        && let Some(cond_node) = node.child_by_field_name("condition")
    {
        let cond = node_text(cond_node, source).trim();
        let analysis = analyze_null_condition_ast(ctx.lang, cond_node, ctx, source);
        if analysis.clause_count >= 2
            && analysis.null_clause_count >= 1
            && let Some(param_name) = analysis.first_concrete_param
        {
            return Some(make_guard(
                span,
                GuardPattern::RedundantNullCheck,
                Some(param_name),
                analysis.all_clauses_proven_bare_params,
                cond,
            ));
        }
    }
    None
}

fn inspect_py_guard(
    ctx: &GuardInspectCtx<'_>,
    node: Node,
    source: &str,
) -> Option<DefensiveGuardIr> {
    let kind = node.kind();
    let text = node_text(node, source).trim();
    let span = node_span(node);

    if kind == "call" {
        let fn_part = node
            .child_by_field_name("function")
            .map(|f| node_text(f, source).trim())
            .unwrap_or("");
        let args_node = node.child_by_field_name("arguments")?;
        let mut cursor = args_node.walk();
        let arg_nodes: Vec<Node> = args_node.named_children(&mut cursor).collect();

        if fn_part == "getattr" && arg_nodes.len() >= 3 {
            // Dynamic attribute reflection (`getattr(inv, field_name, "US")`) has NO static attribute equivalent — exempt!
            if arg_nodes[1].kind() != "string" {
                return None;
            }
            let first_arg = node_text(arg_nodes[0], source).trim();
            if extract_root_identifier(first_arg)
                .is_some_and(|r| ctx.deserialized_inputs.contains(&r))
            {
                return None;
            }
            // Without cross-file attribute certainty, literal `getattr(obj, "attr", default)` is max L2 (never L1 auto-rewrite).
            return Some(make_guard(
                span,
                GuardPattern::DynamicAttrLookupWithFallback,
                Some(first_arg.to_string()),
                false,
                text,
            ));
        }

        if fn_part == "isinstance" && arg_nodes.len() >= 2 {
            let first_arg = node_text(arg_nodes[0], source).trim();
            let param = ctx.lookup_unshadowed_param(first_arg)?;
            if param.has_concrete_non_null_type
                && !param.is_nullable_or_union
                && is_redundant_same_type_isinstance(param, arg_nodes[1], source)
            {
                return Some(make_guard(
                    span,
                    GuardPattern::RuntimeTypeCheck,
                    Some(first_arg.to_string()),
                    arg_nodes[0].kind() == "identifier" && first_arg == param.name,
                    text,
                ));
            }
        }
        return None;
    }

    if kind == "if_statement"
        && let Some(cond_node) = node.child_by_field_name("condition")
    {
        let cond = node_text(cond_node, source).trim();
        let analysis = analyze_null_condition_ast(Language::Python, cond_node, ctx, source);
        if analysis.null_clause_count >= 1
            && (analysis.clause_count >= 2 || has_exact_silent_return(text))
            && let Some(param_name) = analysis.first_concrete_param
        {
            return Some(make_guard(
                span,
                GuardPattern::RedundantNullCheck,
                Some(param_name),
                analysis.all_clauses_proven_bare_params,
                text.lines().next().unwrap_or(cond),
            ));
        }
    }
    None
}

/// Distinguishes redundant exact-type checks (`x: User` -> `isinstance(x, User)`) from legitimate
/// OOP/ABC subtype dispatch (`route: BaseRoute` -> `isinstance(route, APIRoute)`, `values: Mapping` -> `isinstance(values, FormData)`).
fn is_redundant_same_type_isinstance(param: &ParamIr, target_node: Node, source: &str) -> bool {
    if !matches!(target_node.kind(), "identifier" | "attribute") {
        return false;
    }
    let Some(raw_ty) = param.raw_type.as_deref() else {
        return false;
    };
    let base_head = raw_ty.split('[').next().unwrap_or(raw_ty).trim();
    let declared_short = base_head.rsplit('.').next().unwrap_or(base_head).trim();
    let checked_raw = node_text(target_node, source).trim();
    let checked_short = checked_raw.rsplit('.').next().unwrap_or(checked_raw).trim();
    if declared_short.is_empty() || checked_short.is_empty() {
        return false;
    }
    if declared_short == checked_short {
        return true;
    }
    matches!(
        declared_short.to_ascii_lowercase().as_str(),
        "list" | "dict" | "set" | "tuple" | "frozenset" | "type"
    ) && declared_short.eq_ignore_ascii_case(checked_short)
}

fn inspect_go_guard(
    ctx: &GuardInspectCtx<'_>,
    node: Node,
    source: &str,
) -> Option<DefensiveGuardIr> {
    if node.kind() != "if_statement" {
        return None;
    }
    let text = node_text(node, source).trim();
    let cond = node
        .child_by_field_name("condition")
        .map(|c| node_text(c, source).trim())
        .unwrap_or("");
    if !cond.contains("err")
        && cond.contains("== nil")
        && (cond.contains("||") || has_exact_silent_return(text))
    {
        let first_subj = cond.split("== nil").next().unwrap_or("").trim();
        let param = ctx.lookup_unshadowed_param(first_subj);
        // Soundness invariant: In Go, ANY expression `x == nil` that compiles MUST have a nilable type
        // (interface, pointer, slice, map, chan, func). Therefore `proven_non_null_param` is ALWAYS `false` (-> L2)!
        return Some(make_guard(
            node_span(node),
            GuardPattern::RedundantNullCheck,
            param.map(|p| p.name.clone()),
            false,
            text.lines().next().unwrap_or(cond),
        ));
    }
    None
}

fn inspect_rust_guard(node: Node, source: &str) -> Option<DefensiveGuardIr> {
    if node.kind() != "call_expression" {
        return None;
    }
    let text = node_text(node, source).trim();
    let callee = node
        .child_by_field_name("function")
        .map(|f| node_text(f, source).trim())
        .unwrap_or("");
    let args = node
        .child_by_field_name("arguments")
        .map(|a| node_text(a, source))
        .unwrap_or("");

    if callee.ends_with(".unwrap_or_else") && args.contains("|_|") {
        return Some(make_guard(
            node_span(node),
            GuardPattern::DefensiveCloneOrUnwrapDefault,
            None,
            false,
            text,
        ));
    }

    if let Some(receiver) = callee.strip_suffix(".unwrap_or_default") {
        // Distinguish standard `Option` idioms (`.get()`, `.nth()`, `.first()`, `.strip_prefix()`, `.ok()`)
        // from probable `Result`-swallowing `.unwrap_or_default()` (e.g. `.parse().unwrap_or_default()`).
        let option_producers = [
            ".get(",
            ".get_mut(",
            ".first(",
            ".last(",
            ".pop(",
            ".take(",
            ".replace(",
            ".flatten(",
            ".next(",
            ".nth(",
            ".find(",
            ".rfind(",
            ".strip_prefix(",
            ".strip_suffix(",
            ".cloned(",
            ".copied(",
            ".as_deref(",
            ".and_then(",
            ".map(",
            ".filter(",
            "child_by_field_name(",
            ".ok()",
            "var_os(",
            ".extension(",
            ".file_name(",
            ".to_str(",
            ".parent(",
        ];
        if option_producers.iter().any(|p| receiver.contains(p)) {
            return None;
        }
        return Some(make_guard(
            node_span(node),
            GuardPattern::DefensiveCloneOrUnwrapDefault,
            None,
            false,
            text,
        ));
    }

    None
}

fn inspect_java_guard(
    ctx: &GuardInspectCtx<'_>,
    node: Node,
    source: &str,
) -> Option<DefensiveGuardIr> {
    if node.kind() != "if_statement" {
        return None;
    }
    let text = node_text(node, source).trim();
    let cond_node = node.child_by_field_name("condition")?;
    let cond = node_text(cond_node, source).trim();
    let analysis = analyze_null_condition_ast(Language::Java, cond_node, ctx, source);
    if analysis.null_clause_count >= 2
        || (analysis.null_clause_count >= 1 && has_exact_silent_return(text))
    {
        let proven =
            analysis.all_clauses_proven_bare_params && analysis.first_concrete_param.is_some();
        let subj = analysis.first_concrete_param.or(analysis.first_any_root);
        return Some(make_guard(
            node_span(node),
            GuardPattern::RedundantNullCheck,
            subj,
            proven,
            cond,
        ));
    }
    None
}

struct NullCondAnalysis {
    clause_count: usize,
    null_clause_count: usize,
    first_concrete_param: Option<String>,
    first_any_root: Option<String>,
    all_clauses_proven_bare_params: bool,
}

fn analyze_null_condition_ast(
    lang: Language,
    cond_node: Node,
    ctx: &GuardInspectCtx<'_>,
    source: &str,
) -> NullCondAnalysis {
    let mut clauses = Vec::new();
    flatten_boolean_clauses(lang, cond_node, source, &mut clauses);

    let mut null_clause_count = 0usize;
    let mut first_concrete_param: Option<String> = None;
    let mut first_any_root: Option<String> = None;
    let mut all_proven = !clauses.is_empty();

    for clause in &clauses {
        if let Some(op_node) = extract_null_compared_operand(lang, *clause, source) {
            null_clause_count += 1;
            let op_txt = node_text(op_node, source).trim();
            if first_any_root.is_none() {
                first_any_root = extract_root_identifier(op_txt);
            }

            if op_node.kind() == "identifier"
                && let Some(param) = ctx.lookup_unshadowed_param(op_txt)
            {
                if param.is_nullable_or_union {
                    all_proven = false;
                } else {
                    let param_ok_for_lang = match lang {
                        Language::Python => param.has_concrete_non_null_type,
                        _ => true,
                    };
                    if param_ok_for_lang && first_concrete_param.is_none() {
                        first_concrete_param = Some(param.name.clone());
                    }
                    let strict_ok = !matches!(lang, Language::TypeScript | Language::JavaScript)
                        || ctx.ts_strict_null_checks;
                    if !param.has_concrete_non_null_type || !strict_ok {
                        all_proven = false;
                    }
                }
            } else {
                all_proven = false;
            }
        } else {
            all_proven = false;
        }
    }

    let all_clauses_proven_bare_params = all_proven && first_concrete_param.is_some();
    NullCondAnalysis {
        clause_count: clauses.len(),
        null_clause_count,
        first_concrete_param,
        first_any_root,
        all_clauses_proven_bare_params,
    }
}

fn flatten_boolean_clauses<'a>(
    lang: Language,
    mut node: Node<'a>,
    source: &str,
    out: &mut Vec<Node<'a>>,
) {
    while node.kind() == "parenthesized_expression" {
        if let Some(inner) = node.named_child(0) {
            node = inner;
        } else {
            break;
        }
    }
    let is_bool_comb = match lang {
        Language::Python => {
            node.kind() == "boolean_operator"
                && node
                    .child_by_field_name("operator")
                    .is_some_and(|o| matches!(node_text(o, source).trim(), "or" | "and"))
        }
        _ => {
            node.kind() == "binary_expression"
                && node
                    .child_by_field_name("operator")
                    .is_some_and(|o| matches!(node_text(o, source).trim(), "||" | "&&"))
        }
    };
    if is_bool_comb
        && let (Some(left), Some(right)) = (
            node.child_by_field_name("left"),
            node.child_by_field_name("right"),
        )
    {
        flatten_boolean_clauses(lang, left, source, out);
        flatten_boolean_clauses(lang, right, source, out);
        return;
    }
    out.push(node);
}

fn extract_null_compared_operand<'a>(
    lang: Language,
    mut clause: Node<'a>,
    source: &str,
) -> Option<Node<'a>> {
    while clause.kind() == "parenthesized_expression" {
        clause = clause.named_child(0)?;
    }
    match lang {
        Language::Python => {
            if clause.kind() != "comparison_operator" || clause.named_child_count() != 2 {
                return None;
            }
            let txt = node_text(clause, source);
            let rhs = clause.named_child(1)?;
            if node_text(rhs, source).trim() == "None" && txt.contains(" is ") {
                clause.named_child(0)
            } else {
                None
            }
        }
        Language::TypeScript | Language::JavaScript => {
            if clause.kind() != "binary_expression" {
                return None;
            }
            let op = clause.child_by_field_name("operator")?;
            if !matches!(node_text(op, source).trim(), "===" | "!==" | "==" | "!=") {
                return None;
            }
            let left = clause.child_by_field_name("left")?;
            let right = clause.child_by_field_name("right")?;
            let ltxt = node_text(left, source).trim();
            let rtxt = node_text(right, source).trim();
            if matches!(rtxt, "null" | "undefined") {
                Some(left)
            } else if matches!(ltxt, "null" | "undefined") {
                Some(right)
            } else {
                None
            }
        }
        Language::Java => {
            if clause.kind() != "binary_expression" {
                return None;
            }
            let op = clause.child_by_field_name("operator")?;
            if !matches!(node_text(op, source).trim(), "==" | "!=") {
                return None;
            }
            let left = clause.child_by_field_name("left")?;
            let right = clause.child_by_field_name("right")?;
            if node_text(right, source).trim() == "null" {
                Some(left)
            } else if node_text(left, source).trim() == "null" {
                Some(right)
            } else {
                None
            }
        }
        _ => None,
    }
}

pub fn inspect_type_escape(
    lang: Language,
    node: Node,
    source: &str,
    in_test_context: bool,
) -> Option<TypeEscapeIr> {
    if in_test_context {
        return None;
    }
    let kind = node.kind();
    let text = node_text(node, source).trim();
    let span = node_span(node);

    match lang {
        Language::TypeScript | Language::JavaScript => {
            if kind == "as_expression"
                && (text.ends_with("as any") || text.contains("as unknown as"))
            {
                return Some(make_escape(span, "ts_type_assertion_escape", false, text));
            }
            if kind == "non_null_expression"
                && node.parent().is_none_or(|p| p.kind() != "non_null_expression")
                && (text.matches('!').count() >= 2
                    || node.parent().is_some_and(|p| p.kind() == "member_expression"))
            {
                return Some(make_escape(span, "ts_non_null_assertion", false, text));
            }
            if is_comment_node(kind) {
                if text.contains("@ts-ignore")
                    || text.contains("@ts-expect-error")
                    || text.contains("@ts-nocheck")
                {
                    return Some(make_escape(span, "ts_compiler_suppression", false, text));
                }
                let inner = text
                    .trim_start_matches("//")
                    .trim_start_matches("/*")
                    .trim_end_matches("*/")
                    .trim();
                if inner == "eslint-disable" {
                    return Some(make_escape(span, "ts_blanket_lint_disable", false, text));
                }
            }
            None
        }
        Language::Python => {
            if is_comment_node(kind)
                && let Some(idx) = text.find("type: ignore")
                && !text[idx..].contains('[')
            {
                return Some(make_escape(span, "python_type_ignore", false, text));
            }
            None
        }
        Language::Go => {
            if kind == "type_assertion_expression"
                && (text.ends_with(".(interface{})") || text.ends_with(".(any)"))
            {
                return Some(make_escape(span, "go_empty_interface_cast", false, text));
            }
            None
        }
        Language::Rust => {
            if kind == "attribute_item"
                && text.starts_with("#[allow(")
                && contains_any(text, &["dead_code", "unused", "clippy::all"])
            {
                return Some(make_escape(span, "rust_blanket_allow_attr", false, text));
            }
            if kind == "call_expression" && !in_test_context {
                let callee = node
                    .child_by_field_name("function")
                    .map(|f| node_text(f, source))
                    .unwrap_or("");
                if callee.ends_with(".unwrap") {
                    return Some(make_escape(span, "rust_unchecked_unwrap", true, text));
                }
            }
            if kind == "unsafe_block" {
                return Some(make_escape(span, "rust_unsafe_block", true, text));
            }
            None
        }
        Language::Java => {
            if matches!(kind, "annotation" | "marker_annotation")
                && text.starts_with("@SuppressWarnings")
                && contains_any(text, &["unchecked", "rawtypes", "all"])
            {
                return Some(make_escape(span, "java_warning_suppression", false, text));
            }
            None
        }
    }
}

fn classify_brace_catch_body(
    body: &str,
    caught_var: Option<&str>,
    is_broad_java: Option<bool>,
) -> Option<TrapPattern> {
    let clean = strip_braces_and_comments(body);
    if clean.is_empty() {
        return Some(TrapPattern::EmptyCatch);
    }

    let rethrows = clean
        .lines()
        .any(|l| l.trim().starts_with("throw ") || l.trim() == "throw;");
    let logs = contains_log_call(&clean);

    if rethrows {
        if !logs {
            return None;
        }
        let throws_same = caught_var.is_some_and(|v| {
            clean
                .lines()
                .any(|l| l.trim() == format!("throw {v};") || l.trim() == format!("throw {v}"))
        });
        return Some(if throws_same {
            TrapPattern::CatchLogAndRethrowSame
        } else {
            TrapPattern::CatchLogAndWrapRethrow
        });
    }

    if has_exact_silent_return(&clean) {
        if logs {
            return Some(TrapPattern::CatchLogAndSwallow);
        }
        if is_broad_java == Some(false) {
            // Narrow checked/specific Java exception (`catch (NumberFormatException e) { return Optional.empty(); }`)
            return None;
        }
        return Some(TrapPattern::SilentFallbackReturn);
    }

    if logs && !clean.contains("return") {
        return Some(TrapPattern::CatchLogAndSwallow);
    }

    if is_broad_java == Some(true) && clean.lines().count() <= 2 {
        return Some(TrapPattern::BroadExceptionCapture);
    }

    None
}

/// Token-exact silent return check: matches `return 0;` or `return None` WITHOUT falsely matching
/// `return 0x10`, `return 0.5`, or `return None_handler()`.
fn has_exact_silent_return(clean_body: &str) -> bool {
    clean_body.lines().any(is_exact_silent_return_line)
}

fn is_exact_silent_return_line(line: &str) -> bool {
    let trimmed = line.trim().trim_end_matches(';').trim();
    if trimmed == "return" {
        return true;
    }
    let Some(expr) = trimmed.strip_prefix("return") else {
        return false;
    };
    if !expr.starts_with(char::is_whitespace) {
        return false;
    }
    let val = expr.trim();
    matches!(
        val,
        "null"
            | "undefined"
            | "[]"
            | "{}"
            | "false"
            | "\"\""
            | "''"
            | "0"
            | "0.0"
            | "None"
            | "False"
            | "nil"
            | "Optional.empty()"
            | "Collections.emptyList()"
            | "Collections.emptyMap()"
            | "Collections.emptySet()"
    )
}

pub fn extract_root_identifier(expr: &str) -> Option<String> {
    let trimmed = expr
        .trim()
        .trim_start_matches('!')
        .trim_start_matches('(')
        .trim_start_matches('&')
        .trim_start_matches('*')
        .trim();
    let ident: String = trimmed
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '$')
        .collect();
    if ident.is_empty() || ident.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        None
    } else {
        Some(ident)
    }
}

pub fn strip_braces_and_comments(body: &str) -> String {
    body.trim()
        .trim_start_matches('{')
        .trim_end_matches('}')
        .lines()
        .map(str::trim)
        .filter(|l| {
            !l.is_empty()
                && !l.starts_with("//")
                && !l.starts_with("/*")
                && !l.starts_with('*')
                && !l.starts_with('#')
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn contains_log_call(text: &str) -> bool {
    contains_any(
        text,
        &[
            "console.error",
            "console.warn",
            "console.log",
            "logger.",
            "logging.",
            "print(",
            "log.Print",
            "log.Error",
            "log.Warn",
            "slog.",
            "eprintln!",
            "tracing::",
            "printStackTrace",
            "System.err",
            "log.error",
            "log.warn",
        ],
    )
}

pub fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| haystack.contains(n))
}

pub fn node_span(node: Node) -> Span {
    Span::new(node.start_position().row + 1, node.end_position().row + 1)
}

pub fn node_text<'a>(node: Node, source: &'a str) -> &'a str {
    source.get(node.byte_range()).unwrap_or("")
}

pub fn compact_snippet(raw: &str) -> String {
    let collapsed: String = raw
        .lines()
        .take(4)
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if collapsed.chars().count() > MAX_SNIPPET_CHARS {
        let mut truncated: String = collapsed.chars().take(TRUNCATED_SNIPPET_CHARS).collect();
        truncated.push_str("...");
        truncated
    } else {
        collapsed
    }
}
