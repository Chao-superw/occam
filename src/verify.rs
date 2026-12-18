use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const DEFAULT_VERIFY_TIMEOUT_SECS: u64 = 120;
const PROCESS_POLL_INTERVAL_MS: u64 = 20;
const KILL_DRAIN_GRACE_MS: u64 = 30;
const MAX_VERIFY_ANCESTOR_DEPTH: usize = 4;
const OUTPUT_TAIL_MAX_LINES: usize = 20;
const MAX_OUTPUT_TAIL_CHARS: usize = 4096;
const MAX_CAPTURED_STREAM_BYTES: usize = 256 * 1024;

impl CheckRunResult {
    fn failed(
        ecosystem: String,
        command: String,
        timed_out: bool,
        duration_ms: u128,
        output_tail: String,
    ) -> Self {
        Self {
            ecosystem,
            command,
            passed: false,
            timed_out,
            exit_code: None,
            duration_ms,
            output_tail,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckRunResult {
    pub ecosystem: String,
    pub command: String,
    pub passed: bool,
    pub timed_out: bool,
    pub exit_code: Option<i32>,
    pub duration_ms: u128,
    pub output_tail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyReport {
    pub root: String,
    pub all_passed: bool,
    pub no_checks_detected: bool,
    pub checks: Vec<CheckRunResult>,
}

pub fn run_verify(root: &Path, custom_cmd: Option<&str>) -> Result<VerifyReport> {
    run_verify_with_timeout(
        root,
        custom_cmd,
        Duration::from_secs(DEFAULT_VERIFY_TIMEOUT_SECS),
    )
}

pub fn run_verify_with_timeout(
    root: &Path,
    custom_cmd: Option<&str>,
    timeout: Duration,
) -> Result<VerifyReport> {
    let root = root.canonicalize().with_context(|| {
        format!(
            "verify root does not exist or is inaccessible: {}",
            root.display()
        )
    })?;

    let (exec_dir, planned) = if let Some(cmd) = custom_cmd {
        (root.clone(), vec![("custom".to_string(), shell_argv(cmd))])
    } else {
        resolve_manifest_dir_and_checks(&root)
    };

    if planned.is_empty() {
        // When a directory has no build/test manifest (e.g. plain scripts), do NOT fail with exit!=0,
        // otherwise the Agent would falsely revert valid L1 edits!
        return Ok(VerifyReport {
            root: root.display().to_string(),
            all_passed: true,
            no_checks_detected: true,
            checks: Vec::new(),
        });
    }

    let mut results = Vec::with_capacity(planned.len());
    for (eco, argv) in planned {
        results.push(run_single_check(&exec_dir, eco, &argv, timeout));
    }

    let all_passed = results.iter().all(|r| r.passed);
    Ok(VerifyReport {
        root: exec_dir.display().to_string(),
        all_passed,
        no_checks_detected: false,
        checks: results,
    })
}

fn shell_argv(cmd: &str) -> Vec<String> {
    if cfg!(windows) {
        vec!["cmd".to_string(), "/C".to_string(), cmd.to_string()]
    } else {
        vec!["sh".to_string(), "-c".to_string(), cmd.to_string()]
    }
}

fn run_single_check(
    workdir: &Path,
    ecosystem: String,
    argv: &[String],
    timeout: Duration,
) -> CheckRunResult {
    let start = Instant::now();
    let display_cmd = argv.join(" ");

    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .current_dir(workdir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Isolate the verification command in its own process group (PGID == child PID)
        // so timeouts kill spawned test workers/grandchildren and close inherited pipe write FDs!
        cmd.process_group(0);
    }
    let child_res = cmd.spawn();

    let mut child = match child_res {
        Ok(c) => c,
        Err(err) => {
            return CheckRunResult::failed(
                ecosystem,
                display_cmd,
                false,
                start.elapsed().as_millis(),
                format!("failed to spawn command: {err}"),
            );
        }
    };

    // Drain stdout and stderr concurrently on reader threads so pipe buffers (>16KB..64KB) NEVER deadlock!
    let rx_out = spawn_bounded_pipe_drainer(child.stdout.take());
    let rx_err = spawn_bounded_pipe_drainer(child.stderr.take());

    let poll_interval = Duration::from_millis(PROCESS_POLL_INTERVAL_MS);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let stdout_tail = rx_out
                    .recv_timeout(Duration::from_secs(2))
                    .unwrap_or_default();
                let stderr_tail = rx_err
                    .recv_timeout(Duration::from_secs(2))
                    .unwrap_or_default();
                let exit_code = status.code();
                // pytest exit code 5 means "No tests were collected" — treat as non-failing skip!
                let pytest_no_tests = ecosystem == "python-test" && exit_code == Some(5);
                let passed = status.success() || pytest_no_tests;
                let combined = format!("{}\n{}", stdout_tail.trim(), stderr_tail.trim());
                let mut tail = extract_output_tail(&combined);
                if tail.is_empty() && pytest_no_tests {
                    tail = "pytest: no tests collected (exit code 5, treated as skipped)".to_string();
                }
                return CheckRunResult {
                    ecosystem,
                    command: display_cmd,
                    passed,
                    timed_out: false,
                    exit_code,
                    duration_ms: start.elapsed().as_millis(),
                    output_tail: tail,
                };
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    terminate_process_tree(&mut child);
                    let _ = rx_out.recv_timeout(Duration::from_millis(KILL_DRAIN_GRACE_MS));
                    let _ = rx_err.recv_timeout(Duration::from_millis(KILL_DRAIN_GRACE_MS));
                    return CheckRunResult::failed(
                        ecosystem,
                        display_cmd,
                        true,
                        start.elapsed().as_millis(),
                        format!("verification command timed out after {}s", timeout.as_secs()),
                    );
                }
                thread::sleep(poll_interval);
            }
            Err(err) => {
                return CheckRunResult::failed(
                    ecosystem,
                    display_cmd,
                    false,
                    start.elapsed().as_millis(),
                    format!("error polling process: {err}"),
                );
            }
        }
    }
}

