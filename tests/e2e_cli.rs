use std::process::Command;

use conduit::project_link::ProjectLink;

fn conduit_bin() -> &'static str {
    env!("CARGO_BIN_EXE_conduit")
}

#[test]
fn cli_init_status_and_doctor_in_tempdir() {
    let tmp = tempfile::tempdir().unwrap();
    let home_dir = tmp.path().join("home");
    let work_dir = tmp.path().join("demo-workspace");
    std::fs::create_dir_all(&home_dir).unwrap();
    std::fs::create_dir_all(&work_dir).unwrap();

    // 1. `conduit init --name demo` creates conduit.md with expected frontmatter
    let init_out = Command::new(conduit_bin())
        .args(["init", "--name", "demo"])
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .output()
        .expect("failed to execute conduit init");
    assert!(
        init_out.status.success(),
        "conduit init failed: stdout={}, stderr={}",
        String::from_utf8_lossy(&init_out.stdout),
        String::from_utf8_lossy(&init_out.stderr)
    );

    let conduit_md = work_dir.join("conduit.md");
    assert!(conduit_md.is_file(), "conduit.md should exist after init");
    let raw = std::fs::read_to_string(&conduit_md).unwrap();
    assert!(raw.starts_with("---\nproject: demo\n"));
    assert!(raw.contains("skills: []"));
    assert!(raw.contains("mcps: []"));
    assert!(raw.contains("boost_tags: []"));
    assert!(raw.contains("extra_skills_paths: []"));

    let parsed = ProjectLink::from_file(&conduit_md).unwrap();
    assert_eq!(parsed.project.as_deref(), Some("demo"));

    // Re-running without --force fails instead of silently overwriting
    let init_again = Command::new(conduit_bin())
        .args(["init", "--name", "demo"])
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .output()
        .expect("failed to execute second conduit init");
    assert!(!init_again.status.success());

    // 2. `conduit status` runs and exits 0, reporting detected conduit.md
    let status_out = Command::new(conduit_bin())
        .arg("status")
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .output()
        .expect("failed to execute conduit status");
    assert!(
        status_out.status.success(),
        "conduit status failed: stdout={}, stderr={}",
        String::from_utf8_lossy(&status_out.stdout),
        String::from_utf8_lossy(&status_out.stderr)
    );
    let status_stdout = String::from_utf8_lossy(&status_out.stdout);
    assert!(
        status_stdout.contains("Project link:")
            && status_stdout.contains("conduit.md")
            && status_stdout.contains("(project: demo)"),
        "unexpected status output:\n{status_stdout}"
    );

    // 3. `conduit doctor` runs and exits 0
    let doctor_out = Command::new(conduit_bin())
        .arg("doctor")
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .output()
        .expect("failed to execute conduit doctor");
    assert!(
        doctor_out.status.success(),
        "conduit doctor failed: stdout={}, stderr={}",
        String::from_utf8_lossy(&doctor_out.stdout),
        String::from_utf8_lossy(&doctor_out.stderr)
    );
    let doctor_stdout = String::from_utf8_lossy(&doctor_out.stdout);
    assert!(
        doctor_stdout.contains("[OK] Project link detected:")
            && doctor_stdout.contains("(project: demo)")
            && doctor_stdout.contains("Doctor summary: 0 error(s)"),
        "unexpected doctor output:\n{doctor_stdout}"
    );
}

#[test]
fn cli_status_and_doctor_with_configured_toml_and_skills() {
    let tmp = tempfile::tempdir().unwrap();
    let home_dir = tmp.path().join("home");
    let config_dir = home_dir.join(".config/conduit");
    let skills_dir = config_dir.join("skills");
    let work_dir = tmp.path().join("project");
    std::fs::create_dir_all(&skills_dir).unwrap();
    std::fs::create_dir_all(&work_dir).unwrap();

    std::fs::write(
        skills_dir.join("demo-skill.md"),
        "---\nname: demo-skill\ndescription: Demo skill\ntags: [cli]\n---\n# Demo\n",
    )
    .unwrap();

    let cache_db = tmp.path().join("state/catalog.db");
    let log_file = tmp.path().join("state/conduit.log");
    std::fs::write(
        config_dir.join("config.toml"),
        format!(
            r#"
[general]
default_idle_timeout_secs = 60
log_level = "info"
cache_db = "{}"
log_file = "{}"

[skills]
paths = ["{}"]

[mcp_servers.sh_mock]
command = "sh"
args = ["-c", "exit 0"]
description = "Shell check MCP"

[mcp_servers.sh_mock.env]
TOKEN = "${{CONDUIT_E2E_CLI_TOKEN}}"
"#,
            cache_db.display(),
            log_file.display(),
            skills_dir.display(),
        ),
    )
    .unwrap();

    let init_out = Command::new(conduit_bin())
        .args(["init", "--name", "configured-demo"])
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .output()
        .unwrap();
    assert!(init_out.status.success());

    let status_out = Command::new(conduit_bin())
        .arg("status")
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .output()
        .unwrap();
    assert!(status_out.status.success());
    let status_stdout = String::from_utf8_lossy(&status_out.stdout);
    assert!(status_stdout.contains("(present)"));
    assert!(status_stdout.contains("(project: configured-demo)"));
    assert!(status_stdout.contains("Skills found:  1"));
    assert!(status_stdout.contains("MCP servers:   1"));

    let doctor_out = Command::new(conduit_bin())
        .arg("doctor")
        .current_dir(&work_dir)
        .env("HOME", &home_dir)
        .env("CONDUIT_E2E_CLI_TOKEN", "secret-ok")
        .output()
        .unwrap();
    assert!(
        doctor_out.status.success(),
        "doctor failed: stdout={}, stderr={}",
        String::from_utf8_lossy(&doctor_out.stdout),
        String::from_utf8_lossy(&doctor_out.stderr)
    );
    let doctor_stdout = String::from_utf8_lossy(&doctor_out.stdout);
    assert!(doctor_stdout.contains("[OK] Config loaded:"));
    assert!(doctor_stdout.contains("[OK] MCP 'sh_mock' command found: sh"));
    assert!(doctor_stdout.contains("Doctor summary: 0 error(s), 0 warning(s)."));
}
