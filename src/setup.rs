use anyhow::{Context, Result};
use std::fs;
use std::path::{Path, PathBuf};

pub const MANAGED_PREFIX: &str = "<!-- occam-managed-v1";
const RAW_SKILL_MD: &str = include_str!("../skills/occam/SKILL.md");
const RAW_COMMAND_MD: &str = include_str!("../skills/occam/commands/occam.md");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupAction {
    Installed,
    Updated,
    UpToDate,
    WouldInstall,
    SkippedUserModified,
    Uninstalled,
    WouldUninstall,
}

#[derive(Debug, Clone)]
pub struct InstalledTarget {
    pub agent: &'static str,
    pub path: PathBuf,
    pub action: SetupAction,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SetupOptions {
    pub dry_run: bool,
    pub force: bool,
    pub uninstall: bool,
}

/// Cross-platform user home lookup supporting macOS/Linux (`HOME`) and Windows (`USERPROFILE` / `HOMEDRIVE`+`HOMEPATH`).
pub fn resolve_user_home() -> Result<PathBuf> {
    if let Some(h) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(h));
    }
    if let Some(up) = std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(up));
    }
    if let (Some(drive), Some(path)) = (
        std::env::var_os("HOMEDRIVE"),
        std::env::var_os("HOMEPATH"),
    ) {
        let mut p = PathBuf::from(drive);
        p.push(path);
        return Ok(p);
    }
    anyhow::bail!("could not resolve user home directory from HOME or USERPROFILE")
}

pub fn run_setup(
    home_dir: &Path,
    project_dir: Option<&Path>,
    opts: SetupOptions,
) -> Result<Vec<InstalledTarget>> {
    let skill_payload = stamp_managed_payload(RAW_SKILL_MD);
    let command_payload = stamp_managed_payload(RAW_COMMAND_MD);
    let stop_root = project_dir.unwrap_or(home_dir);
    let planned = resolve_candidate_paths(
        home_dir,
        project_dir,
        opts.uninstall,
        &skill_payload,
        &command_payload,
    );
    let mut results = Vec::new();

    for (agent, dest, content) in planned {
        if opts.uninstall {
            if let Some(item) =
                uninstall_target(agent, dest, stop_root, opts.dry_run, opts.force)?
            {
                results.push(item);
            }
        } else {
            let item = apply_target(agent, dest, &content, opts.dry_run, opts.force)?;
            results.push(item);
        }
    }

    Ok(results)
}

pub fn install_for_home(
    home_dir: &Path,
    project_dir: Option<&Path>,
    dry_run: bool,
) -> Result<Vec<InstalledTarget>> {
    run_setup(
        home_dir,
        project_dir,
        SetupOptions {
            dry_run,
            force: false,
            uninstall: false,
        },
    )
}

fn resolve_candidate_paths(
    home_dir: &Path,
    project_dir: Option<&Path>,
    include_all_project_dirs: bool,
    skill_payload: &str,
    command_payload: &str,
) -> Vec<(&'static str, PathBuf, String)> {
    if let Some(proj) = project_dir {
        let mut out = Vec::new();
        // Avoid polluting a clean workspace with `.claude/` and `.cursor/` unless they already exist (or `--force` is used).
        if include_all_project_dirs || proj.join(".claude").exists() {
            out.push((
                "Claude Code (project)",
                proj.join(".claude/commands/occam.md"),
                command_payload.to_string(),
            ));
        }
        if include_all_project_dirs || proj.join(".cursor").exists() {
            out.push((
                "Cursor (project)",
                proj.join(".cursor/commands/occam.md"),
                command_payload.to_string(),
            ));
        }
        if include_all_project_dirs || proj.join(".pi").exists() {
            out.push((
                "Pi (project)",
                proj.join(".pi/prompts/occam.md"),
                command_payload.to_string(),
            ));
        }
        out.push((
            "Agent Skills (project)",
            proj.join(".agents/skills/occam/SKILL.md"),
            skill_payload.to_string(),
        ));
        return out;
    }

    let candidates: &[(&str, &str, &str, &str)] = &[
        ("Claude Code", ".claude", "commands/occam.md", command_payload),
        ("Claude Code", ".claude", "skills/occam/SKILL.md", skill_payload),
        ("Codex", ".codex", "skills/occam/SKILL.md", skill_payload),
        ("Cursor", ".cursor", "commands/occam.md", command_payload),
        ("Pi", ".pi/agent", "prompts/occam.md", command_payload),
        ("Pi", ".pi/agent", "skills/occam/SKILL.md", skill_payload),
        ("OpenCode", ".config/opencode", "command/occam.md", command_payload),
        ("OpenCode", ".config/opencode", "skills/occam/SKILL.md", skill_payload),
        ("Antigravity", ".gemini/antigravity", "skills/occam/SKILL.md", skill_payload),
    ];

    let mut out = Vec::new();
    for (agent, root_rel, sub_rel, content) in candidates {
        let agent_root = home_dir.join(root_rel);
        if agent_root.exists() {
            out.push((*agent, agent_root.join(sub_rel), (*content).to_string()));
        }
    }

    if out.is_empty() {
        out.push((
            "Universal Agent Skills",
            home_dir.join(".agents/skills/occam/SKILL.md"),
            skill_payload.to_string(),
        ));
    }

    out
}

