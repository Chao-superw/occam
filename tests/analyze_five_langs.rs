use occam::ir::{FindingKind, Language, SurgeryTier};
use occam::scanner::{run_scan, ScanOptions};
use occam::setup::install_for_home;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

#[test]
fn detects_trust_boundaries_and_smells_across_all_five_languages() {
    let root = fixtures_dir();
    let report = run_scan(&ScanOptions {
        root: root.clone(),
        ..Default::default()
    })
    .expect("scan fixtures");

    assert_eq!(report.summary.files_scanned, 5);

    // 1. TypeScript: boundary handler's catch is NOT flagged, while internal computeOrderTotal
    // at boundary_distance == 2 IS flagged for swallowed exception, paranoid guards, type escape,
    // single-use wrapper, narrating comment, verbose identifier, magic literal, and AST clone!
    let ts_findings: Vec<_> = report
        .findings
        .iter()
        .filter(|f| f.language == Language::TypeScript)
        .collect();
    assert!(
        !ts_findings
            .iter()
            .any(|f| f.function.as_deref() == Some("handleCheckout")
                && f.kind == FindingKind::SwallowedException),
        "external boundary handler catch should not be falsely flagged"
    );
    assert!(ts_findings
        .iter()
        .any(|f| f.kind == FindingKind::SingleUseWrapper
            && f.function.as_deref() == Some("forwardOrderComputation")));
    let ts_internal_guard = ts_findings
        .iter()
        .find(|f| {
            f.kind == FindingKind::ParanoidInternalGuard
                && f.function.as_deref() == Some("computeOrderTotal")
        })
        .expect("TS paranoid internal guard detected");
    assert_eq!(
        ts_internal_guard
            .trust_context
            .as_ref()
            .and_then(|tc| tc.boundary_distance),
        Some(2),
        "computeOrderTotal is 2 hops inside trusted call graph"
    );
    assert!(ts_findings.iter().any(|f| f.kind == FindingKind::TypeEscape));
    assert!(ts_findings
        .iter()
        .any(|f| f.kind == FindingKind::NarratingComment));
    assert!(ts_findings
        .iter()
        .any(|f| f.kind == FindingKind::VerboseOrMagicNoise));
    assert!(ts_findings
        .iter()
        .any(|f| f.kind == FindingKind::SwallowedException && f.tier == SurgeryTier::L2));

    // 2. Python: _compute_rebate (boundary_distance == 1) flags isinstance, getattr, # type: ignore, except Exception
    let py_findings: Vec<_> = report
        .findings
        .iter()
        .filter(|f| f.language == Language::Python)
        .collect();
    assert!(py_findings
        .iter()
        .any(|f| f.kind == FindingKind::ParanoidInternalGuard));
    assert!(py_findings.iter().any(|f| f.kind == FindingKind::TypeEscape));
    assert!(py_findings
        .iter()
        .any(|f| f.kind == FindingKind::SwallowedException));

    // 3. Go: discarded `_ = settleCharge(&c)` and swallowed `if err != nil { log.Println(err); return nil }`
    let go_findings: Vec<_> = report
        .findings
        .iter()
        .filter(|f| f.language == Language::Go)
        .collect();
    assert!(go_findings
        .iter()
        .any(|f| f.kind == FindingKind::SwallowedException
            && f.function.as_deref() == Some("settleCharge")));
    assert!(go_findings
        .iter()
        .any(|f| f.kind == FindingKind::ParanoidInternalGuard));

    // 4. Rust: excessive `.clone()`, `.unwrap_or_default()`, `let _ = record_audit(...)`, `Err(_) => Default::default()`
    let rs_findings: Vec<_> = report
        .findings
        .iter()
        .filter(|f| f.language == Language::Rust)
        .collect();
    assert!(rs_findings
        .iter()
        .any(|f| f.kind == FindingKind::ParanoidInternalGuard
            && f.summary.contains(".clone()")));
    assert!(rs_findings
        .iter()
        .any(|f| f.kind == FindingKind::SwallowedException));

    // 5. Java: @SuppressWarnings("unchecked"), cascaded `!= null`, and `catch (Exception e) { return emptyList(); }`
    let java_findings: Vec<_> = report
        .findings
        .iter()
        .filter(|f| f.language == Language::Java)
        .collect();
    assert!(java_findings
        .iter()
        .any(|f| f.kind == FindingKind::ParanoidInternalGuard));
    assert!(java_findings
        .iter()
        .any(|f| f.kind == FindingKind::SwallowedException));
}

#[test]
fn diff_mode_restricts_findings_to_changed_hunks_while_preserving_call_graph() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = tmp.path();

    let run_git = |args: &[&str]| {
        let status = Command::new("git")
            .current_dir(repo)
            .args(args)
            .status()
            .expect("git command");
        assert!(status.success(), "git {:?} failed", args);
    };

    run_git(&["init", "-b", "main"]);
    run_git(&["config", "user.email", "test@occam.dev"]);
    run_git(&["config", "user.name", "Occam Test"]);

    let initial = "\
export function handleApi(req: Request): number {
  const data = JSON.parse('{}');
  return cleanHelper(data);
}

function legacyUntouched(x: number): number {
  try {
    return x as any;
  } catch (e) {
    return 0;
  }
}

function cleanHelper(n: number): number {
  return n + 1;
}
";
    fs::write(repo.join("app.ts"), initial).unwrap();
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "initial"]);

    // Modify ONLY cleanHelper with paranoid AI defensive bloat, leaving legacyUntouched untouched!
    let modified = "\
export function handleApi(req: Request): number {
  const data = JSON.parse('{}');
  return cleanHelper(data);
}

function legacyUntouched(x: number): number {
  try {
    return x as any;
  } catch (e) {
    return 0;
  }
}

function cleanHelper(n: number): number {
  if (typeof n !== 'number') {
    return 0;
  }
  return n + 1;
}
";
    fs::write(repo.join("app.ts"), modified).unwrap();

    let report = run_scan(&ScanOptions {
        root: repo.to_path_buf(),
        diff_only: true,
        ..Default::default()
    })
    .expect("diff scan");

    assert!(
        !report
            .findings
            .iter()
            .any(|f| f.function.as_deref() == Some("legacyUntouched")),
        "untouched legacy functions outside git diff must not trigger findings"
    );
    let hit = report
        .findings
        .iter()
        .find(|f| f.function.as_deref() == Some("cleanHelper"))
        .expect("newly added paranoid guard in diff must be caught");
    assert_eq!(
        hit.trust_context.as_ref().and_then(|t| t.boundary_distance),
        Some(1),
        "whole-file call graph still resolves boundary_distance=1 in diff mode"
    );
}

#[test]
fn setup_installs_only_into_detected_agent_directories_without_hooks() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path();
    fs::create_dir_all(home.join(".claude")).unwrap();
    fs::create_dir_all(home.join(".codex")).unwrap();

    let installed = install_for_home(home, None, false).expect("install");
    assert_eq!(installed.len(), 3);
    assert!(home.join(".claude/commands/occam.md").exists());
    assert!(home.join(".claude/skills/occam/SKILL.md").exists());
    assert!(home.join(".codex/skills/occam/SKILL.md").exists());
    assert!(!home.join(".cursor").exists());
    assert!(!home.join(".claude/settings.json").exists(), "zero background hooks touched");
}
