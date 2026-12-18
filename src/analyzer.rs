use crate::git_diff::DiffScope;
use crate::ir::{
    AnalysisSummary, BoundaryKind, CallSiteIr, CommentIr, DefensiveGuardIr, EvidenceFinding,
    EvidenceReport, FileFindingCount, FileIr, FindingKind, FunctionIr, GuardPattern, Language,
    SkippedFile, Span, SurgeryTier, TrapPattern, TrustContext,
};
use serde_json::json;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

pub const PHILOSOPHY: &str = "Parse at the boundary. Trust the core. Cut everything else.";
const MAX_FUNCTION_LINES: usize = 55;
const MAX_CYCLOMATIC_COMPLEXITY: usize = 12;
const MAX_NESTING_DEPTH: usize = 4;
const MAX_FUNCTION_PARAMS: usize = 5;
const MAX_NARRATING_COMMENT_WORDS: usize = 14;
const CLICHE_NARRATION_MIN_OVERLAP: f64 = 0.4;
const LEXICAL_RESTATEMENT_MIN_OVERLAP: f64 = 0.80;
const MIN_STEM_MATCH_RATIO_PCT: usize = 65;

pub fn analyze_files(
    files: &[FileIr],
    skipped: Vec<SkippedFile>,
    skipped_generated: usize,
    scope_label: &str,
    diff_filter: Option<&DiffScope>,
) -> EvidenceReport {
    let graph = CallGraph::build(files);
    let mut findings = Vec::new();

    for file in files {
        analyze_single_file(file, &graph, diff_filter, &mut findings);
    }

    detect_premature_type_abstractions(files, diff_filter, &mut findings);
    detect_ast_clones(files, diff_filter, &mut findings);

    // Deterministic global sort BEFORE assigning `OCC-001..OCC-NNN` IDs!
    findings.sort_by(|a, b| {
        a.file
            .cmp(&b.file)
            .then_with(|| a.span.cmp(&b.span))
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.tier.cmp(&b.tier))
            .then_with(|| a.summary.cmp(&b.summary))
    });
    for (idx, finding) in findings.iter_mut().enumerate() {
        finding.id = format!("OCC-{:03}", idx + 1);
    }

    let summary = summarize(files, skipped, skipped_generated, &findings);
    EvidenceReport {
        philosophy: PHILOSOPHY,
        scope: scope_label.to_string(),
        summary,
        findings,
    }
}

fn in_diff_scope(file_path: &str, span: &Span, diff_filter: Option<&DiffScope>) -> bool {
    match diff_filter {
        None => true,
        Some(d) => d.file_overlaps(file_path, span),
    }
}

fn analyze_single_file(
    file: &FileIr,
    graph: &CallGraph<'_>,
    diff_filter: Option<&DiffScope>,
    findings: &mut Vec<EvidenceFinding>,
) {
    for esc in &file.file_level_escapes {
        if !in_diff_scope(&file.path, &esc.span, diff_filter) {
            continue;
        }
        let tier = if esc.is_unsafe_or_structural {
            SurgeryTier::L2
        } else {
            SurgeryTier::L1
        };
        findings.push(EvidenceFinding {
            id: String::new(),
            tier,
            kind: FindingKind::TypeEscape,
            file: file.path.clone(),
            language: file.language,
            function: None,
            span: esc.span.clone(),
            summary: format!("Type-system escape `{}` bypasses static guarantees", esc.kind),
            evidence: json!({ "escape_kind": esc.kind }),
            trust_context: None,
            snippet: esc.snippet.clone(),
        });
    }

    if !crate::parser::is_test_path(&file.path) {
        for comment in &file.comments {
            if !in_diff_scope(&file.path, &comment.span, diff_filter) {
                continue;
            }
            if let Some((overlap, reason)) = detect_narrating_comment(file.language, comment) {
                findings.push(EvidenceFinding {
                    id: String::new(),
                    tier: SurgeryTier::L1,
                    kind: FindingKind::NarratingComment,
                    file: file.path.clone(),
                    language: file.language,
                    function: None,
                    span: comment.span.clone(),
                    summary: format!("Code-narrating comment restates syntax ({reason})"),
                    evidence: json!({
                        "reason": reason,
                        "token_overlap_with_code": (overlap * 100.0).round() / 100.0,
                        "adjacent_code": comment.adjacent_code,
                    }),
                    trust_context: None,
                    snippet: comment.text.clone(),
                });
            }
        }
    }

    for func in &file.functions {
        analyze_function(file, func, graph, diff_filter, findings);
    }
}

fn analyze_function(
    file: &FileIr,
    func: &FunctionIr,
    graph: &CallGraph<'_>,
    diff_filter: Option<&DiffScope>,
    findings: &mut Vec<EvidenceFinding>,
) {
    let trust = graph.trust_context_for(func);
    let is_hard_entry = func.direct_boundaries.iter().any(|b| {
        matches!(
            b,
            BoundaryKind::HttpOrRpcHandler | BoundaryKind::CliEntrypoint
        )
    });

    emit_function_traps(file, func, &trust, is_hard_entry, diff_filter, findings);
    emit_function_guards(file, func, &trust, is_hard_entry, diff_filter, findings);
    emit_function_escapes_and_wrappers(file, func, &trust, is_hard_entry, graph, diff_filter, findings);
    emit_function_bloat_and_noise(file, func, &trust, diff_filter, findings);
}

