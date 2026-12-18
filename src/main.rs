use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use occam::ir::{EvidenceReport, SurgeryTier};
use occam::mcp;
use occam::scanner::{run_scan, ScanOptions};
use occam::setup::{self, SetupAction, SetupOptions};
use occam::verify::run_verify_with_timeout;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Parser)]
#[command(
    name = "occam",
    version,
    about = "Parse at the boundary. Trust the core. Cut everything else.",
    long_about = "Deterministic 5-language AST trust-boundary & anti-bloat evidence engine for developers and coding agents."
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Extract AST trust-boundary and AI code-smell evidence from a git diff or path
    Analyze {
        /// Optional target files or directories (defaults to --root)
        paths: Vec<PathBuf>,

        /// Restrict emitted findings to active git diff hunks (while still resolving full call graph)
        #[arg(long)]
        diff: bool,

        /// Optional git base ref for --diff (e.g. main, HEAD~1)
        #[arg(long)]
        base: Option<String>,

        /// Repository or subdirectory root
        #[arg(long, default_value = ".")]
        root: PathBuf,

        /// Include generated code directories and @generated files
        #[arg(long)]
        include_generated: bool,

        /// Additional glob patterns to exclude (repeatable)
        #[arg(long = "exclude")]
        exclude_globs: Vec<String>,

        /// Emit structured JSON evidence for Agent Skill consumption
        #[arg(long)]
        json: bool,
    },

    /// Run native project typechecker, compiler, and test gates after L1 surgical edits
    Verify {
        /// Project root directory
        #[arg(long, default_value = ".")]
        root: PathBuf,

        /// Optional custom verification shell command overriding auto-detection
        #[arg(long)]
        cmd: Option<String>,

        /// Timeout per verification check in seconds
        #[arg(long, default_value_t = 120)]
        timeout_secs: u64,

        /// Emit structured JSON verification report
        #[arg(long)]
        json: bool,
    },

    /// Register or remove the on-demand /occam slash command and SKILL.md (zero background hooks)
    Setup {
        /// Install into a specific project directory (.claude / .cursor / .agents) instead of user home
        #[arg(long)]
        project: Option<PathBuf>,

        /// Preview target paths without writing or deleting files
        #[arg(long)]
        dry_run: bool,

        /// Overwrite existing user-modified command/skill files
        #[arg(long)]
        force: bool,

        /// Remove Occam-managed command/skill files
        #[arg(long)]
        uninstall: bool,
    },

    /// Run optional stdio MCP server exposing occam_analyze and occam_verify
    Mcp,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Analyze {
            paths,
            diff,
            base,
            root,
            include_generated,
            exclude_globs,
            json,
        } => {
            let canon_root = root.canonicalize().with_context(|| {
                format!(
                    "`--root` path does not exist or cannot be accessed: {}",
                    root.display()
                )
            })?;
            let report = run_scan(&ScanOptions {
                root: canon_root,
                target_paths: paths,
                diff_only: diff || base.is_some(),
                diff_base: base,
                include_generated,
                exclude_globs,
            })?;

            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print_human_report(&report);
            }
        }
        Commands::Verify {
            root,
            cmd,
            timeout_secs,
            json,
        } => run_verify_cmd(root, cmd, timeout_secs, json)?,
        Commands::Setup {
            project,
            dry_run,
            force,
            uninstall,
        } => run_setup_cmd(project, dry_run, force, uninstall)?,
        Commands::Mcp => mcp::serve_stdio()?,
    }

    Ok(())
}

fn run_verify_cmd(
    root: PathBuf,
    cmd: Option<String>,
    timeout_secs: u64,
    json: bool,
) -> Result<()> {
    let canon_root = root.canonicalize().with_context(|| {
        format!(
            "`--root` path does not exist or cannot be accessed: {}",
            root.display()
        )
    })?;
    let report =
        run_verify_with_timeout(&canon_root, cmd.as_deref(), Duration::from_secs(timeout_secs))?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else if report.no_checks_detected {
        println!(
            "occam verify: no build/test manifest detected in {} (skipping verification gate)",
            report.root
        );
    } else {
        for c in &report.checks {
            let status = if c.passed {
                "PASS"
            } else if c.timed_out {
                "TIMEOUT"
            } else {
                "FAIL"
            };
            println!(
                "[{status}] ({}) `{}` ({} ms)",
                c.ecosystem, c.command, c.duration_ms
            );
            if !c.passed && !c.output_tail.is_empty() {
                println!("{}", c.output_tail);
            }
        }
    }
    if !report.all_passed {
        bail!("verification failed");
    }
    Ok(())
}

fn run_setup_cmd(
    project: Option<PathBuf>,
    dry_run: bool,
    force: bool,
    uninstall: bool,
) -> Result<()> {
    let home = setup::resolve_user_home()?;
    let targets = setup::run_setup(
        &home,
        project.as_deref(),
        SetupOptions {
            dry_run,
            force,
            uninstall,
        },
    )?;
    println!(
        "occam setup ({}{}):",
        if uninstall { "uninstall" } else { "install" },
        if dry_run {
            ", dry-run"
        } else {
            ", zero background hooks"
        }
    );
    for t in targets {
        let label = match t.action {
            SetupAction::Installed => "installed",
            SetupAction::Updated => "updated",
            SetupAction::UpToDate => "up-to-date",
            SetupAction::WouldInstall => "would install",
            SetupAction::SkippedUserModified => {
                "skipped (user-modified; pass --force to overwrite)"
            }
            SetupAction::Uninstalled => "removed",
            SetupAction::WouldUninstall => "would remove",
        };
        println!("  [{}] {} -> {}", t.agent, label, t.path.display());
    }
    Ok(())
}

fn print_human_report(report: &EvidenceReport) {
    println!("occam — {}", report.philosophy);
    println!(
        "scope: {} | files: {} (skipped: {}, generated: {}) | functions: {} | lines: {}",
        report.scope,
        report.summary.files_scanned,
        report.summary.files_skipped,
        report.summary.skipped_generated_files,
        report.summary.functions_scanned,
        report.summary.total_lines_scanned
    );
    println!(
        "candidates: {} L1 (safe auto-trim) | {} L2 (contract / structural review)\n",
        report.summary.l1_auto_trim_candidates, report.summary.l2_structural_review_candidates
    );

    if report.findings.is_empty() {
        println!("No over-defensive guards or structural bloat detected.");
        return;
    }

    for f in &report.findings {
        let tier = match f.tier {
            SurgeryTier::L1 => "L1",
            SurgeryTier::L2 => "L2",
        };
        let boundary_note = f
            .trust_context
            .as_ref()
            .map(|tc| match (tc.hard_boundary_distance, tc.public_api_distance) {
                (Some(h), _) => format!(" [hard_dist={h}]"),
                (None, Some(p)) => format!(" [pub_dist={p}]"),
                (None, None) => " [internal]".to_string(),
            })
            .unwrap_or_default();

        println!(
            "{} [{}] {}:{}-{}{} — {}",
            f.id,
            tier,
            f.file,
            f.span.start_line,
            f.span.end_line,
            boundary_note,
            f.summary
        );
        if !f.snippet.is_empty() {
            println!("    {}", f.snippet);
        }
    }
}
