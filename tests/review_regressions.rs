//! Regression suite verifying every P0, P1, and P2 finding from `occam_code_review.md`
//! (both negative "must NOT false-positive" probes and positive edge-case detections).

use occam::ir::{FindingKind, SurgeryTier};
use occam::mcp::handle_mcp_line;
use occam::scanner::{run_scan, ScanOptions};
use occam::setup::{run_setup, SetupAction, SetupOptions};
use std::fs;
use std::path::PathBuf;
use std::process::Command;

#[test]
fn p0_1_monorepo_subdirectory_root_diff_matches_modified_and_untracked_files() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    let run_git = |args: &[&str]| {
        assert!(Command::new("git")
            .current_dir(repo)
            .args(args)
            .status()
            .unwrap()
            .success());
    };

    run_git(&["init", "-b", "main"]);
    run_git(&["config", "user.email", "test@occam.dev"]);
    run_git(&["config", "user.name", "Occam"]);

    let sub = repo.join("apps/portal");
    fs::create_dir_all(&sub).unwrap();
    fs::write(
        sub.join("service.ts"),
        "export function entry(req: Request): number { return calc(1); }\nfunction calc(n: number): number { return n + 1; }\n",
    )
    .unwrap();
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "init"]);

    // Modify tracked file inside `apps/portal` AND add an untracked file inside `apps/portal`
    fs::write(
        sub.join("service.ts"),
        "export function entry(req: Request): number { return calc(1); }\nfunction calc(n: number): number {\n  if (typeof n !== 'number') { return 0; }\n  return n + 1;\n}\n",
    )
    .unwrap();
    fs::write(
        sub.join("added.ts"),
        "function helper(x: string): string { return (x as any); }\n",
    )
    .unwrap();

    // Scan with `--root apps/portal` (NOT git toplevel!)
    let report = run_scan(&ScanOptions {
        root: sub,
        diff_only: true,
        ..Default::default()
    })
    .unwrap();

    assert!(
        report.findings.iter().any(|f| f.file == "service.ts" && f.kind == FindingKind::ParanoidInternalGuard),
        "tracked file diff inside monorepo subdirectory must be matched"
    );
    assert!(
        report.findings.iter().any(|f| f.file == "added.ts" && f.kind == FindingKind::TypeEscape),
        "untracked file inside monorepo subdirectory must be matched"
    );
}

#[test]
fn p0_2_and_p0_3_dual_seed_distance_gating_and_no_substring_boundary_exemption() {
    let tmp = tempfile::tempdir().unwrap();
    // `buildRequestBody` and `UserRequest` contain substring "Request" and call `prefetch()`,
    // yet NEITHER is an HTTP boundary or IO boundary!
    // Meanwhile `exportedLibFn` is a PublicApiSurface (pub_dist=0): unproven property fallback is exempt,
    // while proven concrete param check at pub_dist=0 is L2 (not L1!), and internal `deepCore` (pub_dist=2) is L1!
    let code = r#"
export interface UserRequest {
  customer?: { id?: string };
}

export function exportedLibFn(req: UserRequest, count: number): string {
  if (typeof count !== 'number') {
    return '';
  }
  const id = req?.customer?.id ?? 'guest';
  return buildRequestBody(id, count);
}

function buildRequestBody(id: string, count: number): string {
  prefetch(id);
  const safe = (id as any)?.nested?.val ?? '';
  return deepCore(count) + safe;
}

function deepCore(count: number): string {
  if (typeof count !== 'number') {
    return '0';
  }
  return String(count);
}

function prefetch(_id: string) {}
"#;
    fs::write(
        tmp.path().join("tsconfig.json"),
        r#"{ "compilerOptions": { "strict": true } }"#,
    )
    .unwrap();
    fs::write(tmp.path().join("lib.ts"), code).unwrap();

    let report = run_scan(&ScanOptions {
        root: tmp.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();

    // 1. `buildRequestBody` MUST NOT be falsely exempted as an HTTP boundary despite "Request" in name & `prefetch(`!
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.function.as_deref() == Some("buildRequestBody")
                && f.kind == FindingKind::ParanoidInternalGuard),
        "`buildRequestBody` must not be exempted by substring 'Request' or 'prefetch('"
    );

    // 2. Public API surface (`pub_dist = 0`): unproven optional chain `req?.customer?.id ?? 'guest'` is exempt,
    // while `typeof count !== 'number'` on concrete param is tiered L2 (not L1 auto-delete!).
    let pub_guard = report
        .findings
        .iter()
        .find(|f| {
            f.function.as_deref() == Some("exportedLibFn")
                && f.kind == FindingKind::ParanoidInternalGuard
        })
        .expect("proven param check on public surface reported for L2 review");
    assert_eq!(pub_guard.tier, SurgeryTier::L2);
    assert_eq!(
        report
            .findings
            .iter()
            .filter(|f| f.function.as_deref() == Some("exportedLibFn")
                && f.kind == FindingKind::ParanoidInternalGuard)
            .count(),
        1,
        "req?.customer?.id ?? 'guest' at public API surface must be exempted"
    );

    // 3. Deep internal core (`pub_dist = 2`): concrete `typeof count !== 'number'` is L1!
    let core_guard = report
        .findings
        .iter()
        .find(|f| {
            f.function.as_deref() == Some("deepCore")
                && f.kind == FindingKind::ParanoidInternalGuard
        })
        .expect("deepCore guard detected");
    assert_eq!(core_guard.tier, SurgeryTier::L1);
    assert_eq!(
        core_guard
            .trust_context
            .as_ref()
            .and_then(|t| t.public_api_distance),
        Some(2)
    );
}