fn emit_function_traps(
    file: &FileIr,
    func: &FunctionIr,
    trust: &TrustContext,
    is_hard_entry: bool,
    diff_filter: Option<&DiffScope>,
    findings: &mut Vec<EvidenceFinding>,
) {
    for trap in &func.exception_traps {
        if !in_diff_scope(&file.path, &trap.span, diff_filter) {
            continue;
        }
        let wraps_local_io = trap
            .try_span
            .as_ref()
            .is_some_and(|ts| func.io_call_spans.iter().any(|io| ts.contains_span(io)));

        // Hard HTTP/CLI entrypoints legitimately translate outward errors unless empty/discarded/redundant-rethrow.
        if is_hard_entry
            && !matches!(
                trap.pattern,
                TrapPattern::EmptyCatch
                    | TrapPattern::CatchLogAndRethrowSame
                    | TrapPattern::DiscardedResultOrError
            )
        {
            continue;
        }

        // If a non-entrypoint function wraps an I/O call (`fetch`, `JSON.parse`) in `catch { return [] }`,
        // keep it visible as an `L2` review candidate tagged `at_io_boundary: true` rather than silently dropping it!
        let tier = if wraps_local_io {
            SurgeryTier::L2
        } else {
            match trap.pattern {
                TrapPattern::CatchLogAndRethrowSame => SurgeryTier::L1,
                _ => SurgeryTier::L2,
            }
        };

        findings.push(EvidenceFinding {
            id: String::new(),
            tier,
            kind: FindingKind::SwallowedException,
            file: file.path.clone(),
            language: file.language,
            function: Some(func.name.clone()),
            span: trap.span.clone(),
            summary: format!(
                "Paranoid or error-masking exception handling (`{:?}`) in `{}`",
                trap.pattern, func.name
            ),
            evidence: json!({
                "pattern": trap.pattern,
                "caught_type": trap.caught_type,
                "at_io_boundary": wraps_local_io,
                "boundary_distance": trust.boundary_distance,
            }),
            trust_context: Some(trust.clone()),
            snippet: trap.snippet.clone(),
        });
    }
}

fn emit_function_guards(
    file: &FileIr,
    func: &FunctionIr,
    trust: &TrustContext,
    is_hard_entry: bool,
    diff_filter: Option<&DiffScope>,
    findings: &mut Vec<EvidenceFinding>,
) {
    for guard in &func.defensive_guards {
        if !in_diff_scope(&file.path, &guard.span, diff_filter) {
            continue;
        }
        let Some(tier) = gate_and_tier_guard(is_hard_entry, func, trust, guard) else {
            continue;
        };
        findings.push(EvidenceFinding {
            id: String::new(),
            tier,
            kind: FindingKind::ParanoidInternalGuard,
            file: file.path.clone(),
            language: file.language,
            function: Some(func.name.clone()),
            span: guard.span.clone(),
            summary: format!(
                "Over-defensive internal guard (`{:?}`) inside `{}`",
                guard.pattern, func.name
            ),
            evidence: json!({
                "pattern": guard.pattern,
                "subject": guard.subject,
                "proven_non_null_param": guard.proven_non_null_param,
                "boundary_distance": trust.boundary_distance,
                "nearest_root_kind": trust.nearest_root_kind,
            }),
            trust_context: Some(trust.clone()),
            snippet: guard.snippet.clone(),
        });
    }

    if file.language == Language::Rust && !is_hard_entry && !func.in_test_context {
        let clone_calls = func
            .calls
            .iter()
            .filter(|c| c.callee_short == "clone")
            .count();
        if clone_calls >= 3 && in_diff_scope(&file.path, &func.span, diff_filter) {
            findings.push(EvidenceFinding {
                id: String::new(),
                tier: SurgeryTier::L2,
                kind: FindingKind::ParanoidInternalGuard,
                file: file.path.clone(),
                language: file.language,
                function: Some(func.name.clone()),
                span: func.span.clone(),
                summary: format!(
                    "Borrow-checker avoidance: {} `.clone()` calls inside `{}`",
                    clone_calls, func.name
                ),
                evidence: json!({
                    "pattern": "excessive_clone_calls",
                    "clone_count": clone_calls,
                }),
                trust_context: Some(trust.clone()),
                snippet: format!("fn {} (...) [{} .clone() calls]", func.name, clone_calls),
            });
        }
    }
}