fn terminate_process_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let pgid_arg = format!("-{}", child.id());
        let _ = Command::new("kill")
            .args(["-9", "--", &pgid_arg])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(windows)]
    {
        let pid_arg = child.id().to_string();
        let _ = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid_arg])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn spawn_bounded_pipe_drainer<R: Read + Send + 'static>(pipe: Option<R>) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::sync_channel(1);
    if let Some(mut reader) = pipe {
        thread::spawn(move || {
            let mut ring: Vec<u8> = Vec::new();
            let mut buf = [0u8; 8192];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                ring.extend_from_slice(&buf[..n]);
                if ring.len() > MAX_CAPTURED_STREAM_BYTES * 2 {
                    let drop_count = ring.len() - MAX_CAPTURED_STREAM_BYTES;
                    ring.drain(..drop_count);
                }
            }
            if ring.len() > MAX_CAPTURED_STREAM_BYTES {
                let drop_count = ring.len() - MAX_CAPTURED_STREAM_BYTES;
                ring.drain(..drop_count);
            }
            let _ = tx.send(String::from_utf8_lossy(&ring).into_owned());
        });
    } else {
        let _ = tx.send(String::new());
    }
    rx
}

fn extract_output_tail(combined: &str) -> String {
    let joined = combined
        .lines()
        .filter(|l| !l.trim().is_empty())
        .rev()
        .take(OUTPUT_TAIL_MAX_LINES)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n");
    let total_chars = joined.chars().count();
    if total_chars > MAX_OUTPUT_TAIL_CHARS {
        joined
            .chars()
            .skip(total_chars - MAX_OUTPUT_TAIL_CHARS)
            .collect()
    } else {
        joined
    }
}

fn resolve_manifest_dir_and_checks(root: &Path) -> (PathBuf, Vec<(String, Vec<String>)>) {
    for anc in root.ancestors().take(MAX_VERIFY_ANCESTOR_DEPTH) {
        let checks = detect_checks(anc);
        if !checks.is_empty() {
            return (anc.to_path_buf(), checks);
        }
        if anc.join(".git").exists() {
            break;
        }
    }
    (root.to_path_buf(), Vec::new())
}

pub fn detect_checks(root: &Path) -> Vec<(String, Vec<String>)> {
    let mut checks = Vec::new();

    if root.join("Cargo.toml").is_file() {
        checks.push((
            "rust".to_string(),
            vec![
                "cargo".to_string(),
                "test".to_string(),
                "--quiet".to_string(),
            ],
        ));
    }

    detect_ts_and_node_checks(root, &mut checks);

    if root.join("go.mod").is_file() {
        checks.push((
            "go".to_string(),
            vec!["go".to_string(), "test".to_string(), "./...".to_string()],
        ));
    }

    detect_python_checks(root, &mut checks);
    detect_java_checks(root, &mut checks);

    checks
}

fn detect_ts_and_node_checks(root: &Path, checks: &mut Vec<(String, Vec<String>)>) {
    if root.join("tsconfig.json").is_file() {
        let tsc_bin_name = if cfg!(windows) { "tsc.cmd" } else { "tsc" };
        let npx_bin_name = if cfg!(windows) { "npx.cmd" } else { "npx" };
        if let Some(local_or_hoisted_tsc) = find_ancestor_node_bin(root, tsc_bin_name) {
            checks.push((
                "typescript".to_string(),
                vec![
                    local_or_hoisted_tsc.to_string_lossy().to_string(),
                    "--noEmit".to_string(),
                ],
            ));
        } else {
            checks.push((
                "typescript".to_string(),
                vec![
                    npx_bin_name.to_string(),
                    "--no-install".to_string(),
                    "tsc".to_string(),
                    "--noEmit".to_string(),
                ],
            ));
        }
    }

    let pkg_json = root.join("package.json");
    if pkg_json.is_file()
        && let Ok(raw) = fs::read_to_string(&pkg_json)
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw)
        && let Some(test_script) = val
            .get("scripts")
            .and_then(|s| s.get("test"))
            .and_then(serde_json::Value::as_str)
        && !test_script.contains("no test specified")
    {
        if has_ancestor_lockfile(root, "pnpm-lock.yaml") {
            push_check(checks, "node-test", &[platform_bin("pnpm", "pnpm.cmd"), "test"]);
        } else if has_ancestor_lockfile(root, "yarn.lock") {
            push_check(
                checks,
                "node-test",
                &[platform_bin("yarn", "yarn.cmd"), "test", "--silent"],
            );
        } else if has_ancestor_lockfile(root, "bun.lock")
            || has_ancestor_lockfile(root, "bun.lockb")
        {
            push_check(checks, "node-test", &[platform_bin("bun", "bun.exe"), "test"]);
        } else {
            push_check(
                checks,
                "node-test",
                &[platform_bin("npm", "npm.cmd"), "test", "--silent"],
            );
        }
    }
}

