use crate::analyzer::{analyze_files, PHILOSOPHY};
use crate::git_diff::{normalize_rel_path, DiffScope};
use crate::ir::{EvidenceReport, FileIr, Language, SkippedFile};
use crate::parser::{parse_file_with_options, ParseOptions};
use anyhow::{bail, Context, Result};
use ignore::overrides::{Override, OverrideBuilder};
use ignore::WalkBuilder;
use rayon::prelude::*;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

const MAX_SOURCE_FILE_BYTES: u64 = 1_500_000;
const GENERATED_HEADER_SCAN_LINES: usize = 30;
const MIN_GENERATED_IDL_DIR_DTO_LINES: usize = 150;
const MIN_GENERATED_IDL_DIR_DTO_TYPES: usize = 12;
const MIN_GENERATED_MASSIVE_DTO_LINES: usize = 500;
const MIN_GENERATED_MASSIVE_DTO_TYPES: usize = 50;

#[derive(Debug, Clone, Default)]
pub struct ScanOptions {
    pub root: PathBuf,
    pub target_paths: Vec<PathBuf>,
    pub diff_only: bool,
    pub diff_base: Option<String>,
    pub include_generated: bool,
    pub exclude_globs: Vec<String>,
}

pub fn run_scan(opts: &ScanOptions) -> Result<EvidenceReport> {
    let root = opts.root.canonicalize().with_context(|| {
        format!(
            "scan root does not exist or is inaccessible: {}",
            opts.root.display()
        )
    })?;

    let diff_scope = if opts.diff_only {
        Some(DiffScope::collect(&root, opts.diff_base.as_deref())?)
    } else {
        None
    };

    if let Some(scope) = &diff_scope
        && scope.files.is_empty()
    {
        return Ok(EvidenceReport {
            philosophy: PHILOSOPHY,
            scope: "git diff (clean working tree)".to_string(),
            summary: Default::default(),
            findings: Vec::new(),
        });
    }

    let roots_to_walk: Vec<PathBuf> = if opts.target_paths.is_empty() {
        vec![root.clone()]
    } else {
        let mut resolved = Vec::with_capacity(opts.target_paths.len());
        for p in &opts.target_paths {
            let candidate = if p.is_absolute() {
                p.clone()
            } else {
                root.join(p)
            };
            let canon = candidate.canonicalize().with_context(|| {
                format!("target path does not exist: {}", candidate.display())
            })?;
            resolved.push(canon);
        }
        resolved
    };

    let include_generated = opts.include_generated;
    let configured_gen_dirs = if include_generated {
        HashSet::new()
    } else {
        discover_configured_generated_dirs(&root, &roots_to_walk)
    };

    let root_exclude_ov = if opts.exclude_globs.is_empty() {
        None
    } else {
        Some(build_exclude_overrides(&root, &opts.exclude_globs)?)
    };

    let mut candidate_files: Vec<PathBuf> = Vec::new();
    let mut seen_walked_paths: HashSet<PathBuf> = HashSet::new();
    let mut skipped_generated = 0usize;

    for entry_root in &roots_to_walk {
        if entry_root.is_file() {
            if !seen_walked_paths.insert(entry_root.clone()) {
                continue;
            }
            if is_explicit_file_excluded(
                entry_root,
                &root,
                root_exclude_ov.as_ref(),
                &opts.exclude_globs,
            )? {
                continue;
            }
            if !include_generated && is_generated_path(&root, entry_root, &configured_gen_dirs) {
                skipped_generated += 1;
            } else if Language::from_path(entry_root).is_some() {
                candidate_files.push(entry_root.clone());
            }
            continue;
        }

        let mut wb = WalkBuilder::new(entry_root);
        wb.hidden(false)
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true)
            .add_custom_ignore_filename(".occamignore");

        if !opts.exclude_globs.is_empty() {
            wb.overrides(build_exclude_overrides(entry_root, &opts.exclude_globs)?);
        }

        let walker = wb
            .filter_entry(move |e| {
                let name = e.file_name().to_string_lossy();
                !matches!(
                    name.as_ref(),
                    ".git"
                        | "node_modules"
                        | "target"
                        | "dist"
                        | "build"
                        | ".next"
                        | "vendor"
                        | "__pycache__"
                        | ".venv"
                )
            })
            .build();

        for dent_res in walker {
            let dent = dent_res.with_context(|| {
                format!("error traversing directory under {}", entry_root.display())
            })?;
            let path = dent.path();
            if !path.is_file() || Language::from_path(path).is_none() {
                continue;
            }
            let canon = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
            if !seen_walked_paths.insert(canon.clone()) {
                continue;
            }
            if !include_generated && is_generated_path(&root, &canon, &configured_gen_dirs) {
                skipped_generated += 1;
                continue;
            }
            candidate_files.push(canon);
        }
    }

    candidate_files.sort();
    candidate_files.dedup();

    // Pre-resolve `tsconfig.json` strictNullChecks per parent directory so parallel parsing has zero lock contention.
    let ts_strict_cache = resolve_tsconfig_strictness_map(&root, &candidate_files);

    let outcomes: Vec<FileOutcome> = candidate_files
        .par_iter()
        .map(|file_path| {
            let ts_strict = file_path
                .parent()
                .and_then(|p| ts_strict_cache.get(p).copied())
                .unwrap_or(false);
            read_and_parse(
                &root,
                file_path,
                include_generated,
                ParseOptions {
                    ts_strict_null_checks: ts_strict,
                },
            )
        })
        .collect::<Result<Vec<_>>>()?;

    let mut parsed_files = Vec::with_capacity(outcomes.len());
    let mut skipped_details = Vec::new();

    for outcome in outcomes {
        match outcome {
            FileOutcome::Parsed(ir) => parsed_files.push(ir),
            FileOutcome::SkippedGenerated => skipped_generated += 1,
            FileOutcome::Skipped(info) => skipped_details.push(info),
        }
    }

    parsed_files.sort_by(|a, b| a.path.cmp(&b.path));
    skipped_details.sort_by(|a, b| a.path.cmp(&b.path));

    let scope_label = if opts.diff_only {
        match &opts.diff_base {
            Some(base) => format!("git diff {base}"),
            None => "git diff HEAD".to_string(),
        }
    } else if opts.target_paths.is_empty() {
        opts.root.display().to_string()
    } else {
        opts.target_paths
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };

    Ok(analyze_files(
        &parsed_files,
        skipped_details,
        skipped_generated,
        &scope_label,
        diff_scope.as_ref(),
    ))
}