fn emit_function_escapes_and_wrappers(
    file: &FileIr,
    func: &FunctionIr,
    trust: &TrustContext,
    is_hard_entry: bool,
    graph: &CallGraph<'_>,
    diff_filter: Option<&DiffScope>,
    findings: &mut Vec<EvidenceFinding>,
) {
    for esc in &func.type_escapes {
        if !in_diff_scope(&file.path, &esc.span, diff_filter) {
            continue;
        }
        let tier = if esc.is_unsafe_or_structural {
            SurgeryTier::L2
        } else {
            SurgeryTier::L1
        };
        findings.push(EvidenceFinding {
            id: String::new(),
            tier,
            kind: FindingKind::TypeEscape,
            file: file.path.clone(),
            language: file.language,
            function: Some(func.name.clone()),
            span: esc.span.clone(),
            summary: format!("Type-system escape (`{}`) inside `{}`", esc.kind, func.name),
            evidence: json!({ "escape_kind": esc.kind }),
            trust_context: Some(trust.clone()),
            snippet: esc.snippet.clone(),
        });
    }

    if !func.is_exported
        && func.is_private_member
        && !func.is_trait_impl
        && !func.in_test_context
        && !func.has_decorators_or_modifiers
        && !is_hard_entry
        && !graph.is_callback_referenced(&func.name)
        && let Some(target_callee) = &func.forwards_directly_to
        && target_callee != &func.name
        && graph.has_project_definition(file.language, target_callee)
    {
        let newly_added_ok =
            diff_filter.is_none_or(|d| d.is_span_newly_added(&file.path, &func.span));
        // Over-approximate L1 safety gate: `trust.total_call_sites` comes from pruned BFS edges,
        // so we MUST also prove unpruned short-name call count == 1, unique symbol definition == 1,
        // and total lexical identifier mentions across same-language ASTs == 2 (1 def + 1 call)!
        if trust.total_call_sites == 1
            && graph.raw_short_call_count(file.language, &func.name) == 1
            && graph.raw_short_def_count(file.language, &func.name) == 1
            && graph.global_ident_mention_count(file.language, &func.name) == 2
            && newly_added_ok
            && in_diff_scope(&file.path, &func.span, diff_filter)
        {
            findings.push(EvidenceFinding {
                id: String::new(),
                tier: SurgeryTier::L1,
                kind: FindingKind::SingleUseWrapper,
                file: file.path.clone(),
                language: file.language,
                function: Some(func.name.clone()),
                span: func.span.clone(),
                summary: format!(
                    "Premature indirection: `{}` purely forwards to `{}` (1 call site)",
                    func.name, target_callee
                ),
                evidence: json!({
                    "wrapper_kind": "pass_through_function",
                    "forwards_to": target_callee,
                    "total_call_sites": trust.total_call_sites,
                    "callers": trust.internal_callers,
                }),
                trust_context: Some(trust.clone()),
                snippet: format!("{} -> {}", func.name, target_callee),
            });
        }
    }
}

fn emit_function_bloat_and_noise(
    file: &FileIr,
    func: &FunctionIr,
    trust: &TrustContext,
    diff_filter: Option<&DiffScope>,
    findings: &mut Vec<EvidenceFinding>,
) {
    let line_count = func.span.line_count();
    let cyclomatic = 1 + func.branch_count;
    let is_linear_test = func.in_test_context && cyclomatic <= 4;

    if !is_linear_test
        && (line_count > MAX_FUNCTION_LINES
            || cyclomatic > MAX_CYCLOMATIC_COMPLEXITY
            || func.max_nesting_depth > MAX_NESTING_DEPTH
            || func.params.len() > MAX_FUNCTION_PARAMS)
        && in_diff_scope(&file.path, &func.span, diff_filter)
    {
        findings.push(EvidenceFinding {
            id: String::new(),
            tier: SurgeryTier::L2,
            kind: FindingKind::BloatedFunction,
            file: file.path.clone(),
            language: file.language,
            function: Some(func.name.clone()),
            span: func.span.clone(),
            summary: format!(
                "Bloated function `{}` ({} lines, complexity {}, max nesting {}, {} params)",
                func.name,
                line_count,
                cyclomatic,
                func.max_nesting_depth,
                func.params.len()
            ),
            evidence: json!({
                "line_count": line_count,
                "cyclomatic_complexity": cyclomatic,
                "max_nesting_depth": func.max_nesting_depth,
                "param_count": func.params.len(),
            }),
            trust_context: Some(trust.clone()),
            snippet: format!("fn {} ({} lines)", func.name, line_count),
        });
    }

    for verbose in &func.verbose_identifiers {
        if !in_diff_scope(&file.path, &verbose.span, diff_filter) {
            continue;
        }
        findings.push(EvidenceFinding {
            id: String::new(),
            tier: SurgeryTier::L1,
            kind: FindingKind::VerboseOrMagicNoise,
            file: file.path.clone(),
            language: file.language,
            function: Some(func.name.clone()),
            span: verbose.span.clone(),
            summary: format!(
                "Overly verbose identifier `{}` ({} chars, {} segments)",
                verbose.name,
                verbose.name.len(),
                verbose.word_segments
            ),
            evidence: json!({
                "noise_type": "verbose_identifier",
                "identifier": verbose.name,
                "length": verbose.name.len(),
                "word_segments": verbose.word_segments,
            }),
            trust_context: None,
            snippet: verbose.name.clone(),
        });
    }

    for magic in &func.magic_literals {
        if !in_diff_scope(&file.path, &magic.span, diff_filter) {
            continue;
        }
        findings.push(EvidenceFinding {
            id: String::new(),
            tier: SurgeryTier::L1,
            kind: FindingKind::VerboseOrMagicNoise,
            file: file.path.clone(),
            language: file.language,
            function: Some(func.name.clone()),
            span: magic.span.clone(),
            summary: format!(
                "Unexplained magic literal `{}` inside `{}`",
                magic.value, func.name
            ),
            evidence: json!({
                "noise_type": "magic_literal",
                "value": magic.value,
                "context": magic.context,
            }),
            trust_context: None,
            snippet: magic.context.clone(),
        });
    }
}

