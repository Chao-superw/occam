//! Round-4 regression suite verifying every finding (`R4-1` through `R4-5`) from
//! `CODE_REVIEW_ROUND4_REPORT.md` plus sibling edge cases (shorthand property references,
//! block-scoped variable shadowing, walrus bindings, and `NonNullable<T>` / `Exclude<T, ...>`).

use occam::ir::{FindingKind, SurgeryTier};
use occam::scanner::{run_scan, ScanOptions};
use occam::verify::{detect_checks, run_verify_with_timeout};
use std::fs;
use std::time::Duration;

#[test]
fn r4_1_single_use_wrapper_blocks_top_level_jsx_dispatch_shorthand_and_member_cb() {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(
        tmp.path().join("tsconfig.json"),
        r#"{ "compilerOptions": { "strict": true } }"#,
    )
    .unwrap();

    fs::write(
        tmp.path().join("app.tsx"),
        r#"function topLevelCalled(ev: number): number {
  return handleCore(ev);
}

function jsxReferenced(ev: number): number {
  return handleCore(ev);
}

function dispatchReferenced(ev: number): number {
  return handleCore(ev);
}

function shorthandReferenced(ev: number): number {
  return handleCore(ev);
}

function genuineSingleWrapper(ev: number): number {
  return handleCore(ev);
}

function handleCore(ev: number): number {
  return ev + 1;
}

export const BOOT_VAL = topLevelCalled(0);

export function App(x: number) {
  const handlers = { click: dispatchReferenced, shorthandReferenced };
  const sum =
    topLevelCalled(x) +
    jsxReferenced(x) +
    dispatchReferenced(x) +
    shorthandReferenced(x) +
    genuineSingleWrapper(x);
  return { el: <button onClick={jsxReferenced}>{sum}</button>, handlers };
}
"#,
    )
    .unwrap();

    fs::write(
        tmp.path().join("svc.py"),
        r#"class Svc:
    def _wrap_cb(self, x: int) -> int:
        return _core_cb(x)

    def _genuine_wrap(self, x: int) -> int:
        return _core_cb(x)

    def run(self, items: list[int]) -> list[int]:
        first = self._wrap_cb(1) + self._genuine_wrap(1)
        mapped = list(map(self._wrap_cb, items))
        return [first, *mapped]

def _core_cb(x: int) -> int:
    return x + 1
"#,
    )
    .unwrap();

    let report = run_scan(&ScanOptions {
        root: tmp.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();

    let l1_wrappers: Vec<&str> = report
        .findings
        .iter()
        .filter(|f| f.tier == SurgeryTier::L1 && f.kind == FindingKind::SingleUseWrapper)
        .filter_map(|f| f.function.as_deref())
        .collect();

    assert_eq!(
        l1_wrappers,
        vec!["genuineSingleWrapper", "_genuine_wrap"],
        "Only strictly 2-mention (1 def + 1 call) private wrappers may emit L1; got: {:?}",
        l1_wrappers
    );
}

#[test]
fn r4_2_param_reassignment_walrus_and_block_shadowing_invalidate_l1_proof() {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(
        tmp.path().join("tsconfig.json"),
        r#"{ "compilerOptions": { "strict": true } }"#,
    )
    .unwrap();

    fs::write(
        tmp.path().join("rebind.py"),
        r#"class User:
    score: int = 1

def find_optional_override(u: User) -> User | None:
    return None

def process_user(u: User) -> int:
    return _resolve_override(u) + _resolve_walrus(u) + _mutate_field_only(u)

def _resolve_override(u: User) -> int:
    u = find_optional_override(u)
    if u is None:
        return 0
    return u.score

def _resolve_walrus(u: User) -> int:
    probe = (u := find_optional_override(u))
    if u is None:
        return 0
    return probe.score if probe else 0

def _mutate_field_only(u: User) -> int:
    u.score = 2
    if u is None:
        return 0
    return u.score
"#,
    )
    .unwrap();

    fs::write(
        tmp.path().join("shadow_block.ts"),
        r#"interface User { id: number; }
declare function maybeFind(): User | null | undefined;

export function entry(u: User): number {
  return blockShadowed(u, true) + unshadowedPropWrite(u);
}

function blockShadowed(u: User, flag: boolean): number {
  if (flag) {
    const u = maybeFind();
    if (u === null || u === undefined) {
      return 0;
    }
    return u.id;
  }
  return u.id;
}

function unshadowedPropWrite(u: User): number {
  u.id = 10;
  if (u === null || u === undefined) {
    return 0;
  }
  return u.id;
}
"#,
    )
    .unwrap();

    let report = run_scan(&ScanOptions {
        root: tmp.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();

    let l1_guard_fns: Vec<&str> = report
        .findings
        .iter()
        .filter(|f| f.tier == SurgeryTier::L1 && f.kind == FindingKind::ParanoidInternalGuard)
        .filter_map(|f| f.function.as_deref())
        .collect();

    assert!(
        !l1_guard_fns.contains(&"_resolve_override")
            && !l1_guard_fns.contains(&"_resolve_walrus")
            && !l1_guard_fns.contains(&"blockShadowed"),
        "Reassigned, walrus-rebound, or block-shadowed parameter names must NEVER emit L1: {:?}",
        l1_guard_fns
    );
    assert!(
        l1_guard_fns.contains(&"_mutate_field_only")
            && l1_guard_fns.contains(&"unshadowedPropWrite"),
        "Property writes (`u.score = 2`, `u.id = 10`) do not rebind `u` and must retain L1 detection: {:?}",
        l1_guard_fns
    );
}

#[test]
fn r4_3_derived_generics_and_ts5_array_extends() {
    // Part A: Derived generic types (`T[K]`, `Awaited<T>`, `NonNullable<T>`, `Exclude<T, false>`, `Array<T>[number]`)
    let gen_dir = tempfile::tempdir().unwrap();
    fs::write(
        gen_dir.path().join("tsconfig.json"),
        r#"{ "compilerOptions": { "strict": true } }"#,
    )
    .unwrap();
    fs::write(
        gen_dir.path().join("generics.ts"),
        r#"function readProp<T, K extends keyof T>(val: T[K]): number {
  if (val === null || val === undefined) { return 0; }
  if (typeof val !== "number") { return 0; }
  return val;
}

function checkAwaited<T>(val: Awaited<T>): number {
  if (val === null || val === undefined) { return 0; }
  if (typeof val !== "number") { return 0; }
  return val + 1;
}

function checkNonNull<T>(val: NonNullable<T>): number {
  if (typeof val !== "number") { return 0; }
  return val;
}

function checkExclude<T>(val: Exclude<T, false>): number {
  if (typeof val !== "number") { return 0; }
  return val;
}

function checkUnwrappedContainer<T>(val: Array<T>[number]): number {
  if (val === null || val === undefined) { return 0; }
  return 1;
}

function checkConcreteContainer<T>(items: Array<T>): number {
  if (items === null || items === undefined) { return 0; }
  return items.length;
}

export function entry() {
  const o: { a: number | null } = { a: null };
  return (
    readProp(o.a) +
    checkAwaited(o.a) +
    checkNonNull("hi") +
    checkExclude("hi") +
    checkUnwrappedContainer(o.a) +
    checkConcreteContainer([1, 2])
  );
}
"#,
    )
    .unwrap();

    let gen_report = run_scan(&ScanOptions {
        root: gen_dir.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();
    let gen_l1_fns: Vec<&str> = gen_report
        .findings
        .iter()
        .filter(|f| f.tier == SurgeryTier::L1)
        .filter_map(|f| f.function.as_deref())
        .collect();
    assert_eq!(
        gen_l1_fns,
        vec!["checkConcreteContainer"],
        "Polymorphic derived generic parameters must never emit L1, while concrete outer Array<T> remains proven non-null: {:?}",
        gen_l1_fns
    );

    // Part B: TypeScript 5.0+ array `"extends": ["./base.json"]` shallow-merge precedence
    let arr_dir = tempfile::tempdir().unwrap();
    fs::write(
        arr_dir.path().join("base.json"),
        r#"{ "compilerOptions": { "strictNullChecks": false } }"#,
    )
    .unwrap();
    fs::write(
        arr_dir.path().join("tsconfig.json"),
        r#"{ "extends": ["./base.json"], "compilerOptions": { "strict": true } }"#,
    )
    .unwrap();
    fs::write(
        arr_dir.path().join("item.ts"),
        r#"function checkStr(s: string): number {
  if (s === null || s === undefined) { return 0; }
  return s.length;
}
export function main() { return checkStr("ok"); }
"#,
    )
    .unwrap();

    let arr_report = run_scan(&ScanOptions {
        root: arr_dir.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(
        arr_report.summary.l1_auto_trim_candidates, 0,
        "TS 5.0 array extends inheriting strictNullChecks: false must block L1 even when child sets strict: true"
    );

    // Later entry in `"extends": ["./base.json", "./enable_snc.json"]` overrides earlier entry
    fs::write(
        arr_dir.path().join("enable_snc.json"),
        r#"{ "compilerOptions": { "strictNullChecks": true } }"#,
    )
    .unwrap();
    fs::write(
        arr_dir.path().join("tsconfig.json"),
        r#"{ "extends": ["./base.json", "./enable_snc.json"] }"#,
    )
    .unwrap();
    let override_report = run_scan(&ScanOptions {
        root: arr_dir.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(
        override_report.summary.l1_auto_trim_candidates, 1,
        "Later entry in TS 5.0 extends array setting strictNullChecks: true must override earlier false"
    );
}

#[cfg(unix)]
#[test]
fn r4_4_verify_timeout_kills_entire_process_group_without_leaking_grandchildren() {
    use std::time::Instant;
    let tmp = tempfile::tempdir().unwrap();
    let pid_file = tmp.path().join("grandchild.pid");
    let cmd = format!(
        "(sleep 20 & echo $! > '{}'; wait)",
        pid_file.to_string_lossy()
    );

    let start = Instant::now();
    let res = run_verify_with_timeout(tmp.path(), Some(&cmd), Duration::from_secs(1)).unwrap();
    let elapsed = start.elapsed();

    assert!(
        !res.all_passed && res.checks[0].timed_out,
        "command must report timeout: {:?}",
        res.checks[0]
    );
    assert!(
        elapsed < Duration::from_secs(4),
        "timeout teardown must not hang waiting on grandchild stdout pipe: {:?}",
        elapsed
    );

    let gpid_raw = fs::read_to_string(&pid_file).expect("grandchild pid written before timeout");
    let gpid = gpid_raw.trim();
    assert!(!gpid.is_empty(), "captured grandchild pid");

    // Brief grace for kernel process table reap, then verify `kill -0 <gpid>` fails (process does not exist)
    std::thread::sleep(Duration::from_millis(80));
    let alive = std::process::Command::new("kill")
        .args(["-0", gpid])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    assert!(
        !alive,
        "grandchild process {gpid} must be terminated with its process group on timeout!"
    );
}

#[test]
fn r4_5_workspace_hoisted_tsc_git_boundary_and_single_file_exclude() {
    // 1. Monorepo subpackage finds hoisted `<repo>/node_modules/.bin/tsc` within `.git` boundary
    let mono = tempfile::tempdir().unwrap();
    fs::create_dir_all(mono.path().join(".git")).unwrap();
    let hoisted_bin_dir = mono.path().join("node_modules/.bin");
    fs::create_dir_all(&hoisted_bin_dir).unwrap();
    let tsc_name = if cfg!(windows) { "tsc.cmd" } else { "tsc" };
    let hoisted_tsc = hoisted_bin_dir.join(tsc_name);
    fs::write(&hoisted_tsc, "#!/bin/sh\nexit 0\n").unwrap();

    let subpkg = mono.path().join("packages/ui");
    fs::create_dir_all(&subpkg).unwrap();
    fs::write(subpkg.join("tsconfig.json"), "{}").unwrap();

    let sub_checks = detect_checks(&subpkg);
    let ts_chk = sub_checks
        .iter()
        .find(|(eco, _)| eco == "typescript")
        .expect("typescript check detected");
    assert_eq!(
        ts_chk.1[0],
        hoisted_tsc.to_string_lossy(),
        "subpackage must resolve workspace-hoisted node_modules/.bin/tsc instead of falling back to npx"
    );

    // 2. Nested standalone `.git` directory without manifests does NOT climb out into outer parent manifests
    let nested_repo = mono.path().join("scratch_subrepo");
    fs::create_dir_all(nested_repo.join(".git")).unwrap();
    fs::write(
        mono.path().join("package.json"),
        r#"{ "name": "outer", "scripts": { "test": "exit 1" } }"#,
    )
    .unwrap();
    let nested_verify =
        run_verify_with_timeout(&nested_repo, None, Duration::from_secs(3)).unwrap();
    assert!(
        nested_verify.no_checks_detected && nested_verify.all_passed,
        "verify must stop upward search at nested .git boundary: {:?}",
        nested_verify
    );

    // 3. Explicit single-file targets honor `--exclude` globs
    let file_a = subpkg.join("a.ts");
    let file_b = subpkg.join("b.ts");
    fs::write(&file_a, "export const a = 1;\n").unwrap();
    fs::write(&file_b, "export const b = 2;\n").unwrap();

    let scan_res = run_scan(&ScanOptions {
        root: subpkg.clone(),
        target_paths: vec![file_a.clone(), file_b.clone()],
        exclude_globs: vec!["*b.ts".to_string()],
        ..Default::default()
    })
    .unwrap();
    assert_eq!(
        scan_res.summary.files_scanned, 1,
        "explicit single-file target matching --exclude must be filtered out"
    );
}

#[test]
fn r4_6_real_world_oss_fastapi_cobra_hono_precision_invariants() {
    let tmp = tempfile::tempdir().unwrap();

    // 1. FastAPI patterns: multi-except bypass (`except HTTPException: raise` before `except Exception:`),
    // `Annotated[Any, Doc(...)]`, polymorphic `isinstance(route, APIRoute)`, and `self.router.get` vs `self.router.post`
    fs::write(
        tmp.path().join("router.py"),
        r#"from typing import Annotated, Any

class BaseRoute: pass
class APIRoute(BaseRoute): pass
class HTTPException(Exception): pass
class Doc:
    def __init__(self, text: str) -> None:
        self.text = text

class RouterApp:
    def get(self, path: str, flag: bool) -> Any:
        """
        Register a GET path operation with detailed OpenAPI docs.
        """
        if flag:
            return self.router.get(path, True)
        return self.router.get(path, False)

    def post(self, path: str, flag: bool) -> Any:
        """
        Register a POST path operation with detailed OpenAPI docs.
        """
        if flag:
            return self.router.post(path, True)
        return self.router.post(path, False)

def handle_request(raw: str, route: BaseRoute, obj: Annotated[Any, Doc("payload")]) -> Any:
    return _dispatch_internal(raw, route, obj)

def _dispatch_internal(raw: str, route: BaseRoute, obj: Annotated[Any, Doc("payload")]) -> Any:
    try:
        parsed = len(raw)
    except HTTPException:
        raise
    except Exception as err:
        raise RuntimeError("bad body") from err

    if isinstance(route, APIRoute):
        return parsed
    if isinstance(obj, dict):
        return len(obj)
    return 0
"#,
    )
    .unwrap();

    // 2. Cobra Go godoc convention (`// ExecuteC executes the command.`)
    fs::write(
        tmp.path().join("command.go"),
        r#"package cobra

type Command struct {
    // parent is a parent command for this command.
    parent *Command
}

// ExecuteC executes the command.
func (c *Command) ExecuteC() error {
    return nil
}
"#,
    )
    .unwrap();

    // 3. Hono TS `.test.ts` file with `@ts-expect-error` and `{ req: {} } as any`
    fs::write(
        tmp.path().join("context.test.ts"),
        r#"export function testProxy() {
  // @ts-expect-error intentional negative type test
  const mock = {} as any;
  return mock;
}
"#,
    )
    .unwrap();

    let report = run_scan(&ScanOptions {
        root: tmp.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();

    let l1_findings: Vec<_> = report
        .findings
        .iter()
        .filter(|f| f.tier == SurgeryTier::L1)
        .collect();
    assert!(
        l1_findings.is_empty(),
        "Real-world FastAPI/Cobra/Hono idioms must produce 0 false-positive L1 findings; got: {:?}",
        l1_findings
    );
}
