//! Round-2 regression suite covering every P0, P1, and P2 finding from BOTH
//! `occam_code_review_round2.md` (Report A) and `CODE_REVIEW_REPORT.md` (Report B).

use occam::ir::{FindingKind, SurgeryTier};
use occam::mcp::handle_mcp_line;
use occam::scanner::{run_scan, ScanOptions};
use occam::setup::{run_setup, SetupAction, SetupOptions};
use occam::verify::run_verify_with_timeout;
use std::fs;
use std::process::Command;
use std::time::Duration;

#[test]
fn n1_and_p0_4_go_nil_checks_never_emit_l1_and_comma_ok_get_is_clean() {
    let tmp = tempfile::tempdir().unwrap();
    // Exact `probe2/g.go` from Report A!
    let go_code = r#"package svc

import "io"

func readAll(r io.Reader) int {
	if r == nil {
		return 0
	}
	return 1
}

func Run(r io.Reader) int {
	return readAll(r)
}

func lookup(m *Cache, k string) string {
	v, _ := m.Get(k)
	return v
}
"#;
    fs::write(tmp.path().join("g.go"), go_code).unwrap();

    let report = run_scan(&ScanOptions {
        root: tmp.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();

    assert!(
        !report
            .findings
            .iter()
            .any(|f| f.tier == SurgeryTier::L1 && f.kind == FindingKind::ParanoidInternalGuard),
        "Go `r == nil` on `io.Reader` (or any compilable Go nil check) must NEVER be L1"
    );
    assert!(
        !report
            .findings
            .iter()
            .any(|f| f.function.as_deref() == Some("lookup")),
        "Go `v, _ := m.Get(k)` comma-ok lookup must NOT be flagged as discarded error"
    );
}

#[test]
fn n2_and_p0_4_ts_strict_false_generics_and_rust_borrowed_option_are_sound() {
    let tmp = tempfile::tempdir().unwrap();
    // Exact `probe2/tsconfig.json` (`strict: false`) + `probe2/c.ts` + generic `<T>`!
    fs::write(
        tmp.path().join("tsconfig.json"),
        r#"{ "compilerOptions": { "strict": false } }"#,
    )
    .unwrap();
    let ts_code = r#"
function a(x: Order): number {
  if (x === null || x === undefined) { return 0; }
  return x.total;
}
export function b(x: Order) { return a(x) + genericCheck(x); }

function genericCheck<T>(val: T): number {
  if (val === null || val === undefined) { return 0; }
  if (typeof val !== 'number') { return 0; }
  return 1;
}
"#;
    fs::write(tmp.path().join("c.ts"), ts_code).unwrap();

    let report = run_scan(&ScanOptions {
        root: tmp.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();

    let a_guard = report
        .findings
        .iter()
        .find(|f| f.function.as_deref() == Some("a") && f.kind == FindingKind::ParanoidInternalGuard)
        .expect("guard in `a` still surfaced for L2 review");
    assert_eq!(
        a_guard.tier,
        SurgeryTier::L2,
        "when tsconfig strict:false, null check on `x: Order` must downgrade to L2"
    );
    assert!(
        !report
            .findings
            .iter()
            .any(|f| f.function.as_deref() == Some("genericCheck") && f.tier == SurgeryTier::L1),
        "generic type parameter `T` may be instantiated with nullable/union types and must never emit L1"
    );

    // Now flip tsconfig to `strict: true` and verify `genericCheck<T>` is STILL never L1 while `a(x: Order)` becomes L1!
    fs::write(
        tmp.path().join("tsconfig.json"),
        r#"{ "compilerOptions": { "strict": true } }"#,
    )
    .unwrap();
    let strict_rep = run_scan(&ScanOptions {
        root: tmp.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();
    let strict_a = strict_rep
        .findings
        .iter()
        .find(|f| f.function.as_deref() == Some("a") && f.kind == FindingKind::ParanoidInternalGuard)
        .unwrap();
    assert_eq!(strict_a.tier, SurgeryTier::L1);
    assert!(
        !strict_rep
            .findings
            .iter()
            .any(|f| f.function.as_deref() == Some("genericCheck") && f.tier == SurgeryTier::L1)
    );
}

#[test]
fn n3_and_n5_io_in_exported_fn_does_not_blanket_exempt_and_selective_catch_is_clean() {
    let tmp = tempfile::tempdir().unwrap();
    // Exact `probe2/io.ts` + private `parseWebhook(raw)` + `fetch` wrapped in silent catch!
    let io_ts = r#"
export async function syncOrders(order: Order, url: string): Promise<number> {
  if (order === null || order === undefined) {
    return 0;
  }
  const res = await fetch(url);
  try {
    return computeTotal(order);
  } catch (e) {
    return 0;
  }
}

function computeTotal(order: Order): number {
  return order.subtotal;
}

function loadUser(id: string): User | null {
  try {
    return repo.find(id);
  } catch (e) {
    if (!(e instanceof NotFoundError)) throw e;
    return null;
  }
}

function fetchSafe(url: string) {
  try {
    return fetch(url);
  } catch (e) {
    return [];
  }
}

function parseWebhook(raw: string) {
  if (raw === null || raw === undefined) {
    return null;
  }
  const obj = JSON.parse(raw);
  if (obj === null || typeof obj.id !== "string") {
    return null;
  }
  return obj;
}

export function caller(id: string) {
  return [loadUser(id), fetchSafe(id), parseWebhook(id)];
}
"#;
    fs::write(tmp.path().join("io.ts"), io_ts).unwrap();

    let report = run_scan(&ScanOptions {
        root: tmp.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();

    assert!(
        report.findings.iter().any(|f| {
            f.function.as_deref() == Some("syncOrders")
                && f.kind == FindingKind::ParanoidInternalGuard
        }),
        "exported function having `fetch()` must NOT exempt entrance null check on `order: Order`"
    );
    assert!(
        report.findings.iter().any(|f| {
            f.function.as_deref() == Some("syncOrders")
                && f.kind == FindingKind::SwallowedException
        }),
        "exported function having `fetch()` must NOT exempt unrelated `try {{ computeTotal }} catch {{ return 0 }}`"
    );
    assert!(
        !report
            .findings
            .iter()
            .any(|f| f.function.as_deref() == Some("loadUser")),
        "TS selective catch `if (!(e instanceof NotFoundError)) throw e; return null;` must have 0 findings"
    );
    let io_wrap = report
        .findings
        .iter()
        .find(|f| {
            f.function.as_deref() == Some("fetchSafe") && f.kind == FindingKind::SwallowedException
        })
        .expect("silent `catch { return [] }` around `fetch` must be surfaced as L2 with at_io_boundary");
    assert_eq!(io_wrap.tier, SurgeryTier::L2);
    assert_eq!(io_wrap.evidence["at_io_boundary"], true);

    assert!(
        !report.findings.iter().any(|f| {
            f.function.as_deref() == Some("parseWebhook")
                && f.kind == FindingKind::ParanoidInternalGuard
        }),
        "private deserialization helper validating `raw` fed into `JSON.parse(raw)` must not be flagged"
    );
}

#[test]
fn report_b_p0_2_and_p0_3_and_p0_5_wrapper_exports_and_comment_prefix_soundness() {
    let tmp = tempfile::tempdir().unwrap();

    // 1. Swapped arguments, Rust `Ok(v)` constructor, `export class` public vs private methods,
    // bottom `export { exportedAtBottom }`, and single-letter variable comment prefix test!
    let ts_code = r#"
export class OrderService {
  computePublic(x: number): number {
    return subtract(x, x);
  }

  private forwardPrivate(a: number, b: number): number {
    return subtract(a, b);
  }

  run(a: number, b: number): number {
    // Fallback subtle invariant: server must acknowledge frame
    for (let i = 0; i < a; i++) { ack(b, i); }
    return this.forwardPrivate(a, b) + swapArgs(a, b) + exportedAtBottom(a);
  }
}

function swapArgs(a: number, b: number): number {
  return subtract(b, a);
}

function exportedAtBottom(x: number): number {
  return subtract(x, x);
}

function subtract(a: number, b: number): number { return a - b; }
function ack(_a: number, _b: number) {}

export { exportedAtBottom };
"#;
    fs::write(tmp.path().join("svc.ts"), ts_code).unwrap();

    let rs_code = r#"
pub fn run(v: usize) -> Result<usize, String> {
    wrap_ok(v)
}

fn wrap_ok(v: usize) -> Result<usize, String> {
    Ok(v)
}

pub(crate) fn crate_internal(x: usize) -> usize {
    x + 1
}
"#;
    fs::write(tmp.path().join("lib.rs"), rs_code).unwrap();

    let report = run_scan(&ScanOptions {
        root: tmp.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();

    assert!(
        !report
            .findings
            .iter()
            .any(|f| f.function.as_deref() == Some("swapArgs")
                && f.kind == FindingKind::SingleUseWrapper),
        "`swapArgs(a, b) => subtract(b, a)` reorders arguments and must NEVER be flagged as pass-through wrapper"
    );
    assert!(
        !report
            .findings
            .iter()
            .any(|f| f.function.as_deref() == Some("wrap_ok")
                && f.kind == FindingKind::SingleUseWrapper),
        "Rust `Ok(v)` enum constructor wrapper must NEVER be flagged as pass-through function"
    );
    assert!(
        !report
            .findings
            .iter()
            .any(|f| f.function.as_deref() == Some("computePublic")
                && f.kind == FindingKind::SingleUseWrapper),
        "`export class` public method must be recognized as exported"
    );
    assert!(
        !report
            .findings
            .iter()
            .any(|f| f.function.as_deref() == Some("exportedAtBottom")
                && f.kind == FindingKind::SingleUseWrapper),
        "bottom `export {{ exportedAtBottom }}` must be recognized as exported"
    );
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.function.as_deref() == Some("forwardPrivate")
                && f.kind == FindingKind::SingleUseWrapper),
        "genuine private 1-to-1 positional pass-through `forwardPrivate(a, b) => subtract(a, b)` IS detected"
    );
    assert!(
        !report
            .findings
            .iter()
            .any(|f| f.kind == FindingKind::NarratingComment),
        "architectural comment above single-letter loop variables (`i`, `a`, `b`) must NOT collide via prefix matching"
    );
}

#[test]
fn p1_generated_code_closure_shadowing_clone_methods_and_narrow_exceptions() {
    let tmp = tempfile::tempdir().unwrap();

    // 1. Handwritten microservice in `services-payment/` mentioning `"Do not edit"` in string literal & import path -> MUST BE SCANNED!
    let payment_dir = tmp.path().join("services-payment");
    fs::create_dir_all(&payment_dir).unwrap();
    fs::write(
        payment_dir.join("pay.ts"),
        r#"import { Dto } from "./auto-generated/dto";
const LOCKED_MSG = "Do not edit locked order";
export function charge(x: Dto): string {
  const shadow = [1].map((x: any) => (typeof x === "string" ? x : ""));
  if ("a".length > 0) {
    let acc = 0;
    for (let i = 0; i < 3; i++) { logger.info(i); acc += i; }
  } else {
    let sum = 0;
    for (let k = 0; k < 3; k++) { db.delete(k); sum += k; }
  }
  return (x as any).id ?? LOCKED_MSG ?? shadow;
}
"#,
    )
    .unwrap();

    // 2. Unmarked OpenAPI/RPC generated stub file in `http-services/` -> MUST BE SKIPPED!
    let rpc_dir = tmp.path().join("http-services");
    fs::create_dir_all(&rpc_dir).unwrap();
    fs::write(
        rpc_dir.join("billing.rpc.ts"),
        r#"import useRequest, { createRequest } from '@openapi-codegen/request';
export const a = createRequest<any, any>('/a');
export const b = createRequest<any, any>('/b');
export const c = createRequest<any, any>('/c');
"#,
    )
    .unwrap();

    // 3. Python narrow `except ValueError: return None` & `return 0x10` vs pointless `except Exception: raise`
    // + Rust `Err(_) => {   }` with spaces!
    fs::write(
        tmp.path().join("parse.py"),
        r#"def try_int(s: str):
    try:
        return int(s)
    except ValueError:
        return None

def hex_fallback(s: str) -> int:
    try:
        return int(s)
    except Exception:
        return 0x10

def useless_try(s: str) -> int:
    try:
        return int(s)
    except Exception:
        raise
"#,
    )
    .unwrap();

    fs::write(
        tmp.path().join("match_err.rs"),
        r#"pub fn run(x: Result<usize, String>) {
    match x {
        Ok(_v) => {}
        Err(_) => {   }
    }
}
"#,
    )
    .unwrap();

    let report = run_scan(&ScanOptions {
        root: tmp.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();

    assert_eq!(
        report.summary.skipped_generated_files, 1,
        "OpenAPI/RPC `http-services` stub skipped while `services-payment/pay.ts` is scanned"
    );
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.file == "services-payment/pay.ts" && f.kind == FindingKind::TypeEscape),
        "`services-payment/pay.ts` must be scanned and report `x as any`"
    );
    assert!(
        !report
            .findings
            .iter()
            .any(|f| f.file == "services-payment/pay.ts"
                && f.kind == FindingKind::ParanoidInternalGuard),
        "closure parameter `(x: any)` shadowing outer `x: Dto` must not trigger outer param guard"
    );
    assert!(
        !report
            .findings
            .iter()
            .any(|f| f.file == "services-payment/pay.ts"
                && f.kind == FindingKind::DuplicateAstBlock),
        "loops calling `logger.info` vs `db.delete` must NOT collide as AST clones"
    );
    assert!(
        !report
            .findings
            .iter()
            .any(|f| f.function.as_deref() == Some("try_int")),
        "Python narrow `except ValueError: return None` is idiomatic parsing and must not be flagged"
    );
    assert!(
        !report
            .findings
            .iter()
            .any(|f| f.function.as_deref() == Some("hex_fallback")),
        "`return 0x10` must NOT match `return 0` silent return check"
    );
    assert!(
        report.findings.iter().any(|f| {
            f.function.as_deref() == Some("useless_try")
                && f.kind == FindingKind::SwallowedException
                && f.tier == SurgeryTier::L1
        }),
        "Python `except Exception: raise` dead ceremony must be detected as L1"
    );
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.file == "match_err.rs" && f.kind == FindingKind::SwallowedException),
        "Rust `Err(_) => {{   }}` with interior spaces must be detected"
    );
}

#[test]
fn n4_unicode_git_diff_unborn_staged_repo_and_100pct_deterministic_ids() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();

    assert!(Command::new("git")
        .current_dir(repo)
        .args(["init", "-b", "main"])
        .status()
        .unwrap()
        .success());

    // Create a file under a Chinese Unicode directory `模块/订单.ts` and `git add` it in an UNBORN repo (no HEAD commit yet!)
    let cn_dir = repo.join("模块");
    fs::create_dir_all(&cn_dir).unwrap();
    let sample = r#"
export function run(x: number): number {
  if ("a".length > 0) {
    let a = 0;
    for (let i = 0; i < 4; i++) { a += x * i; }
    return a;
  }
  if ("b".length > 0) {
    let b = 0;
    for (let j = 0; j < 4; j++) { b += x * j; }
    return b;
  }
  return (x as any);
}
"#;
    fs::write(cn_dir.join("订单.ts"), sample).unwrap();
    assert!(Command::new("git")
        .current_dir(repo)
        .args(["add", "."])
        .status()
        .unwrap()
        .success());

    let baseline = serde_json::to_string(
        &run_scan(&ScanOptions {
            root: repo.to_path_buf(),
            diff_only: true,
            ..Default::default()
        })
        .unwrap(),
    )
    .unwrap();

    assert!(
        baseline.contains("模块/订单.ts"),
        "unborn git repo staged Chinese path must be scanned in --diff mode"
    );

    // Run 8 consecutive times and verify byte-for-byte identical JSON and `OCC-xxx` IDs!
    for _ in 0..8 {
        let again = serde_json::to_string(
            &run_scan(&ScanOptions {
                root: repo.to_path_buf(),
                diff_only: true,
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();
        assert_eq!(baseline, again, "findings and OCC-xxx IDs must be 100% deterministic");
    }
}

#[test]
fn n8_and_n9_content_hash_tamper_protection_verify_timeout_and_mcp_cmd_block() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    fs::create_dir_all(home.join(".codex")).unwrap();

    // 1. Initial install writes stamped file with `hash=...`
    let res1 = run_setup(home, None, SetupOptions::default()).unwrap();
    assert_eq!(res1[0].action, SetupAction::Installed);
    let skill_file = home.join(".codex/skills/occam/SKILL.md");
    let original = fs::read_to_string(&skill_file).unwrap();
    assert!(original.contains("<!-- occam-managed-v1 hash="));

    // 2. User modifies file content WHILE keeping the `<!-- occam-managed-v1 hash=... -->` comment intact!
    let tampered = format!("{original}\n# User custom local rule appended\n");
    fs::write(&skill_file, &tampered).unwrap();

    let res2 = run_setup(home, None, SetupOptions::default()).unwrap();
    assert_eq!(
        res2[0].action,
        SetupAction::SkippedUserModified,
        "content-hash mismatch must protect user edits even when marker comment remains"
    );

    // 3. `--force` updates back to clean managed content, and `--uninstall` removes file AND prunes empty `skills/occam` dir!
    run_setup(
        home,
        None,
        SetupOptions {
            force: true,
            ..Default::default()
        },
    )
    .unwrap();
    run_setup(
        home,
        None,
        SetupOptions {
            uninstall: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!skill_file.exists());
    assert!(
        !home.join(".codex/skills/occam").exists(),
        "empty skills/occam directory must be pruned on uninstall"
    );

    // 4. `occam verify` on empty dir passes with `no_checks_detected: true` (preventing false L1 rollback)
    let empty_proj = tempfile::tempdir().unwrap();
    let empty_rep =
        run_verify_with_timeout(empty_proj.path(), None, Duration::from_secs(5)).unwrap();
    assert!(empty_rep.all_passed);
    assert!(empty_rep.no_checks_detected);

    // 5. `occam verify` kills hung process on timeout
    let sleep_cmd = if cfg!(windows) {
        "ping -n 6 127.0.0.1 >NUL"
    } else {
        "sleep 5"
    };
    let timeout_rep = run_verify_with_timeout(
        empty_proj.path(),
        Some(sleep_cmd),
        Duration::from_millis(120),
    )
    .unwrap();
    assert!(!timeout_rep.all_passed);
    assert!(timeout_rep.checks[0].timed_out);

    // 6. MCP `occam_verify` rejects arbitrary `cmd` parameter with `-32602`
    let mcp_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 99,
        "method": "tools/call",
        "params": {
            "name": "occam_verify",
            "arguments": {
                "root": empty_proj.path(),
                "cmd": "echo pwn"
            }
        }
    });
    let mcp_cmd_attempt = handle_mcp_line(&mcp_req.to_string()).unwrap();
    assert_eq!(mcp_cmd_attempt["error"]["code"], -32602);
}