/// Soundness-first distance & type-proof tiering:
/// - Hard HTTP/CLI entry (`distance == 0`): exempt parameter validation.
/// - Exported Public API surface (`public_api_distance == 0`, no internal hard caller):
///   - Optional property-chain fallbacks (`a?.b?.c ?? ''`): exempt (external callers may omit optional fields).
///   - Explicit parameter null/runtime-type checks on concrete typed signatures: `L2` (never `L1` auto-delete on public surface).
/// - Internal call graph:
///   - `L1` ONLY when `guard.proven_non_null_param == true` AND the function has known internal callers / positive boundary distance!
///   - Unknown distance (`boundary_distance == None` with 0 known callers) or unproven field nullability ALWAYS downgrades to `L2`!
fn gate_and_tier_guard(
    is_hard_entry: bool,
    func: &FunctionIr,
    trust: &TrustContext,
    guard: &DefensiveGuardIr,
) -> Option<SurgeryTier> {
    if is_hard_entry || trust.hard_boundary_distance == Some(0) {
        return None;
    }

    // Parse at the boundary: validating raw input passed to deserialization or untrusted values
    // returned by an I/O / deserialization call is legitimate boundary parsing even inside private helpers.
    if guard
        .subject
        .as_deref()
        .is_some_and(|subj| func.deserialized_inputs.iter().any(|d| d == subj))
    {
        return None;
    }

    let is_top_public_surface =
        trust.public_api_distance == Some(0) && trust.hard_boundary_distance.is_none();

    if is_top_public_surface {
        if matches!(guard.pattern, GuardPattern::SilentDefaultFallback) {
            return None;
        }
        let targets_concrete_param = guard.subject.as_deref().is_some_and(|subj| {
            func.params
                .iter()
                .any(|p| p.name == subj && p.has_concrete_non_null_type && !p.is_nullable_or_union)
        });
        return if guard.proven_non_null_param || targets_concrete_param {
            Some(SurgeryTier::L2)
        } else {
            None
        };
    }

    let reachable_internal_core = trust.hard_boundary_distance.is_some_and(|d| d >= 1)
        || trust.public_api_distance.is_some_and(|d| d >= 1)
        || !trust.internal_callers.is_empty();

    if guard.proven_non_null_param && reachable_internal_core {
        Some(SurgeryTier::L1)
    } else {
        Some(SurgeryTier::L2)
    }
}

fn detect_premature_type_abstractions(
    files: &[FileIr],
    diff_filter: Option<&DiffScope>,
    findings: &mut Vec<EvidenceFinding>,
) {
    let mut go_method_receivers: HashMap<&str, HashSet<&str>> = HashMap::new();
    for file in files.iter().filter(|f| f.language == Language::Go) {
        for func in &file.functions {
            if let Some(recv) = func.enclosing_type.as_deref() {
                go_method_receivers
                    .entry(func.name.as_str())
                    .or_default()
                    .insert(recv);
            }
        }
    }

    for file in files.iter().filter(|f| f.language == Language::Go) {
        for td in &file.type_decls {
            if !td.is_interface || td.is_exported || td.method_names.len() != 1 {
                continue;
            }
            if diff_filter.is_some_and(|d| !d.is_span_newly_added(&file.path, &td.span)) {
                continue;
            }
            let only_method = td.method_names[0].as_str();
            let impl_count = go_method_receivers
                .get(only_method)
                .map_or(0, HashSet::len);
            if impl_count == 1 {
                findings.push(EvidenceFinding {
                    id: String::new(),
                    tier: SurgeryTier::L2,
                    kind: FindingKind::SingleUseWrapper,
                    file: file.path.clone(),
                    language: Language::Go,
                    function: None,
                    span: td.span.clone(),
                    summary: format!(
                        "Single-implementation 1-method Go interface `{}` (`{}` implemented by 1 struct)",
                        td.name, only_method
                    ),
                    evidence: json!({
                        "wrapper_kind": "go_single_impl_interface",
                        "interface": td.name,
                        "method": only_method,
                        "implementor_count": impl_count,
                    }),
                    trust_context: None,
                    snippet: format!("type {} interface {{ {}(...) }}", td.name, only_method),
                });
            }
        }
    }

    let mut iface_implementors: HashMap<(Language, &str), Vec<&str>> = HashMap::new();
    for file in files
        .iter()
        .filter(|f| matches!(f.language, Language::Java | Language::TypeScript))
    {
        for td in &file.type_decls {
            if !td.is_interface {
                for iface in &td.implemented_interfaces {
                    iface_implementors
                        .entry((file.language, iface.as_str()))
                        .or_default()
                        .push(td.name.as_str());
                }
            }
        }
    }

    for file in files
        .iter()
        .filter(|f| matches!(f.language, Language::Java | Language::TypeScript))
    {
        for td in &file.type_decls {
            if !td.is_interface || td.method_names.is_empty() || td.method_names.len() > 2 {
                continue;
            }
            if diff_filter.is_some_and(|d| !d.is_span_newly_added(&file.path, &td.span)) {
                continue;
            }
            if let Some(impls) = iface_implementors.get(&(file.language, td.name.as_str()))
                && impls.len() == 1
                && impls[0].ends_with("Impl")
            {
                findings.push(EvidenceFinding {
                    id: String::new(),
                    tier: SurgeryTier::L2,
                    kind: FindingKind::SingleUseWrapper,
                    file: file.path.clone(),
                    language: file.language,
                    function: None,
                    span: td.span.clone(),
                    summary: format!(
                        "Premature Interface+Impl ceremony: `{}` has single implementor `{}`",
                        td.name, impls[0]
                    ),
                    evidence: json!({
                        "wrapper_kind": "single_impl_interface_ceremony",
                        "interface": td.name,
                        "only_implementor": impls[0],
                    }),
                    trust_context: None,
                    snippet: format!("interface {} -> class {}", td.name, impls[0]),
                });
            }
        }
    }
}

struct CloneEntry<'a> {
    file: &'a str,
    lang: Language,
    func: &'a str,
    span: Span,
    node_count: usize,
    preview: &'a str,
}