#[test]
fn p0_4_nonexistent_root_fails_fast_instead_of_falling_back_to_cwd() {
    let err = run_scan(&ScanOptions {
        root: PathBuf::from("/nonexistent_occam_test_path_xyz_999"),
        ..Default::default()
    })
    .expect_err("nonexistent root must fail fast");
    assert!(err.to_string().contains("does not exist"));
}

#[test]
fn p1_typescript_negative_probes_have_zero_false_positives() {
    let tmp = tempfile::tempdir().unwrap();
    // Exact reproduction probe `a.ts` from Claude Opus 5.5 review!
    let probe_ts = r#"
export function caller(v: number): number {
  const arr = [1, 2].map(unreferencedCallback);
  return double(v) + scale(v) + arr.length;
}

const double = (x: number) => compute(x);

function unreferencedCallback(x: number): number {
  return compute(x);
}

export function isBrowser(): boolean {
  return typeof window !== 'undefined' && typeof document !== 'undefined';
}

export function loadConfig(path: string): string {
  try {
    return readIt(path);
  } catch (e) {
    throw new ConfigError('bad config', { cause: e });
  }
}

export function scale(x: number): number {
  return compute(x * 2 + 3);
}

export function cmpA(a: number, b: number, out: number[]) {
  if (a > b) {
    out.push(a);
    out.push(b);
    out.push(a);
    out.push(b);
  }
}

export function cmpB(a: number, b: number, out: number[]) {
  if (a < b) {
    out.push(b);
    out.push(a);
    out.push(b);
    out.push(a);
  }
}

export function grade(s: number): string {
  if (s > 90) { return 'A'; }
  else if (s > 80) { return 'B'; }
  else if (s > 70) { return 'C'; }
  else if (s > 60) { return 'D'; }
  else if (s > 50) { return 'E'; }
  else { return 'F'; }
}

export function getNodeListByGroupNodeId(id: string): string {
  return id;
}

class ConfigError extends Error {
  constructor(msg: string, _opts?: unknown) { super(msg); }
}
function compute(n: number): number { return n; }
function readIt(p: string): string { return p; }
"#;
    fs::write(tmp.path().join("probe.ts"), probe_ts).unwrap();

    let report = run_scan(&ScanOptions {
        root: tmp.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();

    // Positive: `const double = (x: number) => compute(x)` called once MUST be detected!
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.kind == FindingKind::SingleUseWrapper
                && f.function.as_deref() == Some("double")),
        "arrow function pure pass-through `double` must be detected"
    );

    // Negatives: NONE of these false positives may appear!
    assert!(
        !report
            .findings
            .iter()
            .any(|f| f.function.as_deref() == Some("unreferencedCallback")),
        "callback passed to .map(fn) must not be flagged as wrapper"
    );
    assert!(
        !report
            .findings
            .iter()
            .any(|f| f.function.as_deref() == Some("isBrowser")),
        "SSR `typeof window !== 'undefined'` must produce 0 findings (not 3!)"
    );
    assert!(
        !report
            .findings
            .iter()
            .any(|f| f.function.as_deref() == Some("loadConfig")),
        "idiomatic `throw new ConfigError(..., {{ cause: e }})` must not be flagged"
    );
    assert!(
        !report
            .findings
            .iter()
            .any(|f| f.function.as_deref() == Some("scale")
                && f.kind == FindingKind::SingleUseWrapper),
        "`compute(x * 2 + 3)` performs arithmetic and is not a pure pass-through wrapper"
    );
    assert!(
        !report
            .findings
            .iter()
            .any(|f| f.kind == FindingKind::DuplicateAstBlock),
        "`if (a > b)` and `if (a < b)` use different comparison operators and must not collide as AST clones"
    );
    assert!(
        !report
            .findings
            .iter()
            .any(|f| f.function.as_deref() == Some("grade")
                && f.kind == FindingKind::BloatedFunction),
        "flat `else if` chain in `grade` has nesting depth 1 and must not be flagged as bloated"
    );
    assert!(
        !report
            .findings
            .iter()
            .any(|f| f.kind == FindingKind::VerboseOrMagicNoise
                && f.snippet == "getNodeListByGroupNodeId"),
        "normal 6-word domain method `getNodeListByGroupNodeId` must not be flagged as verbose"
    );
}

