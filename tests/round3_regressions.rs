//! Round-3 regression suite verifying every P0, P1, and P2 finding from `CODE_REVIEW_ROUND3_REPORT.md`
//! plus deeper root-extraction, TypeVar, and DTO preservation invariants.

use occam::ir::{FindingKind, SurgeryTier};
use occam::mcp::handle_mcp_line;
use occam::scanner::{run_scan, ScanOptions};
use occam::setup::{run_setup, SetupOptions};
use occam::verify::{detect_checks, run_verify_with_timeout};
use std::fs;
use std::time::Duration;

#[test]
fn p0_1_and_p1_3_verify_200kb_stdout_never_deadlocks_and_lockfile_pytest_checks_work() {
    let tmp = tempfile::tempdir().unwrap();

    // 1. P0-1: Child command emitting ~250KB of stdout (>64KB OS pipe buffer) must drain concurrently without deadlocking!
    let big_out_cmd = if cfg!(windows) {
        "for /L %i in (1,1,4000) do @echo xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"
    } else {
        "dd if=/dev/zero bs=1024 count=250 2>/dev/null | tr '\\0' 'x'"
    };
    let big_out = run_verify_with_timeout(
        tmp.path(),
        Some(big_out_cmd),
        Duration::from_secs(4),
    )
    .unwrap();
    assert!(
        big_out.all_passed && !big_out.checks[0].timed_out,
        "250KB stdout must never deadlock pipe buffer or falsely time out: {:?}",
        big_out.checks[0]
    );

    // 2. P1-3: pnpm-lock.yaml selects pnpm test instead of hardcoded npm test
    fs::write(
        tmp.path().join("package.json"),
        r#"{ "name": "demo", "scripts": { "test": "vitest run" } }"#,
    )
    .unwrap();
    fs::write(tmp.path().join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n").unwrap();
    let checks = detect_checks(tmp.path());
    let node_chk = checks
        .iter()
        .find(|(eco, _)| eco == "node-test")
        .expect("node-test check detected");
    assert!(
        node_chk.1[0].starts_with("pnpm"),
        "pnpm-lock.yaml must select pnpm instead of npm, got {:?}",
        node_chk.1
    );

    // 3. P1-3: Python project with pyproject.toml (e.g. Ruff config only) and no test files/venv pytest does not inject failing pytest
    let py_dir = tempfile::tempdir().unwrap();
    fs::write(
        py_dir.path().join("pyproject.toml"),
        "[tool.ruff]\nline-length = 100\n",
    )
    .unwrap();
    let py_checks = detect_checks(py_dir.path());
    assert!(
        py_checks.is_empty(),
        "tool-only pyproject.toml without tests/ or pytest config must not force pytest failure: {:?}",
        py_checks
    );
}

#[test]
fn p0_2_pruned_method_calls_and_duplicate_names_never_emit_single_use_wrapper() {
    let tmp = tempfile::tempdir().unwrap();
    // Exact reproduction from Round-3 P0-2: `Parser.parse` called 3 times (`this.parse` + two `p.parse`),
    // plus a genuinely `private` single-use wrapper `_forwardOnce`.
    let code = r#"
class Parser {
  parse(x: number): number {
    return parseCore(x);
  }
  parseDefault(): number {
    return this.parse(1);
  }
  private _forwardOnce(x: number): number {
    return parseCore(x);
  }
  useOnce(x: number): number {
    return this._forwardOnce(x);
  }
}

function parseCore(x: number): number {
  return x + 1;
}

export function run(x: number): number {
  const p = new Parser();
  return p.parse(x) + p.parse(x + 1) + p.parseDefault() + p.useOnce(x);
}
"#;
    fs::write(tmp.path().join("parser.ts"), code).unwrap();

    // Also add two Go files in the same package defining / calling same-named helper
    fs::write(
        tmp.path().join("a.go"),
        "package pkg\nfunc helper(x int) int { return core(x) }\nfunc core(x int) int { return x + 1 }\nfunc RunA(x int) int { return helper(x) }\n",
    )
    .unwrap();
    fs::write(
        tmp.path().join("b.go"),
        "package pkg\nfunc RunB(x int) int { return helper(x) }\n",
    )
    .unwrap();

    let report = run_scan(&ScanOptions {
        root: tmp.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();

    assert!(
        !report.findings.iter().any(|f| {
            f.function.as_deref() == Some("parse") && f.kind == FindingKind::SingleUseWrapper
        }),
        "`Parser.parse` has 3 call sites and is non-private; must NEVER be flagged as SingleUseWrapper"
    );
    assert!(
        !report.findings.iter().any(|f| {
            f.function.as_deref() == Some("helper") && f.kind == FindingKind::SingleUseWrapper
        }),
        "Go package-level `helper` called from `a.go` and `b.go` (2 call sites) must NEVER be flagged as SingleUseWrapper"
    );
    assert!(
        report.findings.iter().any(|f| {
            f.function.as_deref() == Some("_forwardOnce")
                && f.kind == FindingKind::SingleUseWrapper
                && f.tier == SurgeryTier::L1
        }),
        "explicitly `private _forwardOnce` with 1 total call site IS detected as SingleUseWrapper"
    );
}

#[test]
fn p0_3_and_p2_2_compound_null_checks_python_getattr_and_generics_soundness() {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(
        tmp.path().join("tsconfig.json"),
        r#"{ "compilerOptions": { "strict": true } }"#,
    )
    .unwrap();

    let ts_code = r#"
export interface Order {
  subtotal: number;
  coupon: string | null;
}

function checkCoupon(order: Order): string {
  if (order === null || order.coupon === null || order.coupon === undefined) {
    return "";
  }
  return order.coupon;
}

function checkOnlyNullableField(order: Order): string {
  if (order.coupon === null || order.coupon === undefined) {
    return "";
  }
  return order.coupon;
}

function checkPureParam(order: Order): number {
  if (order === null || order === undefined) {
    return 0;
  }
  return order.subtotal;
}

export function entry(o: Order) {
  return [checkCoupon(o), checkOnlyNullableField(o), checkPureParam(o)];
}
"#;
    fs::write(tmp.path().join("compound.ts"), ts_code).unwrap();

    let py_code = r#"
from typing import TypeVar
T = TypeVar("T")

class Inv:
    pass

def _read_field(inv: Inv, field_name: str) -> str:
    a = getattr(inv, field_name, "US")
    b = getattr(inv.optional_meta, "region", "US")
    return a + b

def _pep695[U](val: U) -> int:
    if val is None:
        return 0
    return 1

def _typevar_fn(val: T) -> int:
    if val is None:
        return 0
    return 1

def run_all(inv: Inv, f: str) -> int:
    return len(_read_field(inv, f)) + _pep695(f) + _typevar_fn(f)
"#;
    fs::write(tmp.path().join("dyn.py"), py_code).unwrap();

    let report = run_scan(&ScanOptions {
        root: tmp.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();

    let coupon_guard = report
        .findings
        .iter()
        .find(|f| {
            f.function.as_deref() == Some("checkCoupon")
                && f.kind == FindingKind::ParanoidInternalGuard
        })
        .expect("compound null check starting with non-null param is flagged for L2 simplification");
    assert_eq!(
        coupon_guard.tier,
        SurgeryTier::L2,
        "compound condition narrowing nullable `order.coupon` must NEVER be L1 auto-deleted"
    );

    assert!(
        !report
            .findings
            .iter()
            .any(|f| f.function.as_deref() == Some("checkOnlyNullableField")),
        "checking only nullable property `order.coupon` must produce 0 findings"
    );

    let pure_guard = report
        .findings
        .iter()
        .find(|f| {
            f.function.as_deref() == Some("checkPureParam")
                && f.kind == FindingKind::ParanoidInternalGuard
        })
        .unwrap();
    assert_eq!(pure_guard.tier, SurgeryTier::L1);

    // Python getattr: dynamic `field_name` is exempted (0 findings), literal `"region"` is L2 (never L1)
    let py_read_guards: Vec<_> = report
        .findings
        .iter()
        .filter(|f| f.function.as_deref() == Some("_read_field"))
        .collect();
    assert_eq!(
        py_read_guards.len(),
        1,
        "dynamic `getattr(inv, field_name, 'US')` must be exempted while literal fallback is reported once"
    );
    assert_eq!(py_read_guards[0].tier, SurgeryTier::L2);

    // Python PEP 695 `[U]` and classic `TypeVar("T")` must produce 0 L1 findings
    assert!(
        !report.findings.iter().any(|f| {
            matches!(f.function.as_deref(), Some("_pep695" | "_typevar_fn"))
                && f.tier == SurgeryTier::L1
        }),
        "Python PEP 695 `[U]` and `TypeVar('T')` generic parameters must never emit L1"
    );
}

#[test]
fn p0_4_tsconfig_extends_shallow_merge_precedence_and_utf8_jsonc_trailing_commas() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_dir = tmp.path().join("配置");
    fs::create_dir_all(&cfg_dir).unwrap();

    // Base sets `strictNullChecks: false`, child extends UTF-8 path `./配置/base.json` with trailing commas
    // and sets `strict: true` (plus `,}` inside a string value). Real `tsc` evaluates `strictNullChecks` as `false`!
    fs::write(
        cfg_dir.join("base.json"),
        "{\n  // base comment\n  \"compilerOptions\": {\n    \"strictNullChecks\": false,\n  },\n}",
    )
    .unwrap();
    fs::write(
        tmp.path().join("tsconfig.json"),
        "{\n  \"extends\": \"./配置/base.json\",\n  \"compilerOptions\": {\n    \"strict\": true,\n    \"outDir\": \"./dist,}\",\n  },\n}",
    )
    .unwrap();
    fs::write(
        tmp.path().join("a.ts"),
        "interface Order { total: number }\nfunction calc(x: Order): number {\n  if (x === null || x === undefined) { return 0; }\n  return x.total;\n}\nexport function entry(x: Order) { return calc(x); }\n",
    )
    .unwrap();

    let rep_non_strict = run_scan(&ScanOptions {
        root: tmp.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();
    let f = rep_non_strict
        .findings
        .iter()
        .find(|f| f.function.as_deref() == Some("calc") && f.kind == FindingKind::ParanoidInternalGuard)
        .unwrap();
    assert_eq!(
        f.tier,
        SurgeryTier::L2,
        "base `strictNullChecks: false` + child `strict: true` must evaluate to false (matching tsc) -> L2"
    );

    // Now flip base to `strict: false` (without explicit strictNullChecks: false) + child `strict: true` -> effective true -> L1!
    fs::write(
        cfg_dir.join("base.json"),
        "{ \"compilerOptions\": { \"strict\": false, } }",
    )
    .unwrap();
    let rep_strict = run_scan(&ScanOptions {
        root: tmp.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();
    let f2 = rep_strict
        .findings
        .iter()
        .find(|f| f.function.as_deref() == Some("calc") && f.kind == FindingKind::ParanoidInternalGuard)
        .unwrap();
    assert_eq!(f2.tier, SurgeryTier::L1);
}

#[test]
fn p1_1_and_p1_2_and_p1_5_no_date_parse_or_magic_blinding_and_anon_callback_io_works() {
    let tmp = tempfile::tempdir().unwrap();
    let ts_code = r#"
export interface Order {
  subtotal: number;
  createdAt: string;
  saved?: unknown;
}

function processOrder(order: Order, url: string): number {
  if (order === null || order === undefined) {
    return 0;
  }
  if (typeof order.subtotal !== "number") {
    return 0;
  }
  if (order.subtotal > 86400) {
    const tag = "OK";
    return tag.length;
  }
  const MAX_TTL = 77777;
  order.saved = fetch(url);
  return Date.parse(order.createdAt) + MAX_TTL;
}

function fetchWithRetry(url: string) {
  try {
    return retry(() => fetch(url));
  } catch (e) {
    return [];
  }
}

function retry<T>(fn: () => T): T { return fn(); }
export function run(o: Order, u: string) { return [processOrder(o, u), fetchWithRetry(u)]; }
"#;
    fs::write(tmp.path().join("svc.ts"), ts_code).unwrap();

    let py_code = r#"
def handle_data(x: int) -> int:
    try:
        return x + 1
    except Exception:
        logger.error("failed if connection closed")
        raise
"#;
    fs::write(tmp.path().join("err.py"), py_code).unwrap();

    let report = run_scan(&ScanOptions {
        root: tmp.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();

    let guard_count = report
        .findings
        .iter()
        .filter(|f| {
            f.function.as_deref() == Some("processOrder")
                && f.kind == FindingKind::ParanoidInternalGuard
        })
        .count();
    assert_eq!(
        guard_count, 2,
        "`Date.parse(order.createdAt)` and `order.saved = fetch(url)` must NOT blind `order === null` or `typeof order.subtotal`"
    );

    assert!(
        report.findings.iter().any(|f| {
            f.function.as_deref() == Some("processOrder")
                && f.kind == FindingKind::VerboseOrMagicNoise
                && f.snippet.contains("86400")
        }),
        "magic literal `86400` inside `if` block containing `\"OK\"` must NOT be blinded"
    );
    assert!(
        !report
            .findings
            .iter()
            .any(|f| f.snippet.contains("77777")),
        "`const MAX_TTL = 77777` bound directly to SCREAMING_SNAKE_CASE LHS remains exempted"
    );

    let retry_catch = report
        .findings
        .iter()
        .find(|f| {
            f.function.as_deref() == Some("fetchWithRetry")
                && f.kind == FindingKind::SwallowedException
        })
        .expect("fetchWithRetry silent catch detected");
    assert_eq!(
        retry_catch.evidence["at_io_boundary"], true,
        "IO call inside anonymous arrow callback `() => fetch(url)` must attribute `at_io_boundary: true` to enclosing try"
    );

    assert!(
        report.findings.iter().any(|f| {
            f.file == "err.py"
                && f.kind == FindingKind::SwallowedException
                && f.tier == SurgeryTier::L1
        }),
        "Python `logger.error('failed if connection closed'); raise` must not be fooled by `'if '` inside string literal"
    );
}

#[test]
fn p1_4_and_p2_1_overlapping_paths_dedup_handwritten_types_ts_and_setup_force_clean() {
    let tmp = tempfile::tempdir().unwrap();

    // 1. Handwritten 200-line `types.ts` with 18 interfaces + single `*Impl` in `impl.ts`
    let mut types_ts = String::from("export interface OrderRepository {\n  findById(id: string): string;\n}\n");
    for idx in 0..18 {
        types_ts.push_str(&format!(
            "export interface DomainModel{idx} {{\n  id: string;\n  name: string;\n  version: number;\n  active: boolean;\n  createdAt: string;\n  updatedAt: string;\n  owner: string;\n  tenant: string;\n}}\n\n"
        ));
    }
    assert!(types_ts.lines().count() >= 190);
    fs::write(tmp.path().join("types.ts"), types_ts).unwrap();
    fs::write(
        tmp.path().join("impl.ts"),
        "export class OrderRepositoryImpl implements OrderRepository {\n  findById(id: string): string { return (id as any); }\n}\n",
    )
    .unwrap();

    // Scan with overlapping target paths: `[root, root/impl.ts]`
    let report = run_scan(&ScanOptions {
        root: tmp.path().to_path_buf(),
        target_paths: vec![tmp.path().to_path_buf(), tmp.path().join("impl.ts")],
        ..Default::default()
    })
    .unwrap();

    assert_eq!(
        report.summary.files_scanned, 2,
        "overlapping target paths must be deduplicated AND handwritten 200-line `types.ts` must NOT be skipped as generated"
    );
    assert_eq!(
        report
            .findings
            .iter()
            .filter(|f| f.file == "impl.ts" && f.kind == FindingKind::TypeEscape)
            .count(),
        1,
        "overlapping target paths must never duplicate findings for `impl.ts`"
    );
    assert!(
        report.findings.iter().any(|f| {
            f.kind == FindingKind::SingleUseWrapper && f.summary.contains("OrderRepository")
        }),
        "preserving handwritten `types.ts` allows cross-file `OrderRepository` + `OrderRepositoryImpl` detection"
    );

    // Also verify MCP passing both `path` and `paths` deduplicates cleanly
    let mcp_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 42,
        "method": "tools/call",
        "params": {
            "name": "occam_analyze",
            "arguments": {
                "root": tmp.path().to_string_lossy(),
                "path": "impl.ts",
                "paths": ["impl.ts", "."]
            }
        }
    });
    let mcp_resp = handle_mcp_line(&mcp_req.to_string()).unwrap();
    let payload_txt = mcp_resp["result"]["content"][0]["text"].as_str().unwrap();
    let parsed_rep: serde_json::Value = serde_json::from_str(payload_txt).unwrap();
    assert_eq!(parsed_rep["summary"]["files_scanned"], 2);

    // 2. P2-1: `setup --project <dir> --force` must NOT create `.claude/` or `.cursor/`,
    // and `--uninstall` must prune empty `.agents/` cleanly without removing `proj`!
    let proj = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    run_setup(
        home.path(),
        Some(proj.path()),
        SetupOptions {
            dry_run: false,
            force: true,
            uninstall: false,
        },
    )
    .unwrap();
    assert!(
        !proj.path().join(".claude").exists() && !proj.path().join(".cursor").exists(),
        "`--project <dir> --force` must NOT pollute clean project with `.claude/` or `.cursor/`"
    );
    assert!(proj.path().join(".agents/skills/occam/SKILL.md").is_file());

    run_setup(
        home.path(),
        Some(proj.path()),
        SetupOptions {
            dry_run: false,
            force: false,
            uninstall: true,
        },
    )
    .unwrap();
    assert!(
        !proj.path().join(".agents").exists() && proj.path().exists(),
        "`--uninstall` must prune empty `.agents/` directory while keeping project root intact"
    );
}