fn detect_ast_clones(
    files: &[FileIr],
    diff_filter: Option<&DiffScope>,
    findings: &mut Vec<EvidenceFinding>,
) {
    let mut buckets: HashMap<(Language, u64), Vec<CloneEntry<'_>>> = HashMap::new();
    for file in files {
        for func in &file.functions {
            if func.in_test_context {
                continue;
            }
            for sub in &func.subtree_hashes {
                buckets
                    .entry((file.language, sub.structural_hash))
                    .or_default()
                    .push(CloneEntry {
                        file: &file.path,
                        lang: file.language,
                        func: &func.name,
                        span: sub.span.clone(),
                        node_count: sub.node_count,
                        preview: &sub.preview,
                    });
            }
        }
    }

    let mut groups: Vec<Vec<CloneEntry<'_>>> = buckets
        .into_values()
        .filter_map(|mut entries| {
            entries.sort_by(|a, b| {
                a.file
                    .cmp(b.file)
                    .then_with(|| a.span.cmp(&b.span))
                    .then_with(|| a.func.cmp(b.func))
            });
            let unique_locs: HashSet<(&str, usize, usize)> = entries
                .iter()
                .map(|e| (e.file, e.span.start_line, e.span.end_line))
                .collect();
            (unique_locs.len() >= 2).then_some(entries)
        })
        .collect();

    // Fully deterministic tie-breaking on `(Reverse(node_count), file, span)`!
    groups.sort_by(|a, b| {
        b[0].node_count
            .cmp(&a[0].node_count)
            .then_with(|| a[0].file.cmp(b[0].file))
            .then_with(|| a[0].span.cmp(&b[0].span))
    });

    let mut covered_ranges: Vec<(&str, Span)> = Vec::new();

    for group in groups {
        let all_already_covered = group.iter().all(|entry| {
            covered_ranges
                .iter()
                .any(|(f, s)| *f == entry.file && s.contains_span(&entry.span))
        });
        if all_already_covered {
            continue;
        }

        let touches_diff = match diff_filter {
            None => true,
            Some(d) => group
                .iter()
                .any(|entry| d.file_overlaps(entry.file, &entry.span)),
        };
        if !touches_diff {
            continue;
        }

        for entry in &group {
            covered_ranges.push((entry.file, entry.span.clone()));
        }

        let primary = &group[0];
        let cross_file = group.iter().any(|e| e.file != primary.file);
        let tier = if cross_file {
            SurgeryTier::L2
        } else {
            SurgeryTier::L1
        };
        let locations: Vec<serde_json::Value> = group
            .iter()
            .map(|e| {
                json!({
                    "file": e.file,
                    "function": e.func,
                    "start_line": e.span.start_line,
                    "end_line": e.span.end_line,
                })
            })
            .collect();

        findings.push(EvidenceFinding {
            id: String::new(),
            tier,
            kind: FindingKind::DuplicateAstBlock,
            file: primary.file.to_string(),
            language: primary.lang,
            function: Some(primary.func.to_string()),
            span: primary.span.clone(),
            summary: format!(
                "Structural AST clone ({} occurrences, {} AST nodes)",
                group.len(),
                primary.node_count
            ),
            evidence: json!({
                "occurrences": locations,
                "ast_node_count": primary.node_count,
                "cross_file": cross_file,
            }),
            trust_context: None,
            snippet: primary.preview.to_string(),
        });
    }
}

fn detect_narrating_comment(lang: Language, comment: &CommentIr) -> Option<(f64, &'static str)> {
    let raw = comment
        .text
        .trim_start_matches("//")
        .trim_start_matches('#')
        .trim_start_matches("/*")
        .trim_end_matches("*/")
        .trim();

    if raw.is_empty() {
        return None;
    }

    if lang == Language::Go && is_go_godoc_comment(raw, comment.adjacent_code.as_deref()) {
        return None;
    }

    // Ignore numbered section headers (`1. Exception traps`), doc comments, and directives.
    if raw
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_digit() || c == '-' || c == '=')
    {
        return None;
    }

    let keep_prefixes = [
        "///", "//!", "/**", "SAFETY", "INVARIANT", "WHY", "NOTE", "FIXME", "TODO", "eslint-",
        "@ts-", "type:", "nolint", "#[", "go:", "noinspection", "http://", "https://",
        "@generated", "<!--",
    ];
    if keep_prefixes
        .iter()
        .any(|p| comment.text.contains(p) || raw.starts_with(p))
    {
        return None;
    }

    let lower = raw.to_ascii_lowercase();
    if contains_causal_explanation(&lower) {
        return None;
    }

    let ai_cliche_prefixes = [
        "check if ",
        "checks if ",
        "validate that ",
        "initialize the ",
        "return the ",
        "returns the ",
        "set the ",
        "get the ",
        "helper function to ",
        "call the ",
        "loop through ",
        "iterate over ",
        "handle error",
        "log the error",
    ];

    let words = tokenize_words(&lower);
    if words.is_empty() || words.len() > MAX_NARRATING_COMMENT_WORDS {
        return None;
    }

    let code_words = comment
        .adjacent_code
        .as_deref()
        .map(tokenize_identifier_subwords)
        .unwrap_or_default();

    let stop_words: HashSet<&str> = [
        "the", "a", "an", "to", "if", "is", "are", "of", "in", "for", "and", "or", "with", "from",
        "that", "this", "it", "we", "by", "on", "as", "not", "be",
    ]
    .into_iter()
    .collect();

    let content_words: Vec<&str> = words
        .iter()
        .map(String::as_str)
        .filter(|w| !stop_words.contains(w) && w.len() >= 3)
        .collect();

    let overlap = if content_words.is_empty() || code_words.is_empty() {
        0.0
    } else {
        let hits = content_words
            .iter()
            .filter(|w| code_words.iter().any(|cw| words_semantically_match(w, cw)))
            .count();
        hits as f64 / content_words.len() as f64
    };

    if ai_cliche_prefixes.iter().any(|p| lower.starts_with(p))
        && overlap >= CLICHE_NARRATION_MIN_OVERLAP
    {
        return Some((overlap, "cliche_code_narration"));
    }
    if content_words.len() >= 3 && overlap >= LEXICAL_RESTATEMENT_MIN_OVERLAP {
        return Some((overlap, "high_lexical_restatement"));
    }
    None
}