enum FileOutcome {
    Parsed(FileIr),
    SkippedGenerated,
    Skipped(SkippedFile),
}

fn read_and_parse(
    repo_root: &Path,
    file_path: &Path,
    include_generated: bool,
    parse_opts: ParseOptions,
) -> Result<FileOutcome> {
    let display = compute_display_path(repo_root, file_path);

    let metadata = fs::metadata(file_path)
        .with_context(|| format!("failed to stat {}", file_path.display()))?;
    if metadata.len() > MAX_SOURCE_FILE_BYTES {
        return Ok(FileOutcome::Skipped(SkippedFile {
            path: display,
            reason: format!("oversized ({} bytes > {MAX_SOURCE_FILE_BYTES})", metadata.len()),
        }));
    }

    let bytes = fs::read(file_path)
        .with_context(|| format!("failed to read file {}", file_path.display()))?;

    let Ok(source) = String::from_utf8(bytes) else {
        return Ok(FileOutcome::Skipped(SkippedFile {
            path: display,
            reason: "non_utf8_encoding".to_string(),
        }));
    };

    if !include_generated && (has_generated_comment_header(&source) || is_generated_idl_content(file_path, &source)) {
        return Ok(FileOutcome::SkippedGenerated);
    }

    match parse_file_with_options(file_path, &display, &source, parse_opts)? {
        Some(ir) => Ok(FileOutcome::Parsed(ir)),
        None => bail!("unexpected unsupported language for {}", display),
    }
}

