use crate::ir::Span;
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileDiffCoverage {
    EntireFile,
    Hunks(Vec<Span>),
}

impl FileDiffCoverage {
    pub fn overlaps(&self, span: &Span) -> bool {
        match self {
            Self::EntireFile => true,
            Self::Hunks(hunks) => span.overlaps(hunks),
        }
    }

    pub fn contains_entire_span(&self, span: &Span) -> bool {
        match self {
            Self::EntireFile => true,
            Self::Hunks(hunks) => hunks
                .iter()
                .any(|h| h.start_line <= span.start_line && span.end_line <= h.end_line),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct DiffScope {
    /// Path relative to the scan `root_dir` (forward-slash normalized) -> diff coverage.
    pub files: HashMap<String, FileDiffCoverage>,
    /// Files that are completely new (untracked or added from /dev/null).
    pub newly_added_files: HashSet<String>,
}

impl DiffScope {
    pub fn collect(scan_root: &Path, base_ref: Option<&str>) -> Result<Self> {
        let scan_root = scan_root.canonicalize().with_context(|| {
            format!(
                "scan root does not exist or cannot be resolved: {}",
                scan_root.display()
            )
        })?;

        let toplevel_out = Command::new("git")
            .current_dir(&scan_root)
            .args(["rev-parse", "--show-toplevel"])
            .output()
            .context("failed to execute `git rev-parse --show-toplevel`")?;

        if !toplevel_out.status.success() {
            let stderr = String::from_utf8_lossy(&toplevel_out.stderr);
            anyhow::bail!(
                "`--diff` requires a git repository (at {}): {}",
                scan_root.display(),
                stderr.trim()
            );
        }

        let git_toplevel = PathBuf::from(String::from_utf8_lossy(&toplevel_out.stdout).trim())
            .canonicalize()
            .context("failed to canonicalize git toplevel directory")?;

        let has_head = Command::new("git")
            .current_dir(&git_toplevel)
            .args(["rev-parse", "--verify", "HEAD"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);

        let mut combined_raw = String::new();

        if let Some(base) = base_ref {
            combined_raw.push_str(&run_git_diff(&git_toplevel, &[base])?);
        } else if has_head {
            combined_raw.push_str(&run_git_diff(&git_toplevel, &["HEAD"])?);
        } else {
            // Unborn branch (no commits yet): combine unstaged working-tree diff + staged index diff!
            combined_raw.push_str(&run_git_diff(&git_toplevel, &[])?);
            combined_raw.push('\n');
            combined_raw.push_str(&run_git_diff(&git_toplevel, &["--cached"])?);
        }

        let repo_rel = Self::parse_unified_diff(&combined_raw);

        let mut mapped_files: HashMap<String, FileDiffCoverage> = HashMap::new();
        let mut mapped_new = HashSet::new();

        for (rel_to_git, cov) in repo_rel.files {
            let abs_path = git_toplevel.join(&rel_to_git);
            let key = match abs_path.strip_prefix(&scan_root) {
                Ok(rel_to_scan) => normalize_rel_path(rel_to_scan),
                Err(_) => normalize_rel_path(&abs_path),
            };
            if repo_rel.newly_added_files.contains(&rel_to_git) {
                mapped_new.insert(key.clone());
                mapped_files.insert(key, FileDiffCoverage::EntireFile);
            } else {
                merge_coverage(&mut mapped_files, key, cov);
            }
        }

        // Untracked files: pass `-c core.quotePath=false` and `-z` NUL-delimited output so Unicode/spaces never break.
        if base_ref.is_none() {
            let untracked = Command::new("git")
                .current_dir(&git_toplevel)
                .args([
                    "-c",
                    "core.quotePath=false",
                    "ls-files",
                    "--others",
                    "--exclude-standard",
                    "--full-name",
                    "-z",
                ])
                .output()
                .context("failed to list untracked files via git ls-files")?;
            if !untracked.status.success() {
                let stderr = String::from_utf8_lossy(&untracked.stderr);
                anyhow::bail!("git ls-files failed: {}", stderr.trim());
            }
            for entry in String::from_utf8_lossy(&untracked.stdout).split('\0') {
                let trimmed = entry.trim_matches(['\r', '\n']);
                if trimmed.is_empty() {
                    continue;
                }
                let abs_path = git_toplevel.join(trimmed);
                let key = match abs_path.strip_prefix(&scan_root) {
                    Ok(rel_to_scan) => normalize_rel_path(rel_to_scan),
                    Err(_) => normalize_rel_path(&abs_path),
                };
                mapped_new.insert(key.clone());
                mapped_files.insert(key, FileDiffCoverage::EntireFile);
            }
        }

        Ok(Self {
            files: mapped_files,
            newly_added_files: mapped_new,
        })
    }

    pub fn parse_unified_diff(diff_text: &str) -> Self {
        let mut files: HashMap<String, FileDiffCoverage> = HashMap::new();
        let mut newly_added_files = HashSet::new();
        let mut current_file: Option<String> = None;
        let mut prev_was_dev_null = false;

        for line in diff_text.lines() {
            if let Some(rest) = line.strip_prefix("--- ") {
                let unquoted = unquote_git_path(rest.trim());
                prev_was_dev_null = unquoted == "/dev/null";
            } else if let Some(rest) = line.strip_prefix("+++ ") {
                let unquoted = unquote_git_path(rest.trim());
                if unquoted == "/dev/null" {
                    current_file = None;
                } else {
                    let clean = strip_diff_prefix(&unquoted).replace('\\', "/");
                    if prev_was_dev_null {
                        newly_added_files.insert(clean.clone());
                        files.insert(clean.clone(), FileDiffCoverage::EntireFile);
                    }
                    current_file = Some(clean);
                }
                prev_was_dev_null = false;
            } else if let Some(rest) = line.strip_prefix("@@ ") {
                let Some(path) = current_file.as_ref() else {
                    continue;
                };
                if let Some(span) = parse_new_hunk_range(rest) {
                    merge_coverage(
                        &mut files,
                        path.clone(),
                        FileDiffCoverage::Hunks(vec![span]),
                    );
                }
            }
        }

        Self {
            files,
            newly_added_files,
        }
    }

    pub fn file_overlaps(&self, file_key: &str, span: &Span) -> bool {
        self.files
            .get(file_key)
            .is_some_and(|cov| cov.overlaps(span))
    }

    pub fn is_span_newly_added(&self, file_key: &str, span: &Span) -> bool {
        if self.newly_added_files.contains(file_key) {
            return true;
        }
        self.files
            .get(file_key)
            .is_some_and(|cov| cov.contains_entire_span(span))
    }
}

fn run_git_diff(git_toplevel: &Path, extra_args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("git");
    cmd.current_dir(git_toplevel).args([
        "-c",
        "core.quotePath=false",
        "diff",
        "--unified=0",
        "--no-color",
        "--no-ext-diff",
        "--src-prefix=a/",
        "--dst-prefix=b/",
    ]);
    cmd.args(extra_args);
    let output = cmd.output().context("failed to invoke git diff")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("git diff exited with error: {}", stderr.trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn merge_coverage(
    map: &mut HashMap<String, FileDiffCoverage>,
    key: String,
    incoming: FileDiffCoverage,
) {
    match (map.get_mut(&key), incoming) {
        (Some(FileDiffCoverage::EntireFile), _) => {}
        (_, FileDiffCoverage::EntireFile) => {
            map.insert(key, FileDiffCoverage::EntireFile);
        }
        (Some(FileDiffCoverage::Hunks(existing)), FileDiffCoverage::Hunks(more)) => {
            existing.extend(more);
        }
        (None, cov) => {
            map.insert(key, cov);
        }
    }
}

fn strip_diff_prefix(path: &str) -> &str {
    for prefix in ["b/", "w/", "i/", "c/"] {
        if let Some(rest) = path.strip_prefix(prefix) {
            return rest;
        }
    }
    path
}

/// Decodes C-style quoted Git paths (e.g. `"b/\346\250\241\345\235\227/a.ts"`) into valid UTF-8.
pub fn unquote_git_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if !(trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2) {
        return trimmed.to_string();
    }
    let inner = &trimmed[1..trimmed.len() - 1];
    let mut bytes = Vec::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch != '\\' {
            let mut buf = [0u8; 4];
            bytes.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            continue;
        }
        match chars.peek().copied() {
            Some(d @ '0'..='7') => {
                chars.next();
                let mut val = (d as u8) - b'0';
                for _ in 0..2 {
                    if let Some(nd @ '0'..='7') = chars.peek().copied() {
                        chars.next();
                        val = val.wrapping_mul(8).wrapping_add((nd as u8) - b'0');
                    } else {
                        break;
                    }
                }
                bytes.push(val);
            }
            Some('n') => {
                chars.next();
                bytes.push(b'\n');
            }
            Some('t') => {
                chars.next();
                bytes.push(b'\t');
            }
            Some('\\') => {
                chars.next();
                bytes.push(b'\\');
            }
            Some('"') => {
                chars.next();
                bytes.push(b'"');
            }
            Some(other) => {
                chars.next();
                let mut buf = [0u8; 4];
                bytes.extend_from_slice(other.encode_utf8(&mut buf).as_bytes());
            }
            None => bytes.push(b'\\'),
        }
    }

    String::from_utf8_lossy(&bytes).into_owned()
}

pub fn normalize_rel_path(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

fn parse_new_hunk_range(after_at: &str) -> Option<Span> {
    let header_end = after_at.find(" @@")?;
    let header = &after_at[..header_end];
    let plus_part = header.split_whitespace().find(|part| part.starts_with('+'))?;
    let coords = &plus_part[1..];
    let (start_str, count_str) = match coords.split_once(',') {
        Some((s, c)) => (s, c),
        None => (coords, "1"),
    };
    let start: usize = start_str.parse().ok()?;
    let count: usize = count_str.parse().ok()?;
    if count == 0 {
        return None;
    }
    Some(Span::new(start, start + count - 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_unified_zero_diff_hunks_quoted_unicode_and_mnemonic_prefixes() {
        let sample = "\
diff --git a/src/service.ts b/src/service.ts
--- i/src/service.ts
+++ w/src/service.ts
@@ -10,0 +11,14 @@
@@ -40,2 +55 @@
diff --git \"a/\\346\\250\\241\\345\\235\\227/a.ts\" \"b/\\346\\250\\241\\345\\235\\227/a.ts\"
new file mode 100644
--- /dev/null
+++ \"b/\\346\\250\\241\\345\\235\\227/a.ts\"
@@ -0,0 +1,8 @@
";
        let scope = DiffScope::parse_unified_diff(sample);
        assert!(scope.file_overlaps("src/service.ts", &Span::new(12, 20)));
        assert!(scope.is_span_newly_added("src/service.ts", &Span::new(12, 20)));
        assert!(!scope.is_span_newly_added("src/service.ts", &Span::new(10, 20)));
        assert!(scope.newly_added_files.contains("模块/a.ts"));
        assert!(scope.file_overlaps("模块/a.ts", &Span::new(1, 5)));
    }
}