fn is_go_godoc_comment(raw: &str, adjacent_code: Option<&str>) -> bool {
    let mut parts = raw.split_whitespace();
    let Some(first_word) = parts.next() else {
        return false;
    };
    if parts.next().is_none()
        || !first_word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return false;
    }
    let Some(adj) = adjacent_code.map(str::trim) else {
        return false;
    };
    if adj.starts_with("func ") && adj.contains(&format!(" {first_word}(")) {
        return true;
    }
    for kw in ["type ", "var ", "const "] {
        if let Some(rest) = adj.strip_prefix(kw)
            && rest.split_whitespace().next() == Some(first_word)
        {
            return true;
        }
    }
    let mut adj_toks = adj.split_whitespace();
    if adj_toks.next() == Some(first_word)
        && let Some(second) = adj_toks.next()
        && !matches!(second, "=" | ":=")
    {
        return true;
    }
    false
}

fn contains_causal_explanation(lower: &str) -> bool {
    [
        "because",
        "since",
        "workaround",
        "invariant",
        "must ",
        "prevent",
        "avoid",
        "otherwise",
        "subtle",
        "caveat",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

/// Prevents single-letter / short variable prefix collisions (`"f"` matching `"fallback"`, `"in"` matching `"inside"`):
/// requires exact token match OR prefix stem match where BOTH words are >= 4 chars and >= 65% length ratio!
fn words_semantically_match(comment_word: &str, code_word: &str) -> bool {
    if comment_word == code_word {
        return true;
    }
    let min_len = comment_word.len().min(code_word.len());
    let max_len = comment_word.len().max(code_word.len());
    if min_len < 4 || min_len * 100 / max_len < MIN_STEM_MATCH_RATIO_PCT {
        return false;
    }
    comment_word.starts_with(code_word) || code_word.starts_with(comment_word)
}

fn tokenize_words(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| w.to_ascii_lowercase())
        .collect()
}

fn tokenize_identifier_subwords(code: &str) -> HashSet<String> {
    let syntax_keywords: HashSet<&str> = [
        "for", "let", "var", "const", "def", "func", "function", "pub", "mut", "use", "mod",
        "else", "match", "case", "self", "this", "async", "await",
    ]
    .into_iter()
    .collect();

    let mut out = HashSet::new();
    for token in code.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
        if token.is_empty() {
            continue;
        }
        for part in token.split('_') {
            let mut cur = String::new();
            for ch in part.chars() {
                if ch.is_ascii_uppercase() && !cur.is_empty() {
                    insert_valid_code_subword(&cur, &syntax_keywords, &mut out);
                    cur.clear();
                }
                cur.push(ch);
            }
            if !cur.is_empty() {
                insert_valid_code_subword(&cur, &syntax_keywords, &mut out);
            }
        }
    }
    out
}

fn insert_valid_code_subword(
    raw: &str,
    syntax_keywords: &HashSet<&str>,
    out: &mut HashSet<String>,
) {
    if raw.len() < 3 {
        return;
    }
    let lower = raw.to_ascii_lowercase();
    if !syntax_keywords.contains(lower.as_str()) {
        out.insert(lower);
    }
}

struct FnMeta<'a> {
    file: &'a str,
    lang: Language,
    enclosing_type: Option<&'a str>,
    id_key: &'a str,
}

struct CallGraph<'a> {
    defs_by_short: HashMap<&'a str, Vec<FnMeta<'a>>>,
    hard_distances: HashMap<String, usize>,
    public_distances: HashMap<String, usize>,
    hard_root_kinds: HashMap<String, BoundaryKind>,
    reverse_callers: HashMap<String, Vec<String>>,
    total_call_sites: HashMap<String, usize>,
    raw_short_call_counts: HashMap<(Language, String), usize>,
    global_ident_mentions: HashMap<(Language, String), usize>,
    callback_refs: HashSet<String>,
}

