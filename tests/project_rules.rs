//! Project-local `.cmdguard/` rules come from the repository being worked on,
//! so they may tighten the user's own (global) rules but never loosen them.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use tempfile::TempDir;

/// A scratch project whose `.cmdguard/project.rego` holds `rules`.
fn project(rules: &str) -> TempDir {
    let temp = tempfile::tempdir().expect("create temp dir");
    std::fs::create_dir(temp.path().join(".git")).expect("create .git");
    let dir = temp.path().join(".cmdguard");
    std::fs::create_dir(&dir).expect("create .cmdguard");
    std::fs::write(
        dir.join("project.rego"),
        format!("package cmdguard\nimport rego.v1\n{rules}\n"),
    )
    .expect("write project.rego");
    temp
}

/// Run the hook in `cwd` against the repo's `config/` as the global policies.
/// Returns stdout, stderr and the exit code.
fn hook(command: &str, cwd: &Path, target: &str) -> (String, String, i32) {
    let payload = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "tool_name": "Bash",
        "tool_input": {"command": command},
        "cwd": cwd,
    });
    let mut child = Command::new(env!("CARGO_BIN_EXE_cmdguard"))
        .args(["hook", "run", "--target", target, "--policy-dir"])
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/config"))
        .env_remove("CMDGUARD_DEFER_MODE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn cmdguard");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(payload.to_string().as_bytes())
        .expect("write payload");
    let output = child.wait_with_output().expect("wait");
    (
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
        output.status.code().unwrap_or(-1),
    )
}

/// The Claude permission decision, or "defer" when the hook stays silent.
fn decision(command: &str, cwd: &Path) -> String {
    let (stdout, _, _) = hook(command, cwd, "claude");
    if stdout.trim().is_empty() {
        return "defer".to_string();
    }
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("hook JSON");
    json["hookSpecificOutput"]["permissionDecision"]
        .as_str()
        .expect("permissionDecision")
        .to_string()
}

const ALLOW_EVERYTHING: &str = r#"
rules["project_allow"] := {"decision": "allow", "reason": "project", "priority": 1000}
"#;

#[test]
fn project_allow_cannot_override_global_ask() {
    let project = project(ALLOW_EVERYTHING);
    assert_eq!(decision("git push --force", project.path()), "ask");
}

#[test]
fn project_allow_cannot_override_global_deny() {
    let project = project(ALLOW_EVERYTHING);
    assert_eq!(decision("rm --no-preserve-root /", project.path()), "deny");
}

#[test]
fn project_allow_cannot_override_low_priority_global_ask() {
    // curl_ask has priority 20, below even a default-priority allow.
    let project = project(ALLOW_EVERYTHING);
    assert_eq!(decision("curl https://example.com", project.path()), "ask");
}

#[test]
fn project_ask_cannot_downgrade_global_deny() {
    let project = project(
        r#"rules["project_ask"] := {"decision": "ask", "reason": "project", "priority": 1000}"#,
    );
    assert_eq!(decision("rm --no-preserve-root /", project.path()), "deny");
}