fn compute_display_path(repo_root: &Path, file_path: &Path) -> String {
    if let Ok(rel) = file_path.strip_prefix(repo_root) {
        return normalize_rel_path(rel);
    }
    normalize_rel_path(file_path)
}

fn is_generated_path(
    repo_root: &Path,
    file_path: &Path,
    configured_gen_dirs: &HashSet<PathBuf>,
) -> bool {
    if file_path
        .ancestors()
        .any(|anc| configured_gen_dirs.contains(anc))
    {
        return true;
    }

    let rel = compute_display_path(repo_root, file_path);
    let lower = rel.to_ascii_lowercase();

    for seg in lower.split('/') {
        if matches!(
            seg,
            "generated"
                | "__generated__"
                | "rpc-services"
                | "proto-gen"
                | "thrift_gen"
                | "kitex_gen"
                | "swagger-client"
                | "openapi-gen"
        ) {
            return true;
        }
    }

    let fname = file_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    fname.contains(".gen.")
        || fname.contains(".generated.")
        || fname.ends_with(".pb.go")
        || fname.ends_with("_pb2.py")
        || fname.ends_with("_pb2_grpc.py")
        || fname.ends_with("generated.java")
}

/// Discovers `orval.config.*`, `openapi-ts.config.*`, `kubb.config.*`, and `codegen.*` files and resolves their declared `outDir` / `output` paths.
fn discover_configured_generated_dirs(
    repo_root: &Path,
    roots_to_walk: &[PathBuf],
) -> HashSet<PathBuf> {
    let mut out = HashSet::new();
    let config_names = [
        "openapi-ts.config.ts",
        "openapi-ts.config.js",
        "openapi-ts.config.mjs",
        "orval.config.ts",
        "orval.config.js",
        "openapi.config.ts",
        "openapi.config.js",
        "kubb.config.ts",
        "kubb.config.js",
        "codegen.ts",
    ];

    // Check up to 2 ancestor directories above `repo_root` (e.g. when `--root packages/web/src` is passed).
    for anc in repo_root.ancestors().take(3) {
        for cfg in &config_names {
            let p = anc.join(cfg);
            if p.is_file() {
                extract_out_dirs_from_config(&p, &mut out);
            }
        }
    }

    for walk_root in roots_to_walk {
        if !walk_root.is_dir() {
            continue;
        }
        let walker = WalkBuilder::new(walk_root)
            .hidden(false)
            .git_ignore(true)
            .filter_entry(|e| {
                let n = e.file_name().to_string_lossy();
                !matches!(n.as_ref(), ".git" | "node_modules" | "target" | "dist" | "build")
            })
            .build();
        for dent in walker.flatten() {
            if !dent.path().is_file() {
                continue;
            }
            if let Some(name) = dent.path().file_name().and_then(|n| n.to_str())
                && config_names.contains(&name)
            {
                extract_out_dirs_from_config(dent.path(), &mut out);
            }
        }
    }

    out
}

fn extract_out_dirs_from_config(cfg_path: &Path, out: &mut HashSet<PathBuf>) {
    let Some(base_dir) = cfg_path.parent() else {
        return;
    };
    let Ok(text) = fs::read_to_string(cfg_path) else {
        return;
    };
    for line in text.lines() {
        let trimmed = line.trim();
        for key in ["outDir", "output", "outputDir", "target"] {
            if let Some(rest) = trimmed.strip_prefix(key) {
                let after_colon = rest.trim_start();
                if let Some(val_part) = after_colon.strip_prefix(':') {
                    let candidate = val_part
                        .trim()
                        .trim_end_matches(',')
                        .trim()
                        .trim_matches(['\'', '"', '`']);
                    if !candidate.is_empty() && !candidate.contains('{')
                        && let Ok(canon) = base_dir.join(candidate).canonicalize() {
                            out.insert(canon);
                        }
                }
            }
        }
    }
}