impl<'a> CallGraph<'a> {
    fn build(files: &'a [FileIr]) -> Self {
        let mut defs_by_short: HashMap<&'a str, Vec<FnMeta<'a>>> = HashMap::new();
        let mut global_ident_mentions: HashMap<(Language, String), usize> = HashMap::new();
        let mut callback_refs = HashSet::new();

        for file in files {
            for (ident, count) in &file.ident_mentions {
                *global_ident_mentions
                    .entry((file.language, ident.clone()))
                    .or_insert(0) += *count;
            }
            for func in &file.functions {
                defs_by_short
                    .entry(func.name.as_str())
                    .or_default()
                    .push(FnMeta {
                        file: &file.path,
                        lang: file.language,
                        enclosing_type: func.enclosing_type.as_deref(),
                        id_key: &func.id_key,
                    });
                for cb in &func.value_ident_refs {
                    callback_refs.insert(cb.clone());
                }
            }
        }

        let mut forward: HashMap<String, Vec<String>> = HashMap::new();
        let mut reverse_callers: HashMap<String, Vec<String>> = HashMap::new();
        let mut total_call_sites: HashMap<String, usize> = HashMap::new();
        let mut raw_short_call_counts: HashMap<(Language, String), usize> = HashMap::new();
        let mut hard_seeds: Vec<(String, BoundaryKind)> = Vec::new();
        let mut public_seeds: Vec<String> = Vec::new();

        for file in files {
            for func in &file.functions {
                let caller_key = func.id_key.clone();
                let caller_display = match &func.enclosing_type {
                    Some(enc) => format!("{}::{}::{}", file.path, enc, func.name),
                    None => format!("{}::{}", file.path, func.name),
                };

                // Hard seeds are strictly HTTP/RPC or CLI external entrypoints (never a blanket exemption for any exported function with an IO call!).
                if let Some(hb) = func.direct_boundaries.iter().find(|b| {
                    matches!(
                        b,
                        BoundaryKind::HttpOrRpcHandler | BoundaryKind::CliEntrypoint
                    )
                }) {
                    hard_seeds.push((caller_key.clone(), *hb));
                }

                if func.is_exported {
                    public_seeds.push(caller_key.clone());
                }

                for call_site in &func.calls {
                    *raw_short_call_counts
                        .entry((file.language, call_site.callee_short.clone()))
                        .or_insert(0) += 1;

                    let targets = resolve_call_targets(
                        &file.path,
                        file.language,
                        func.enclosing_type.as_deref(),
                        call_site,
                        &defs_by_short,
                    );
                    for target_key in targets {
                        if target_key != caller_key {
                            *total_call_sites.entry(target_key.clone()).or_insert(0) += 1;
                            forward
                                .entry(caller_key.clone())
                                .or_default()
                                .push(target_key.clone());
                            let callers = reverse_callers.entry(target_key).or_default();
                            if !callers.contains(&caller_display) {
                                callers.push(caller_display.clone());
                            }
                        }
                    }
                }
            }
        }

        let (hard_distances, hard_root_kinds) = run_weighted_bfs(&hard_seeds, &forward);
        let public_distances = run_simple_bfs(&public_seeds, &forward);

        Self {
            defs_by_short,
            hard_distances,
            public_distances,
            hard_root_kinds,
            reverse_callers,
            total_call_sites,
            raw_short_call_counts,
            global_ident_mentions,
            callback_refs,
        }
    }

    fn is_callback_referenced(&self, fn_name: &str) -> bool {
        self.callback_refs.contains(fn_name)
    }

    fn has_project_definition(&self, lang: Language, callee_short: &str) -> bool {
        self.defs_by_short
            .get(callee_short)
            .is_some_and(|defs| defs.iter().any(|d| d.lang == lang))
    }

    fn raw_short_call_count(&self, lang: Language, fn_name: &str) -> usize {
        self.raw_short_call_counts
            .get(&(lang, fn_name.to_string()))
            .copied()
            .unwrap_or(0)
    }

    fn raw_short_def_count(&self, lang: Language, fn_name: &str) -> usize {
        self.defs_by_short
            .get(fn_name)
            .map(|defs| defs.iter().filter(|d| d.lang == lang).count())
            .unwrap_or(0)
    }

    fn global_ident_mention_count(&self, lang: Language, fn_name: &str) -> usize {
        self.global_ident_mentions
            .get(&(lang, fn_name.to_string()))
            .copied()
            .unwrap_or(0)
    }

    fn trust_context_for(&self, func: &FunctionIr) -> TrustContext {
        let hd = self.hard_distances.get(&func.id_key).copied();
        let pd = self.public_distances.get(&func.id_key).copied();
        let (boundary_distance, nearest_root_kind) = match (hd, pd) {
            (Some(h), Some(p)) => {
                if h <= p {
                    (Some(h), self.hard_root_kinds.get(&func.id_key).copied())
                } else {
                    (Some(p), Some(BoundaryKind::PublicApiSurface))
                }
            }
            (Some(h), None) => (Some(h), self.hard_root_kinds.get(&func.id_key).copied()),
            (None, Some(p)) => (Some(p), Some(BoundaryKind::PublicApiSurface)),
            (None, None) => (None, None),
        };

        TrustContext {
            boundary_distance,
            hard_boundary_distance: hd,
            public_api_distance: pd,
            nearest_root_kind,
            direct_boundaries: func.direct_boundaries.clone(),
            internal_callers: self
                .reverse_callers
                .get(&func.id_key)
                .cloned()
                .unwrap_or_default(),
            total_call_sites: self
                .total_call_sites
                .get(&func.id_key)
                .copied()
                .unwrap_or(0),
            has_strict_typed_params: func.has_strict_typed_params(),
        }
    }
}