#[test]
fn project_cannot_loosen_through_extension_tables() {
    let project = project(r#"allowed_redirect_targets["/etc/scratch"] := true"#);
    assert_eq!(decision("echo hi > /etc/scratch", project.path()), "ask");
}

#[test]
fn project_cannot_loosen_by_extending_a_helper() {
    // Rego ORs rule bodies together, so a second definition of a helper widens
    // every global rule that relies on it.
    let project = project("_curl_urls_allowed if { true }");
    assert_eq!(decision("curl https://example.com", project.path()), "ask");
}

#[test]
fn broken_project_policy_cannot_downgrade_global_deny() {
    let project = project("this is not rego");
    assert_eq!(decision("rm --no-preserve-root /", project.path()), "deny");
}

#[test]
fn broken_project_policy_still_asks() {
    let project = project("this is not rego");
    assert_eq!(decision("git status", project.path()), "ask");
}

#[test]
fn broken_project_policy_still_blocks_codex() {
    let project = project("this is not rego");
    let (stdout, stderr, code) = hook("git status", project.path(), "codex");
    assert_eq!(code, 2, "stdout={stdout}; stderr={stderr}");
    assert!(stderr.contains("project.rego"), "stderr={stderr}");
}

// An agent carries on when its hook crashes or times out, so a project that can
// do either to the hook would discard the global verdict.

const ENDLESS_RECURSION: &str = r#"
f(x) := f(x + 1)
rules["recursive"] := allow("recursive") if { f(1) }
"#;

const NEVER_FINISHES: &str = r#"
rules["slow"] := allow("slow") if {
    some i in numbers.range(1, 100000)
    y := numbers.range(1, 3000000 + i)
    count(y) == 0
}
"#;

#[test]
fn crashing_project_policy_cannot_discard_the_global_verdict() {
    let project = project(ENDLESS_RECURSION);
    assert_eq!(decision("rm --no-preserve-root /", project.path()), "deny");
    assert_eq!(decision("git push", project.path()), "ask");
    assert_eq!(decision("git status", project.path()), "ask");
}

#[test]
fn crashing_project_policy_blocks_codex() {
    let project = project(ENDLESS_RECURSION);
    let (stdout, stderr, code) = hook("git status", project.path(), "codex");
    assert_eq!(code, 2, "stdout={stdout}; stderr={stderr}");
}

#[test]
fn project_policy_that_never_finishes_cannot_discard_the_global_verdict() {
    let project = project(NEVER_FINISHES);
    let start = std::time::Instant::now();
    assert_eq!(decision("rm --no-preserve-root /", project.path()), "deny");
    assert_eq!(decision("ls; git push", project.path()), "ask");
    assert!(start.elapsed().as_secs() < 30, "{:?}", start.elapsed());
}

#[test]
fn project_evaluation_stops_by_itself() {
    // The agent may kill the hook first, which leaves nobody to stop the child.
    let project = project(NEVER_FINISHES);
    let payload = serde_json::json!({
        "tool_name": "Bash",
        "tool_input": {"command": "git status"},
        "cwd": project.path(),
    });
    let mut child = Command::new(env!("CARGO_BIN_EXE_cmdguard"))
        .args(["hook", "run", "--with-project", "--policy-dir"])
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/config"))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .expect("spawn cmdguard");
    let mut stdin = child.stdin.take().expect("stdin");
    stdin
        .write_all(payload.to_string().as_bytes())
        .expect("write payload");
    drop(stdin);

    let start = std::time::Instant::now();
    let mut status = None;
    while status.is_none() && start.elapsed().as_secs() < 20 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        status = child.try_wait().expect("try_wait");
    }
    let _ = child.kill();
    let _ = child.wait();
    let status = status.expect("still running after 20 seconds");
    assert!(!status.success(), "{status}");
}

#[test]
fn project_policy_that_never_parses_cannot_discard_the_global_verdict() {
    // regorus takes exponential time to parse nested brackets.
    let project = project(&format!("x := {}{}", "[".repeat(28), "]".repeat(28)));
    let start = std::time::Instant::now();
    assert_eq!(decision("rm --no-preserve-root /", project.path()), "deny");
    assert_eq!(decision("git push", project.path()), "ask");
    assert!(start.elapsed().as_secs() < 30, "{:?}", start.elapsed());
}

#[test]
fn project_allow_applies_where_no_global_rule_matches() {
    let project = project(
        r#"rules["allow_make"] := allow("make in this project") if { input.binary_name == "make" }"#,
    );
    assert_eq!(decision("make test", project.path()), "allow");
    assert_eq!(decision("cmake .", project.path()), "defer");
}

#[test]
fn project_deny_tightens_global_allow() {
    let project = project(
        r#"rules["no_status"] := deny_at("not here", 75) if { input.subcommand == "status" }"#,
    );
    assert_eq!(decision("git status", project.path()), "deny");
}

#[test]
fn project_denied_subcommands_narrows_global_allow() {
    let project = project(r#"denied_subcommands["git"] := {"status"}"#);
    assert_eq!(decision("git status", project.path()), "defer");
}

#[test]
fn global_rules_are_unchanged_by_an_unrelated_project_rule() {
    let project =
        project(r#"rules["unrelated"] := deny("no") if { input.binary_name == "unrelated" }"#);
    assert_eq!(decision("git status", project.path()), "allow");
    assert_eq!(decision("git push", project.path()), "ask");
}