/// Strictly inspects COMMENT lines in the file header (never matching `import` paths or string literals!).
fn has_generated_comment_header(source: &str) -> bool {
    for line in source.lines().take(GENERATED_HEADER_SCAN_LINES) {
        let trimmed = line.trim();
        let is_comment = trimmed.starts_with("//")
            || trimmed.starts_with('#')
            || trimmed.starts_with("/*")
            || trimmed.starts_with('*')
            || trimmed.starts_with("<!--");
        if !is_comment {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower.contains("@generated")
            || lower.contains("code generated by")
            || lower.contains("do not edit")
            || lower.contains("auto-generated")
            || lower.contains("autogenerated by")
            || lower.contains("generated by openapi")
            || lower.contains("generated by orval")
            || lower.contains("generated by thrift")
            || lower.contains("generated by protoc")
        {
            return true;
        }
    }
    false
}

/// Content-based structural fingerprint for unmarked IDL/RPC/OpenAPI generated SDK clients & DTO files
/// (e.g. `service/*.ts`, `http-services/*.ts`, `rpc/*.ts` emitted without header comments).
fn is_generated_idl_content(file_path: &Path, source: &str) -> bool {
    let Some(lang) = Language::from_path(file_path) else {
        return false;
    };
    if !matches!(lang, Language::TypeScript | Language::JavaScript) {
        return false;
    }

    // 1. OpenAPI / RPC codegen endpoint-stub wrappers: repetitive generic `createRequest<...>` /
    // `@hey-api/client` endpoint bindings without handwritten business control flow.
    if source.contains("@hey-api/client")
        || (!source.contains("function ") && source.matches("createRequest<").count() >= 3)
    {
        return true;
    }

    // 2. Pure Thrift/Protobuf/OpenAPI generated DTO definition files:
    // Protect handwritten domain `types.ts` / `models.ts` / `domain.ts` (so cross-file `Interface + *Impl` keeps its interfaces!).
    let file_name_lower = file_path
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let is_handwritten_type_filename = matches!(
        file_name_lower.as_str(),
        "types.ts" | "type.ts" | "models.ts" | "model.ts" | "domain.ts" | "entities.ts" | "index.ts"
    );
    let path_lower = file_path.to_string_lossy().to_ascii_lowercase();
    let has_idl_path_marker = [
        "/idl/",
        "/thrift/",
        "/proto/",
        "/protobuf/",
        "/openapi/",
        "/swagger/",
        "/codegen/",
        "/rpc/",
        "_pb.ts",
        ".pb.ts",
    ]
    .iter()
    .any(|m| path_lower.contains(m));

    let line_count = source.lines().count();
    let has_runtime_defs = source.contains("function ") || source.contains("class ");
    if !has_runtime_defs && line_count >= MIN_GENERATED_IDL_DIR_DTO_LINES {
        let export_iface = source.matches("export interface ").count()
            + source.matches("export enum ").count()
            + source.matches("export const enum ").count()
            + source.matches("export type ").count();

        if has_idl_path_marker && export_iface >= MIN_GENERATED_IDL_DIR_DTO_TYPES {
            return true;
        }
        if !is_handwritten_type_filename
            && line_count >= MIN_GENERATED_MASSIVE_DTO_LINES
            && export_iface >= MIN_GENERATED_MASSIVE_DTO_TYPES
        {
            return true;
        }
    }

    false
}

#[derive(Clone, Copy, Default)]
struct TsStrictFlags {
    strict_null_checks: Option<bool>,
    strict: Option<bool>,
}

/// Resolves TypeScript `strictNullChecks` status per directory from the nearest `tsconfig.json` (following relative `extends`).
/// Sound default: `false` unless `tsconfig.json` positively enables `"strictNullChecks": true` or `"strict": true` (without `"strictNullChecks": false`).
fn resolve_tsconfig_strictness_map(
    repo_root: &Path,
    files: &[PathBuf],
) -> HashMap<PathBuf, bool> {
    let mut dir_map: HashMap<PathBuf, bool> = HashMap::new();
    let mut tsconfig_cache: HashMap<PathBuf, Option<TsStrictFlags>> = HashMap::new();
    let boundary_root = find_tsconfig_boundary_root(repo_root);

    for file in files {
        if Language::from_path(file) != Some(Language::TypeScript) {
            continue;
        }
        let Some(parent) = file.parent() else {
            continue;
        };
        if dir_map.contains_key(parent) {
            continue;
        }

        let mut strict_null = false;
        for anc in parent.ancestors() {
            let candidate = anc.join("tsconfig.json");
            if candidate.is_file() {
                if let Some(flags) = eval_tsconfig_flags(&candidate, 0, &mut tsconfig_cache) {
                    strict_null = flags
                        .strict_null_checks
                        .or(flags.strict)
                        .unwrap_or(false);
                }
                break;
            }
            if anc == boundary_root {
                break;
            }
        }
        dir_map.insert(parent.to_path_buf(), strict_null);
    }

    dir_map
}

fn find_tsconfig_boundary_root(repo_root: &Path) -> PathBuf {
    for anc in repo_root.ancestors() {
        if anc.join(".git").exists() {
            return anc.to_path_buf();
        }
    }
    repo_root.to_path_buf()
}

/// Evaluates merged `TsStrictFlags` matching `tsc`'s shallow `compilerOptions` merge across `extends`.
fn eval_tsconfig_flags(
    tsconfig_path: &Path,
    depth: usize,
    cache: &mut HashMap<PathBuf, Option<TsStrictFlags>>,
) -> Option<TsStrictFlags> {
    if depth > 6 {
        return None;
    }
    let canon = tsconfig_path
        .canonicalize()
        .unwrap_or_else(|_| tsconfig_path.to_path_buf());
    if let Some(cached) = cache.get(&canon) {
        return *cached;
    }

    let raw = fs::read_to_string(&canon).ok()?;
    let cleaned = strip_jsonc_comments_and_trailing_commas(&raw);
    let parsed: Value = serde_json::from_str(&cleaned).ok()?;

    let mut extends_entries: Vec<&str> = Vec::new();
    match parsed.get("extends") {
        Some(Value::String(s)) => extends_entries.push(s.as_str()),
        Some(Value::Array(arr)) => {
            for item in arr {
                if let Some(s) = item.as_str() {
                    extends_entries.push(s);
                }
            }
        }
        _ => {}
    }

    let mut base_flags = TsStrictFlags::default();
    if let Some(base_dir) = canon.parent() {
        for ext in extends_entries {
            let ext_candidate = Path::new(ext);
            let is_resolvable =
                ext.starts_with("./") || ext.starts_with("../") || ext_candidate.is_absolute();
            if !is_resolvable {
                continue;
            }
            let mut ext_path = if ext_candidate.is_absolute() {
                ext_candidate.to_path_buf()
            } else {
                base_dir.join(ext)
            };
            if !ext_path.is_file() && ext_path.extension().is_none() {
                ext_path.set_extension("json");
            }
            if ext_path.is_file()
                && let Some(bf) = eval_tsconfig_flags(&ext_path, depth + 1, cache)
            {
                base_flags = TsStrictFlags {
                    strict_null_checks: bf.strict_null_checks.or(base_flags.strict_null_checks),
                    strict: bf.strict.or(base_flags.strict),
                };
            }
        }
    }

    let compiler_opts = parsed.get("compilerOptions");
    let child_snc = compiler_opts
        .and_then(|co| co.get("strictNullChecks"))
        .and_then(Value::as_bool);
    let child_strict = compiler_opts
        .and_then(|co| co.get("strict"))
        .and_then(Value::as_bool);

    let mut merged = TsStrictFlags {
        strict_null_checks: child_snc.or(base_flags.strict_null_checks),
        strict: child_strict.or(base_flags.strict),
    };

    // Solution-style `tsconfig.json` (`"files": [], "references": [{ "path": "./tsconfig.build.json" }, ...]`,
    // used by Hono, Vite, Vitest, etc.): prove strictNullChecks iff ALL resolvable referenced configs enable it!
    if merged.strict_null_checks.is_none()
        && merged.strict.is_none()
        && parsed.get("compilerOptions").is_none()
        && let Some(refs) = parsed.get("references").and_then(Value::as_array)
        && let Some(base_dir) = canon.parent()
    {
        let mut ref_evaluated = 0usize;
        let mut all_refs_strict_null = true;
        for item in refs {
            let Some(ref_rel) = item.get("path").and_then(Value::as_str) else {
                continue;
            };
            let mut ref_path = base_dir.join(ref_rel);
            if ref_path.is_dir() {
                ref_path = ref_path.join("tsconfig.json");
            } else if !ref_path.is_file() && ref_path.extension().is_none() {
                ref_path.set_extension("json");
            }
            if ref_path.is_file() {
                ref_evaluated += 1;
                let ok = eval_tsconfig_flags(&ref_path, depth + 1, cache)
                    .and_then(|f| f.strict_null_checks.or(f.strict))
                    .unwrap_or(false);
                if !ok {
                    all_refs_strict_null = false;
                    break;
                }
            }
        }
        if ref_evaluated > 0 && all_refs_strict_null {
            merged.strict_null_checks = Some(true);
        }
    }

    cache.insert(canon, Some(merged));
    Some(merged)
}

fn strip_jsonc_comments_and_trailing_commas(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut in_str = false;
    let mut escaped = false;

    while let Some(c) = chars.next() {
        if in_str {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_str = false;
            }
            continue;
        }
        if c == '"' {
            in_str = true;
            out.push(c);
            continue;
        }
        if c == '/' && chars.peek() == Some(&'/') {
            for nc in chars.by_ref() {
                if nc == '\n' {
                    out.push('\n');
                    break;
                }
            }
            continue;
        }
        if c == '/' && chars.peek() == Some(&'*') {
            chars.next();
            while let Some(nc) = chars.next() {
                if nc == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }

    // Remove trailing commas before `}` or `]` on raw UTF-8 bytes while preserving string literals and multi-byte sequences!
    let bytes = out.as_bytes();
    let mut clean: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut in_s = false;
    let mut esc = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_s {
            clean.push(b);
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_s = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_s = true;
            clean.push(b);
            i += 1;
            continue;
        }
        if b == b',' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && (bytes[j] == b'}' || bytes[j] == b']') {
                i += 1;
                continue;
            }
        }
        clean.push(b);
        i += 1;
    }
    String::from_utf8(clean).unwrap_or(out)
}

fn build_exclude_overrides(base: &Path, exclude_globs: &[String]) -> Result<Override> {
    let mut ov = OverrideBuilder::new(base);
    for pat in exclude_globs {
        let negated = format!("!{}", pat.trim_start_matches('!'));
        ov.add(&negated)
            .with_context(|| format!("invalid --exclude glob pattern: {pat}"))?;
    }
    ov.build().context("failed to compile --exclude globs")
}

fn is_explicit_file_excluded(
    file_path: &Path,
    root: &Path,
    root_ov: Option<&Override>,
    exclude_globs: &[String],
) -> Result<bool> {
    let Some(ov) = root_ov else {
        return Ok(false);
    };
    if file_path.starts_with(root) && ov.matched(file_path, false).is_ignore() {
        return Ok(true);
    }
    let parent = file_path.parent().unwrap_or(root);
    let local_ov = build_exclude_overrides(parent, exclude_globs)?;
    Ok(local_ov.matched(file_path, false).is_ignore())
}