fn run_weighted_bfs(
    seeds: &[(String, BoundaryKind)],
    forward: &HashMap<String, Vec<String>>,
) -> (HashMap<String, usize>, HashMap<String, BoundaryKind>) {
    let mut distances = HashMap::new();
    let mut root_kinds = HashMap::new();
    let mut q = VecDeque::new();
    for (root, kind) in seeds {
        distances.insert(root.clone(), 0);
        root_kinds.insert(root.clone(), *kind);
        q.push_back(root.clone());
    }
    while let Some(curr) = q.pop_front() {
        let next_d = distances[&curr] + 1;
        let rk = root_kinds[&curr];
        if let Some(nbs) = forward.get(&curr) {
            for nb in nbs {
                if !distances.contains_key(nb) {
                    distances.insert(nb.clone(), next_d);
                    root_kinds.insert(nb.clone(), rk);
                    q.push_back(nb.clone());
                }
            }
        }
    }
    (distances, root_kinds)
}

fn run_simple_bfs(
    seeds: &[String],
    forward: &HashMap<String, Vec<String>>,
) -> HashMap<String, usize> {
    let mut distances = HashMap::new();
    let mut q = VecDeque::new();
    for root in seeds {
        distances.insert(root.clone(), 0);
        q.push_back(root.clone());
    }
    while let Some(curr) = q.pop_front() {
        let next_d = distances[&curr] + 1;
        if let Some(nbs) = forward.get(&curr) {
            for nb in nbs {
                if !distances.contains_key(nb) {
                    distances.insert(nb.clone(), next_d);
                    q.push_back(nb.clone());
                }
            }
        }
    }
    distances
}

fn resolve_call_targets(
    caller_file: &str,
    caller_lang: Language,
    caller_enclosing: Option<&str>,
    call_site: &CallSiteIr,
    defs_by_short: &HashMap<&str, Vec<FnMeta<'_>>>,
) -> Vec<String> {
    let Some(candidates) = defs_by_short.get(call_site.callee_short.as_str()) else {
        return Vec::new();
    };

    if call_site.is_method_call {
        if matches!(call_site.qualifier.as_deref(), Some("self" | "this"))
            && let Some(enc) = caller_enclosing
        {
            let same_type: Vec<String> = candidates
                .iter()
                .filter(|c| c.file == caller_file && c.enclosing_type == Some(enc))
                .map(|c| c.id_key.to_string())
                .collect();
            if !same_type.is_empty() {
                return same_type;
            }
        }
        if is_ubiquitous_method_name(&call_site.callee_short) {
            return Vec::new();
        }
    }

    let same_file: Vec<String> = candidates
        .iter()
        .filter(|c| {
            c.file == caller_file
                && (!call_site.is_method_call
                    || caller_enclosing.is_none()
                    || c.enclosing_type == caller_enclosing)
        })
        .map(|c| c.id_key.to_string())
        .collect();
    if !same_file.is_empty() {
        return same_file;
    }

    // Isolate cross-file resolution strictly within the same programming language, and only link unique cross-file symbols (`len == 1`)
    // so multiple unrelated files defining `parse` or `helper` never inflate each other's `total_call_sites`!
    if !is_ubiquitous_method_name(&call_site.callee_short) {
        let same_lang: Vec<&FnMeta<'_>> = candidates
            .iter()
            .filter(|c| c.lang == caller_lang)
            .collect();
        if same_lang.len() == 1 {
            return vec![same_lang[0].id_key.to_string()];
        }
    }

    Vec::new()
}

fn is_ubiquitous_method_name(name: &str) -> bool {
    matches!(
        name,
        "get"
            | "set"
            | "map"
            | "filter"
            | "reduce"
            | "forEach"
            | "find"
            | "push"
            | "pop"
            | "clone"
            | "from"
            | "into"
            | "new"
            | "default"
            | "fmt"
            | "len"
            | "is_empty"
            | "unwrap"
            | "expect"
            | "ok"
            | "err"
            | "collect"
            | "iter"
            | "to_string"
            | "toString"
            | "equals"
            | "hashCode"
            | "String"
            | "Error"
            | "read"
            | "write"
            | "close"
            | "open"
            | "parse"
            | "trim"
            | "split"
            | "join"
            | "constructor"
            | "__init__"
    )
}

fn summarize(
    files: &[FileIr],
    skipped: Vec<SkippedFile>,
    skipped_generated: usize,
    findings: &[EvidenceFinding],
) -> AnalysisSummary {
    let mut by_kind = BTreeMap::new();
    let mut per_file_counts: HashMap<&str, usize> = HashMap::new();
    let mut l1 = 0usize;
    let mut l2 = 0usize;

    for f in findings {
        match f.tier {
            SurgeryTier::L1 => l1 += 1,
            SurgeryTier::L2 => l2 += 1,
        }
        let kind_name = serde_json::to_value(f.kind)
            .ok()
            .and_then(|v| v.as_str().map(ToString::to_string))
            .unwrap_or_else(|| format!("{:?}", f.kind));
        *by_kind.entry(kind_name).or_insert(0) += 1;
        *per_file_counts.entry(f.file.as_str()).or_insert(0) += 1;
    }

    let mut top_vec: Vec<FileFindingCount> = per_file_counts
        .into_iter()
        .map(|(file, count)| FileFindingCount {
            file: file.to_string(),
            count,
        })
        .collect();
    top_vec.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.file.cmp(&b.file)));
    top_vec.truncate(10);

    AnalysisSummary {
        files_scanned: files.len(),
        files_skipped: skipped.len() + skipped_generated,
        skipped_generated_files: skipped_generated,
        functions_scanned: files.iter().map(|f| f.functions.len()).sum(),
        total_lines_scanned: files.iter().map(|f| f.total_lines).sum(),
        l1_auto_trim_candidates: l1,
        l2_structural_review_candidates: l2,
        by_kind,
        top_files: top_vec,
        skipped_details: skipped,
    }
}