fn find_ancestor_node_bin(root: &Path, bin_name: &str) -> Option<PathBuf> {
    for anc in root.ancestors().take(MAX_VERIFY_ANCESTOR_DEPTH) {
        let candidate = anc.join("node_modules/.bin").join(bin_name);
        if candidate.is_file() {
            return Some(candidate);
        }
        if anc.join(".git").exists() {
            break;
        }
    }
    None
}

fn has_ancestor_lockfile(root: &Path, filename: &str) -> bool {
    for anc in root.ancestors().take(MAX_VERIFY_ANCESTOR_DEPTH) {
        if anc.join(filename).is_file() {
            return true;
        }
        if anc.join(".git").exists() {
            break;
        }
    }
    false
}

fn push_check(checks: &mut Vec<(String, Vec<String>)>, name: &str, cmd: &[&str]) {
    checks.push((
        name.to_string(),
        cmd.iter().map(|s| (*s).to_string()).collect(),
    ));
}

fn platform_bin(unix: &'static str, win: &'static str) -> &'static str {
    if cfg!(windows) { win } else { unix }
}

fn detect_python_checks(root: &Path, checks: &mut Vec<(String, Vec<String>)>) {
    let pyproject = root.join("pyproject.toml");
    let has_pytest_ini = root.join("pytest.ini").is_file();
    let has_py = pyproject.is_file()
        || has_pytest_ini
        || root.join("setup.py").is_file()
        || root.join("setup.cfg").is_file();
    if !has_py {
        return;
    }

    let venv_bin = if cfg!(windows) {
        root.join(".venv/Scripts")
    } else {
        root.join(".venv/bin")
    };

    let py_text = fs::read_to_string(&pyproject).unwrap_or_default();
    if root.join("pyrightconfig.json").is_file() || py_text.contains("[tool.pyright]") {
        let pyright_name = if cfg!(windows) { "pyright.exe" } else { "pyright" };
        let bin = if venv_bin.join(pyright_name).is_file() {
            venv_bin.join(pyright_name).to_string_lossy().to_string()
        } else {
            "pyright".to_string()
        };
        checks.push(("python-types".to_string(), vec![bin]));
    } else if root.join("mypy.ini").is_file() || py_text.contains("[tool.mypy]") {
        let mypy_name = if cfg!(windows) { "mypy.exe" } else { "mypy" };
        let bin = if venv_bin.join(mypy_name).is_file() {
            venv_bin.join(mypy_name).to_string_lossy().to_string()
        } else {
            "mypy".to_string()
        };
        checks.push(("python-types".to_string(), vec![bin, ".".to_string()]));
    }

    let pytest_name = if cfg!(windows) { "pytest.exe" } else { "pytest" };
    let local_pytest = venv_bin.join(pytest_name);
    let has_py_tests = local_pytest.is_file()
        || has_pytest_ini
        || py_text.contains("[tool.pytest")
        || root.join("tests").is_dir()
        || root.join("test").is_dir()
        || has_top_level_py_test(root);
    if !has_py_tests {
        return;
    }

    let pytest_bin = if local_pytest.is_file() {
        local_pytest.to_string_lossy().to_string()
    } else {
        "pytest".to_string()
    };
    checks.push((
        "python-test".to_string(),
        vec![pytest_bin, "-q".to_string()],
    ));
}

fn has_top_level_py_test(root: &Path) -> bool {
    fs::read_dir(root).ok().is_some_and(|entries| {
        entries.flatten().any(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.ends_with(".py") && (name.starts_with("test_") || name.ends_with("_test.py"))
        })
    })
}

fn detect_java_checks(root: &Path, checks: &mut Vec<(String, Vec<String>)>) {
    if root.join("pom.xml").is_file() {
        push_check(
            checks,
            "java-maven",
            &[platform_bin("mvn", "mvn.cmd"), "test", "-q"],
        );
    } else if root.join("build.gradle").is_file() || root.join("build.gradle.kts").is_file() {
        let bin = if cfg!(windows) {
            if root.join("gradlew.bat").is_file() {
                "gradlew.bat"
            } else {
                "gradle.bat"
            }
        } else if root.join("gradlew").is_file() {
            "./gradlew"
        } else {
            "gradle"
        };
        push_check(checks, "java-gradle", &[bin, "test", "-q"]);
    }
}