fn apply_target(
    agent: &'static str,
    dest: PathBuf,
    content: &str,
    dry_run: bool,
    force: bool,
) -> Result<InstalledTarget> {
    if dest.exists() {
        let existing = fs::read_to_string(&dest)
            .with_context(|| format!("failed to read existing file {}", dest.display()))?;
        if existing == content {
            return Ok(InstalledTarget {
                agent,
                path: dest,
                action: SetupAction::UpToDate,
            });
        }
        if !verify_managed_integrity(&existing) && !force {
            return Ok(InstalledTarget {
                agent,
                path: dest,
                action: SetupAction::SkippedUserModified,
            });
        }
        if dry_run {
            return Ok(InstalledTarget {
                agent,
                path: dest,
                action: SetupAction::WouldInstall,
            });
        }
        fs::write(&dest, content)
            .with_context(|| format!("failed to update {}", dest.display()))?;
        return Ok(InstalledTarget {
            agent,
            path: dest,
            action: SetupAction::Updated,
        });
    }

    if dry_run {
        return Ok(InstalledTarget {
            agent,
            path: dest,
            action: SetupAction::WouldInstall,
        });
    }

    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }
    fs::write(&dest, content).with_context(|| format!("failed to write {}", dest.display()))?;

    Ok(InstalledTarget {
        agent,
        path: dest,
        action: SetupAction::Installed,
    })
}

fn uninstall_target(
    agent: &'static str,
    dest: PathBuf,
    stop_root: &Path,
    dry_run: bool,
    force: bool,
) -> Result<Option<InstalledTarget>> {
    if !dest.exists() {
        return Ok(None);
    }
    let existing = fs::read_to_string(&dest)
        .with_context(|| format!("failed to read {}", dest.display()))?;
    if !verify_managed_integrity(&existing) && !force {
        return Ok(Some(InstalledTarget {
            agent,
            path: dest,
            action: SetupAction::SkippedUserModified,
        }));
    }
    if dry_run {
        return Ok(Some(InstalledTarget {
            agent,
            path: dest,
            action: SetupAction::WouldUninstall,
        }));
    }
    fs::remove_file(&dest).with_context(|| format!("failed to remove {}", dest.display()))?;
    prune_empty_ancestors(&dest, stop_root, 3);

    Ok(Some(InstalledTarget {
        agent,
        path: dest,
        action: SetupAction::Uninstalled,
    }))
}

fn prune_empty_ancestors(removed_file: &Path, stop_root: &Path, max_levels: usize) {
    let mut cur = removed_file.parent();
    for _ in 0..max_levels {
        let Some(dir) = cur else { break };
        if dir == stop_root {
            break;
        }
        let is_empty = fs::read_dir(dir)
            .ok()
            .is_some_and(|mut it| it.next().is_none());
        if is_empty && fs::remove_dir(dir).is_ok() {
            cur = dir.parent();
        } else {
            break;
        }
    }
}

/// Replaces `<!-- occam-managed-v1 ... -->` with `<!-- occam-managed-v1 hash=<16hex> -->`
/// computed over all non-marker lines so user edits are detected even when the marker comment remains.
pub fn stamp_managed_payload(raw: &str) -> String {
    let stripped = strip_managed_marker_line(raw);
    let digest = fnv1a_64_hex(&stripped);
    let marker_line = format!("<!-- occam-managed-v1 hash={digest} -->");

    let mut out_lines = Vec::new();
    let mut inserted = false;
    for line in raw.lines() {
        if line.trim().starts_with(MANAGED_PREFIX) {
            out_lines.push(marker_line.clone());
            inserted = true;
        } else {
            out_lines.push(line.to_string());
        }
    }
    if !inserted {
        out_lines.push(marker_line);
    }
    let mut joined = out_lines.join("\n");
    if raw.ends_with('\n') {
        joined.push('\n');
    }
    joined
}

pub fn verify_managed_integrity(content: &str) -> bool {
    let Some(marker_line) = content
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with(MANAGED_PREFIX) && l.ends_with("-->"))
    else {
        return false;
    };
    let Some(hash_idx) = marker_line.find("hash=") else {
        return false;
    };
    let recorded_hex: String = marker_line[hash_idx + 5..]
        .chars()
        .take_while(|c| c.is_ascii_hexdigit())
        .collect();
    if recorded_hex.len() != 16 {
        return false;
    }
    let body = strip_managed_marker_line(content);
    fnv1a_64_hex(&body) == recorded_hex
}

fn strip_managed_marker_line(content: &str) -> String {
    content
        .lines()
        .filter(|l| !l.trim().starts_with(MANAGED_PREFIX))
        .collect::<Vec<_>>()
        .join("\n")
}

const FNV1A_64_OFFSET: u64 = 0xcbf29ce484222325;
const FNV1A_64_PRIME: u64 = 0x100000001b3;

fn fnv1a_64_hex(s: &str) -> String {
    let mut hash: u64 = FNV1A_64_OFFSET;
    for byte in s.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV1A_64_PRIME);
    }
    format!("{hash:016x}")
}