#[test]
fn p1_python_and_go_probes_behave_accurately() {
    let tmp = tempfile::tempdir().unwrap();

    // Probe `b.py` from review: union narrowing `x: int | str` + repository method `self._store.get(key)`
    let probe_py = r#"
def describe(x: int | str) -> str:
    if isinstance(x, int):
        return "int"
    return "str"

class Repo:
    def find(self, key: str):
        return self._store.get(key)
"#;
    fs::write(tmp.path().join("probe.py"), probe_py).unwrap();

    // Probe `c.go` from review: `v, _ := strconv.Atoi(s)` (positive!) + `if err != nil { panic(...) }` (negative!)
    // + map lookup `val, _ := m[s]` (negative!) + 1-method single-impl Go interface (positive!)
    let probe_go = r#"package main

import "strconv"

type stringLoader interface {
	loadData(path string) string
}

type fileLoader struct{}

func (f *fileLoader) loadData(path string) string {
	return path
}

func parse(s string, m map[string]int) int {
	val, _ := m[s]
	v, _ := strconv.Atoi(s)
	return v + val
}

func mustLoad(path string) {
	data, err := load(path)
	if err != nil {
		panic("cannot load config")
	}
	use(data)
}
"#;
    fs::write(tmp.path().join("probe.go"), probe_go).unwrap();

    let report = run_scan(&ScanOptions {
        root: tmp.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();

    assert!(
        !report
            .findings
            .iter()
            .any(|f| f.function.as_deref() == Some("describe")),
        "Python union type `x: int | str` using `isinstance` is valid type narrowing"
    );
    assert!(
        !report
            .findings
            .iter()
            .any(|f| f.function.as_deref() == Some("find")
                && f.kind == FindingKind::SingleUseWrapper),
        "Repository delegation `self._store.get(key)` must not be flagged as pointless wrapper"
    );
    assert!(
        !report
            .findings
            .iter()
            .any(|f| f.function.as_deref() == Some("mustLoad")),
        "Go `if err != nil {{ panic(...) }}` is fail-fast, never silent fallback"
    );
    let go_discards: Vec<_> = report
        .findings
        .iter()
        .filter(|f| {
            f.file == "probe.go"
                && f.function.as_deref() == Some("parse")
                && f.kind == FindingKind::SwallowedException
        })
        .collect();
    assert_eq!(
        go_discards.len(),
        1,
        "must catch `v, _ := strconv.Atoi(s)` while ignoring map lookup `val, _ := m[s]`"
    );
    assert!(go_discards[0].snippet.contains("strconv.Atoi"));

    assert!(
        report
            .findings
            .iter()
            .any(|f| f.file == "probe.go"
                && f.kind == FindingKind::SingleUseWrapper
                && f.summary.contains("stringLoader")),
        "Go single-implementation 1-method interface must be detected"
    );
}

#[test]
fn p2_mcp_jsonrpc_errors_ping_and_setup_protection_work() {
    // 1. Invalid JSON -> -32700
    let bad = handle_mcp_line("{broken json").expect("response");
    assert_eq!(bad["error"]["code"], -32700);

    // 2. ping -> empty result object
    let ping = handle_mcp_line(r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#).expect("pong");
    assert_eq!(ping["id"], 7);
    assert!(ping["result"].is_object());

    // 3. Unknown tool name -> -32602
    let unknown = handle_mcp_line(
        r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"nonexistent_tool","arguments":{}}}"#,
    )
    .expect("unknown tool error");
    assert_eq!(unknown["error"]["code"], -32602);

    // 4. Setup user-modified protection & uninstall
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let claude_cmd = home.join(".claude/commands/occam.md");
    fs::create_dir_all(claude_cmd.parent().unwrap()).unwrap();
    fs::write(&claude_cmd, "# My custom user command without managed marker\n").unwrap();

    let first = run_setup(home, None, SetupOptions::default()).unwrap();
    let cmd_outcome = first
        .iter()
        .find(|t| t.path == claude_cmd)
        .expect("target present");
    assert_eq!(cmd_outcome.action, SetupAction::SkippedUserModified);
    assert!(
        fs::read_to_string(&claude_cmd)
            .unwrap()
            .contains("My custom user command"),
        "user-modified file must never be overwritten without --force"
    );

    // Managed skill file WAS installed; `--uninstall` removes managed skill file while preserving user-modified command!
    let skill_path = home.join(".claude/skills/occam/SKILL.md");
    assert!(skill_path.exists());
    let uninst = run_setup(
        home,
        None,
        SetupOptions {
            uninstall: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!skill_path.exists(), "managed skill file must be uninstalled");
    assert!(claude_cmd.exists(), "unmanaged user file must survive uninstall");
    assert!(uninst.iter().any(|t| t.action == SetupAction::Uninstalled));
}

#[test]
fn p2_java_rust_trailing_comments_and_verify_subcommand_work() {
    let tmp = tempfile::tempdir().unwrap();

    // Java: private method containing string `"public "` must NOT be treated as exported;
    // `catch (final Exception e)` returning empty list caught; `Interface + *Impl` single-impl ceremony caught!
    let java_code = r#"
package com.example;
import java.util.Collections;
import java.util.List;

interface OrderRule {
    List<String> evaluate(int score);
}

class OrderRuleImpl implements OrderRule {
    public List<String> evaluate(int score) {
        return internalForward(score);
    }

    private List<String> internalForward(int score) {
        return internalCore(score);
    }

    private List<String> internalCore(int score) {
        String label = "public static text";
        try {
            return List.of(label);
        } catch (final Exception e) {
            return Collections.emptyList();
        }
    }
}
"#;
    fs::write(tmp.path().join("Sample.java"), java_code).unwrap();

    // Rust: `impl std::fmt::Display for Token` trait method must NOT be flagged as single-use wrapper;
    // `#[allow(dead_code)]` flagged as TypeEscape; trailing comment bound to same-line code!
    let rust_code = r#"
pub struct Token(String);

impl std::fmt::Display for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[allow(dead_code)]
fn helper(value: usize) -> usize {
    let total_value = value; // Initialize the total_value
    let unrelated = 99;
    total_value + unrelated
}
"#;
    fs::write(tmp.path().join("sample.rs"), rust_code).unwrap();

    let report = run_scan(&ScanOptions {
        root: tmp.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();

    // Java checks
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.file == "Sample.java"
                && f.kind == FindingKind::SingleUseWrapper
                && f.function.as_deref() == Some("internalForward")),
        "private Java method must not be marked exported due to `\"public \"` string in sibling body"
    );
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.file == "Sample.java"
                && f.kind == FindingKind::SingleUseWrapper
                && f.summary.contains("OrderRuleImpl")),
        "Java single-implementation Interface + *Impl ceremony must be detected"
    );
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.file == "Sample.java"
                && f.kind == FindingKind::SwallowedException
                && f.function.as_deref() == Some("internalCore")),
        "Java `catch (final Exception e)` silent fallback must be detected"
    );

    // Rust & trailing comment checks
    assert!(
        !report
            .findings
            .iter()
            .any(|f| f.file == "sample.rs" && f.function.as_deref() == Some("fmt")),
        "Rust trait impl `fmt` must never be flagged as internal wrapper"
    );
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.file == "sample.rs" && f.kind == FindingKind::TypeEscape),
        "Rust `#[allow(dead_code)]` blanket attribute escape must be detected"
    );
    let comment_hit = report
        .findings
        .iter()
        .find(|f| f.file == "sample.rs" && f.kind == FindingKind::NarratingComment)
        .expect("trailing narrating comment detected against same-line code");
    assert!(
        comment_hit.evidence["adjacent_code"]
            .as_str()
            .unwrap_or("")
            .contains("total_value"),
        "trailing comment must compare against same-line prefix `let total_value = value;`, not next line"
    );

    // `occam verify` custom command test
    let verify_rep = occam::verify::run_verify(tmp.path(), Some("true")).unwrap();
    assert!(verify_rep.all_passed);
}

