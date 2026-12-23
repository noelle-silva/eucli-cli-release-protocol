//! End-to-end integration tests driving the real compiled
//! `eucli-cli-release-protocol` binary with mock `eucli-run` and
//! `eucli-release` shims.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};

fn protocol_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_eucli-cli-release-protocol"))
}

fn path_str(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Write a platform-native mock CLI shim that logs arguments, optionally copies
/// the `--entry` file to `entry_dump`, prints `stdout_line` and exits.
#[cfg(windows)]
fn write_mock_release_shim(
    dir: &Path,
    name: &str,
    args_log: &Path,
    entry_dump: Option<&Path>,
    stdout_json: &str,
    exit_code: u8,
) -> PathBuf {
    let path = dir.join(format!("{name}.cmd"));
    let mut lines = vec![
        "@echo off".to_string(),
        "setlocal enabledelayedexpansion".to_string(),
        "set NEXT_IS_ENTRY=0".to_string(),
        ":loop".to_string(),
        "if \"%~1\"==\"\" goto done".to_string(),
        format!(">>\"{}\" echo %~1", args_log.display()),
    ];
    if let Some(dump) = entry_dump {
        lines.push("if \"!NEXT_IS_ENTRY!\"==\"1\" (".to_string());
        lines.push(format!("  copy /Y \"%~1\" \"{}\" >nul", dump.display()));
        lines.push("  set NEXT_IS_ENTRY=0".to_string());
        lines.push(")".to_string());
        lines.push("if \"%~1\"==\"--entry\" set NEXT_IS_ENTRY=1".to_string());
    }
    lines.push("shift".to_string());
    lines.push("goto loop".to_string());
    lines.push(":done".to_string());
    if !stdout_json.is_empty() {
        // Write stdout_json to a sidecar file and `type` it so cmd escaping never mangles JSON.
        let payload_file = dir.join(format!("{name}.stdout.json"));
        fs::write(&payload_file, stdout_json).unwrap();
        lines.push(format!("type \"{}\"", payload_file.display()));
    }
    if exit_code != 0 {
        lines.push(format!("exit /b {exit_code}"));
    }
    fs::write(&path, lines.join("\r\n") + "\r\n").unwrap();
    path
}

#[cfg(unix)]
fn write_mock_release_shim(
    dir: &Path,
    name: &str,
    args_log: &Path,
    entry_dump: Option<&Path>,
    stdout_json: &str,
    exit_code: u8,
) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let path = dir.join(format!("{name}.sh"));
    let payload_file = dir.join(format!("{name}.stdout.json"));
    fs::write(&payload_file, stdout_json).unwrap();
    let mut lines = vec![
        "#!/bin/sh".to_string(),
        "next_entry=0".to_string(),
        "for arg in \"$@\"; do".to_string(),
        format!("  printf '%s\\n' \"$arg\" >> \"{}\"", args_log.display()),
    ];
    if let Some(dump) = entry_dump {
        lines.push("  if [ \"$next_entry\" = \"1\" ]; then".to_string());
        lines.push(format!("    cp \"$arg\" \"{}\"", dump.display()));
        lines.push("    next_entry=0".to_string());
        lines.push("  fi".to_string());
        lines.push("  if [ \"$arg\" = \"--entry\" ]; then next_entry=1; fi".to_string());
    }
    lines.push("done".to_string());
    lines.push(format!("cat \"{}\"", payload_file.display()));
    if exit_code != 0 {
        lines.push(format!("exit {exit_code}"));
    }
    fs::write(&path, lines.join("\n") + "\n").unwrap();
    let mut perms = fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&path, perms).unwrap();
    path
}

/// Write a mock `eucli-run` shim handling `path`, `actions`, and `run`.
#[cfg(windows)]
fn write_mock_run_shim(
    dir: &Path,
    repo_dir: &Path,
    actions_json: &str,
    build_receipt_json: &str,
    cleanup_receipt_json: &str,
    call_log: &Path,
) -> PathBuf {
    let actions_file = dir.join("mock_actions.json");
    let build_file = dir.join("mock_build_receipt.json");
    let cleanup_file = dir.join("mock_cleanup_receipt.json");
    fs::write(&actions_file, actions_json).unwrap();
    fs::write(&build_file, build_receipt_json).unwrap();
    fs::write(&cleanup_file, cleanup_receipt_json).unwrap();

    let path = dir.join("mock-eucli-run.cmd");
    let script = format!(
        "@echo off\r\n\
         >>\"{log}\" echo %*\r\n\
         if \"%~1\"==\"path\" (\r\n\
           echo {repo}\r\n\
           exit /b 0\r\n\
         )\r\n\
         if \"%~1\"==\"actions\" (\r\n\
           type \"{actions}\"\r\n\
           exit /b 0\r\n\
         )\r\n\
         if \"%~1\"==\"run\" (\r\n\
           if \"%~3\"==\"package-cli\" (\r\n\
             type \"{build}\"\r\n\
             exit /b 0\r\n\
           )\r\n\
           if \"%~3\"==\"package-cli-cleanup\" (\r\n\
             type \"{cleanup}\"\r\n\
             exit /b 0\r\n\
           )\r\n\
         )\r\n\
         >&2 echo unexpected mock-eucli-run call: %*\r\n\
         exit /b 1\r\n",
        log = call_log.display(),
        repo = repo_dir.display(),
        actions = actions_file.display(),
        build = build_file.display(),
        cleanup = cleanup_file.display(),
    );
    fs::write(&path, script).unwrap();
    path
}

#[cfg(unix)]
fn write_mock_run_shim(
    dir: &Path,
    repo_dir: &Path,
    actions_json: &str,
    build_receipt_json: &str,
    cleanup_receipt_json: &str,
    call_log: &Path,
) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let actions_file = dir.join("mock_actions.json");
    let build_file = dir.join("mock_build_receipt.json");
    let cleanup_file = dir.join("mock_cleanup_receipt.json");
    fs::write(&actions_file, actions_json).unwrap();
    fs::write(&build_file, build_receipt_json).unwrap();
    fs::write(&cleanup_file, cleanup_receipt_json).unwrap();

    let path = dir.join("mock-eucli-run.sh");
    let script = format!(
        "#!/bin/sh\n\
         printf '%s\\n' \"$*\" >> \"{log}\"\n\
         case \"$1\" in\n\
           path) printf '%s\\n' \"{repo}\" ;;\n\
           actions) cat \"{actions}\" ;;\n\
           run)\n\
             case \"$3\" in\n\
               package-cli) cat \"{build}\" ;;\n\
               package-cli-cleanup) cat \"{cleanup}\" ;;\n\
               *) exit 1 ;;\n\
             esac\n\
             ;;\n\
           *) exit 1 ;;\n\
         esac\n",
        log = call_log.display(),
        repo = repo_dir.display(),
        actions = actions_file.display(),
        build = build_file.display(),
        cleanup = cleanup_file.display(),
    );
    fs::write(&path, script).unwrap();
    let mut perms = fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&path, perms).unwrap();
    path
}

fn host_platform_name() -> &'static str {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        "windows-x86_64"
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        "linux-x86_64"
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        "linux-aarch64"
    }
}

/// Set up a test repository whose executable is a real copy of our own compiled
/// binary (which prints `eucli-cli-release-protocol <ver>` on `--version`),
/// exercising authentic subprocess version probing on the current host platform.
fn setup_real_versioned_repo(root: &Path, declared_version: &str) -> (PathBuf, PathBuf) {
    let repo_dir = root.join("sample-repo");
    fs::create_dir_all(&repo_dir).unwrap();
    fs::write(
        repo_dir.join("Cargo.toml"),
        format!("[package]\nname = \"sample-cli\"\nversion = \"{declared_version}\"\n"),
    )
    .unwrap();
    fs::write(repo_dir.join("README.md"), "# sample-cli\n").unwrap();
    fs::write(
        repo_dir.join("eucli-cli.json"),
        r#"{
          "id": "sample-cli",
          "name": "sample-cli",
          "description": "Sample CLI for integration test",
          "versionSource": "Cargo.toml",
          "package": {
            "windowsExecutable": "sample-cli.exe",
            "linuxExecutable": "sample-cli",
            "include": ["README.md"]
          },
          "verify": {
            "versionArgs": ["--version"]
          }
        }"#,
    )
    .unwrap();

    let built_name = if cfg!(windows) {
        "sample-cli.exe"
    } else {
        "sample-cli"
    };
    let built_exe = root.join("built").join(built_name);
    fs::create_dir_all(built_exe.parent().unwrap()).unwrap();
    fs::copy(protocol_bin(), &built_exe).unwrap();
    (repo_dir, built_exe)
}

/// Initialize a git repository with the given `origin` remote URL.
fn init_git_origin(repo_dir: &Path, origin_url: &str) {
    assert!(Command::new("git")
        .arg("-C")
        .arg(repo_dir)
        .arg("init")
        .output()
        .unwrap()
        .status
        .success());
    assert!(Command::new("git")
        .arg("-C")
        .arg(repo_dir)
        .args(["remote", "add", "origin", origin_url])
        .output()
        .unwrap()
        .status
        .success());
}

#[test]
fn config_set_and_show_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("portable").join("config.toml");

    let status = Command::new(protocol_bin())
        .args([
            "--config",
            &path_str(&cfg),
            "config",
            "set",
            "--index-repo",
            "acme-org/my-cli-index",
            "--index-branch",
            "release-index",
            "--index-file",
            "channels/catalog.json",
            "--cli-out-dir",
            "bundles",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let output = Command::new(protocol_bin())
        .args(["--config", &path_str(&cfg), "config", "show", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let parsed: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(parsed["config"]["index_repo"], "acme-org/my-cli-index");
    assert_eq!(parsed["config"]["index_branch"], "release-index");
    assert_eq!(parsed["config"]["index_file"], "channels/catalog.json");
    assert_eq!(parsed["config"]["cli_out_dir"], "bundles");
}

#[test]
fn pack_verify_and_publish_full_flow_with_real_version_probe() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("cfg").join("config.toml");
    // Our own binary reports its CARGO_PKG_VERSION from Cargo.toml.
    let pkg_ver = env!("CARGO_PKG_VERSION");
    let (repo_dir, built_exe) = setup_real_versioned_repo(dir.path(), pkg_ver);
    init_git_origin(&repo_dir, "https://github.com/noelle-silva/sample-cli.git");

    let release_log = dir.path().join("release.args.log");
    let entry_dump = dir.path().join("dumped_entry.json");
    let mock_release = write_mock_release_shim(
        dir.path(),
        "mock-release",
        &release_log,
        Some(&entry_dump),
        &format!(r#"{{"id":"sample-cli","version":"{pkg_ver}","dryRun":true}}"#),
        0,
    );

    // Configure portable config with mock eucli-release.
    let set_out = Command::new(protocol_bin())
        .args([
            "--config",
            &path_str(&cfg),
            "config",
            "set",
            "--eucli-release-bin",
            &path_str(&mock_release),
        ])
        .output()
        .unwrap();
    assert!(set_out.status.success(), "{:?}", set_out);

    // 1. pack for the current host platform
    let host_platform = host_platform_name();
    let pack_out = Command::new(protocol_bin())
        .args([
            "--config",
            &path_str(&cfg),
            "pack",
            "--repo-dir",
            &path_str(&repo_dir),
            "--platform",
            host_platform,
            "--input",
            &path_str(&built_exe),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        pack_out.status.success(),
        "pack failed: {}",
        String::from_utf8_lossy(&pack_out.stderr)
    );
    let packed: Value = serde_json::from_slice(&pack_out.stdout).unwrap();
    let expected_archive = if cfg!(windows) {
        format!("sample-cli-v{pkg_ver}-windows-x86_64.zip")
    } else {
        format!("sample-cli-v{pkg_ver}-{host_platform}.tar.gz")
    };
    let expected_standalone = if cfg!(windows) {
        "sample-cli.exe".to_string()
    } else {
        format!("sample-cli-{host_platform}")
    };
    assert_eq!(packed["id"], "sample-cli");
    assert_eq!(packed["version"], pkg_ver);
    assert_eq!(packed["archive"]["fileName"], expected_archive);
    assert_eq!(packed["executable"]["fileName"], expected_standalone);
    assert_eq!(packed["checksums"]["fileName"], "SHA256SUMS.txt");

    // 2. verify (including live `--version` execution of the packaged exe!)
    let verify_out = Command::new(protocol_bin())
        .args([
            "--config",
            &path_str(&cfg),
            "verify",
            "--repo-dir",
            &path_str(&repo_dir),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        verify_out.status.success(),
        "verify failed: {}",
        String::from_utf8_lossy(&verify_out.stderr)
    );
    let verified: Value = serde_json::from_slice(&verify_out.stdout).unwrap();
    assert_eq!(verified["checks"].as_array().unwrap().len(), 4);
    assert_eq!(verified["checks"][3]["name"], "executable-version");
    assert!(verified["checks"][3]["detail"]
        .as_str()
        .unwrap()
        .contains(pkg_ver));

    // 3. publish --dry-run
    let pub_out = Command::new(protocol_bin())
        .args([
            "--config",
            &path_str(&cfg),
            "publish",
            "--repo-dir",
            &path_str(&repo_dir),
            "--dry-run",
            "--force",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        pub_out.status.success(),
        "publish failed: {}",
        String::from_utf8_lossy(&pub_out.stderr)
    );

    // Inspect arguments forwarded to stateless eucli-release.
    let logged_args: Vec<String> = fs::read_to_string(&release_log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(logged_args.first().map(String::as_str), Some("publish"));
    assert!(
        !logged_args
            .iter()
            .any(|a| a == "--target" || a == "--config"),
        "{logged_args:?}"
    );
    assert!(logged_args
        .windows(2)
        .any(|w| w == ["--release-repo", "noelle-silva/sample-cli"]));
    assert!(logged_args
        .windows(2)
        .any(|w| w == ["--tag-template", "{id}-v{version}"]));
    assert!(logged_args.windows(2).any(|w| w == ["--id", "sample-cli"]));
    assert!(logged_args.windows(2).any(|w| w == ["--version", pkg_ver]));
    assert!(logged_args
        .windows(2)
        .any(|w| w == ["--index-repo", "noelle-silva/eucli-cli-release"]));
    assert!(logged_args
        .windows(2)
        .any(|w| w == ["--index-branch", "main"]));
    assert!(logged_args
        .windows(2)
        .any(|w| w == ["--index-mode", "aggregate-array"]));
    assert!(logged_args
        .windows(2)
        .any(|w| w == ["--index-file", "catalog.json"]));
    assert!(logged_args
        .windows(2)
        .any(|w| w == ["--array-field", "tools"]));
    assert!(logged_args.windows(2).any(|w| w == ["--id-field", "id"]));
    assert!(logged_args
        .windows(2)
        .any(|w| w == ["--version-field", "version"]));
    assert!(logged_args.windows(2).any(|w| w == ["--sort-by", "id"]));
    assert!(logged_args
        .windows(2)
        .any(|w| w == ["--timestamp-field", "generatedAt"]));
    assert!(logged_args.iter().any(|a| a == "--require-existing-index"));
    assert!(logged_args
        .windows(2)
        .any(|w| w == ["--history-field", "versions"]));
    assert!(logged_args.iter().any(|a| a == "--dry-run"));
    assert!(logged_args.iter().any(|a| a == "--force"));
    assert!(logged_args.iter().any(|a| a == "--json"));

    // Verify all 3 assets were passed in canonical order (archive, exe, SHA256SUMS.txt).
    let asset_args: Vec<&str> = logged_args
        .windows(2)
        .filter(|w| w[0] == "--asset")
        .map(|w| w[1].as_str())
        .collect();
    assert_eq!(asset_args.len(), 3, "{logged_args:?}");
    assert!(asset_args[0].ends_with(&expected_archive));
    assert!(asset_args[1].ends_with(&expected_standalone));
    assert!(asset_args[2].ends_with("SHA256SUMS.txt"));

    // Inspect the dumped catalog entry template.
    let entry: Value = serde_json::from_str(&fs::read_to_string(&entry_dump).unwrap()).unwrap();
    assert_eq!(
        entry,
        json!({
            "id": "{{id}}",
            "name": "sample-cli v{{version}}",
            "version": "{{version}}",
            "tag": "{{tag}}",
            "description": "Sample CLI for integration test",
            "updatedAt": "{{generatedAt}}",
            "assets": "{{assets}}"
        })
    );
}

#[test]
fn publish_aborts_before_calling_eucli_release_when_version_probe_mismatches() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("cfg").join("config.toml");
    // Declare 9.9.9, while the real binary reports 0.1.0!
    let (repo_dir, built_exe) = setup_real_versioned_repo(dir.path(), "9.9.9");

    let release_log = dir.path().join("release.args.log");
    let mock_release = write_mock_release_shim(
        dir.path(),
        "mock-release",
        &release_log,
        None,
        r#"{"ok":true}"#,
        0,
    );

    assert!(Command::new(protocol_bin())
        .args([
            "--config",
            &path_str(&cfg),
            "config",
            "set",
            "--eucli-release-bin",
            &path_str(&mock_release),
        ])
        .status()
        .unwrap()
        .success());

    assert!(Command::new(protocol_bin())
        .args([
            "--config",
            &path_str(&cfg),
            "pack",
            "--repo-dir",
            &path_str(&repo_dir),
            "--platform",
            host_platform_name(),
            "--input",
            &path_str(&built_exe),
        ])
        .status()
        .unwrap()
        .success());

    let pub_out = Command::new(protocol_bin())
        .args([
            "--config",
            &path_str(&cfg),
            "publish",
            "--repo-dir",
            &path_str(&repo_dir),
        ])
        .output()
        .unwrap();
    assert!(!pub_out.status.success());
    let stderr = String::from_utf8_lossy(&pub_out.stderr);
    assert!(stderr.contains("不一致"), "{stderr}");
    // eucli-release must NOT have been invoked.
    assert!(!release_log.exists());
}

#[test]
fn publish_supports_explicit_release_repo_and_rejects_missing_git_origin() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("cfg").join("config.toml");
    let pkg_ver = env!("CARGO_PKG_VERSION");
    let (repo_dir, built_exe) = setup_real_versioned_repo(dir.path(), pkg_ver);

    let release_log = dir.path().join("release.args.log");
    let mock_release = write_mock_release_shim(
        dir.path(),
        "mock-release-override",
        &release_log,
        None,
        &format!(r#"{{"id":"sample-cli","version":"{pkg_ver}","dryRun":true}}"#),
        0,
    );

    assert!(Command::new(protocol_bin())
        .args([
            "--config",
            &path_str(&cfg),
            "config",
            "set",
            "--eucli-release-bin",
            &path_str(&mock_release),
        ])
        .status()
        .unwrap()
        .success());

    assert!(Command::new(protocol_bin())
        .args([
            "--config",
            &path_str(&cfg),
            "pack",
            "--repo-dir",
            &path_str(&repo_dir),
            "--platform",
            host_platform_name(),
            "--input",
            &path_str(&built_exe),
        ])
        .status()
        .unwrap()
        .success());

    // Without git origin and without --release-repo -> fails fast before calling eucli-release.
    let missing_origin_out = Command::new(protocol_bin())
        .args([
            "--config",
            &path_str(&cfg),
            "publish",
            "--repo-dir",
            &path_str(&repo_dir),
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert!(!missing_origin_out.status.success());
    let stderr = String::from_utf8_lossy(&missing_origin_out.stderr);
    assert!(stderr.contains("git origin"), "{stderr}");
    assert!(!release_log.exists());

    // With explicit --release-repo and index overrides -> succeeds and forwards exact values.
    let override_out = Command::new(protocol_bin())
        .args([
            "--config",
            &path_str(&cfg),
            "--index-repo",
            "custom-org/custom-index",
            "--index-branch",
            "dev",
            "--index-file",
            "channels/cli.json",
            "publish",
            "--repo-dir",
            &path_str(&repo_dir),
            "--release-repo",
            "git@github.com:custom-org/sample-cli.git",
            "--dry-run",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        override_out.status.success(),
        "publish with override failed: {}",
        String::from_utf8_lossy(&override_out.stderr)
    );
    let logged_args: Vec<String> = fs::read_to_string(&release_log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert!(logged_args
        .windows(2)
        .any(|w| w == ["--release-repo", "custom-org/sample-cli"]));
    assert!(logged_args
        .windows(2)
        .any(|w| w == ["--index-repo", "custom-org/custom-index"]));
    assert!(logged_args
        .windows(2)
        .any(|w| w == ["--index-branch", "dev"]));
    assert!(logged_args
        .windows(2)
        .any(|w| w == ["--index-file", "channels/cli.json"]));
}

#[test]
fn publish_build_runs_cleanup_even_when_release_fails_and_supports_manifest_override() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("cfg").join("config.toml");
    let (repo_dir, built_exe) = setup_real_versioned_repo(dir.path(), env!("CARGO_PKG_VERSION"));
    init_git_origin(&repo_dir, "git@github.com:noelle-silva/sample-cli.git");

    // Move manifest to a custom path to test `--manifest` for multi-product repos.
    let custom_manifest_dir = repo_dir.join("cli-meta");
    fs::create_dir_all(&custom_manifest_dir).unwrap();
    fs::rename(
        repo_dir.join("eucli-cli.json"),
        custom_manifest_dir.join("custom-cli.json"),
    )
    .unwrap();

    let run_log = dir.path().join("run.log");
    let build_receipt = json!({
        "contractVersion": 1,
        "repo": "sample-cli",
        "action": "package-cli",
        "status": "succeeded",
        "exitCode": 0,
        "error": "",
        "data": {
            "artifact": {
                "path": path_str(&built_exe),
                "branch": "tmp-release-branch"
            }
        }
    });
    let cleanup_receipt = json!({
        "contractVersion": 1,
        "repo": "sample-cli",
        "action": "package-cli-cleanup",
        "status": "succeeded",
        "exitCode": 0,
        "error": ""
    });
    let actions_json = json!([
        { "name": "package-cli", "command": "mock" },
        { "name": "package-cli-cleanup", "command": "mock" }
    ]);

    let mock_run = write_mock_run_shim(
        dir.path(),
        &repo_dir,
        &actions_json.to_string(),
        &build_receipt.to_string(),
        &cleanup_receipt.to_string(),
        &run_log,
    );

    let release_log = dir.path().join("release.args.log");
    // Simulate remote publish failure (exit code 1).
    let mock_release = write_mock_release_shim(
        dir.path(),
        "mock-release-fail",
        &release_log,
        None,
        r#"{"error":"remote failed"}"#,
        1,
    );

    assert!(Command::new(protocol_bin())
        .args([
            "--config",
            &path_str(&cfg),
            "config",
            "set",
            "--eucli-run-bin",
            &path_str(&mock_run),
            "--eucli-release-bin",
            &path_str(&mock_release),
        ])
        .status()
        .unwrap()
        .success());

    let pub_out = Command::new(protocol_bin())
        .args([
            "--config",
            &path_str(&cfg),
            "publish",
            "--repo",
            "sample-cli",
            "--manifest",
            "cli-meta/custom-cli.json",
            "--build",
        ])
        .output()
        .unwrap();
    assert!(!pub_out.status.success());

    // Cleanup MUST still have been invoked with the branch argument!
    let run_calls = fs::read_to_string(&run_log).unwrap();
    assert!(
        run_calls.contains("run sample-cli package-cli --json"),
        "{run_calls}"
    );
    assert!(
        run_calls.contains("actions sample-cli --json"),
        "{run_calls}"
    );
    assert!(
        run_calls.contains("run sample-cli package-cli-cleanup --json -- tmp-release-branch"),
        "{run_calls}"
    );
}

#[test]
fn unpublish_delegates_to_eucli_release() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("cfg").join("config.toml");
    let release_log = dir.path().join("unpub.log");
    let mock_release = write_mock_release_shim(
        dir.path(),
        "mock-release-unpub",
        &release_log,
        None,
        r#"{"id":"eucli-cf","dryRun":true}"#,
        0,
    );

    assert!(Command::new(protocol_bin())
        .args([
            "--config",
            &path_str(&cfg),
            "config",
            "set",
            "--eucli-release-bin",
            &path_str(&mock_release),
        ])
        .status()
        .unwrap()
        .success());

    let out = Command::new(protocol_bin())
        .args([
            "--config",
            &path_str(&cfg),
            "unpublish",
            "--id",
            "eucli-cf",
            "--dry-run",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "unpublish failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let logged: Vec<String> = fs::read_to_string(&release_log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        logged,
        vec![
            "unpublish",
            "--index-repo",
            "noelle-silva/eucli-cli-release",
            "--index-branch",
            "main",
            "--index-mode",
            "aggregate-array",
            "--index-file",
            "catalog.json",
            "--array-field",
            "tools",
            "--id-field",
            "id",
            "--version-field",
            "version",
            "--timestamp-field",
            "generatedAt",
            "--id",
            "eucli-cf",
            "--dry-run",
            "--json",
        ]
    );
}

#[test]
fn publish_rejects_build_combined_with_repo_dir() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("cfg").join("config.toml");
    let (repo_dir, _built_exe) = setup_real_versioned_repo(dir.path(), env!("CARGO_PKG_VERSION"));

    let out = Command::new(protocol_bin())
        .args([
            "--config",
            &path_str(&cfg),
            "publish",
            "--repo-dir",
            &path_str(&repo_dir),
            "--build",
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--build 不能与 --repo-dir 混用"),
        "{stderr}"
    );
    assert!(stderr.contains("CF 分支工作树"), "{stderr}");
}

#[test]
fn pack_verify_and_publish_three_platform_bundle() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("cfg").join("config.toml");
    let pkg_ver = env!("CARGO_PKG_VERSION");
    let (repo_dir, host_exe) = setup_real_versioned_repo(dir.path(), pkg_ver);
    init_git_origin(
        &repo_dir,
        "ssh://git@github.com/noelle-silva/sample-cli.git",
    );

    let built_dir = dir.path().join("multi-built");
    fs::create_dir_all(&built_dir).unwrap();
    let win_bin = built_dir.join("sample-cli.exe");
    let x64_bin = built_dir.join("sample-cli-x64");
    let arm_bin = built_dir.join("sample-cli-arm64");
    fs::write(&win_bin, b"MZ-foreign-win").unwrap();
    fs::write(&x64_bin, b"\x7fELF-foreign-x64").unwrap();
    fs::write(&arm_bin, b"\x7fELF-foreign-arm64").unwrap();

    // Replace the host platform's binary with the real compiled executable so
    // live `--version` probing runs on the host while foreign targets skip cleanly.
    match host_platform_name() {
        "windows-x86_64" => {
            fs::copy(&host_exe, &win_bin).unwrap();
        }
        "linux-x86_64" => {
            fs::copy(&host_exe, &x64_bin).unwrap();
        }
        "linux-aarch64" => {
            fs::copy(&host_exe, &arm_bin).unwrap();
        }
        _ => {}
    }

    let release_log = dir.path().join("release.args.log");
    let mock_release = write_mock_release_shim(
        dir.path(),
        "mock-release-multi",
        &release_log,
        None,
        &format!(r#"{{"id":"sample-cli","version":"{pkg_ver}","dryRun":true}}"#),
        0,
    );
    assert!(Command::new(protocol_bin())
        .args([
            "--config",
            &path_str(&cfg),
            "config",
            "set",
            "--eucli-release-bin",
            &path_str(&mock_release),
        ])
        .status()
        .unwrap()
        .success());

    let pack_out = Command::new(protocol_bin())
        .args([
            "--config",
            &path_str(&cfg),
            "pack",
            "--repo-dir",
            &path_str(&repo_dir),
            "--platform-input",
            &format!("windows-x86_64={}", path_str(&win_bin)),
            "--platform-input",
            &format!("linux-x86_64={}", path_str(&x64_bin)),
            "--platform-input",
            &format!("linux-aarch64={}", path_str(&arm_bin)),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        pack_out.status.success(),
        "multi-platform pack failed: {}",
        String::from_utf8_lossy(&pack_out.stderr)
    );
    let packed: Value = serde_json::from_slice(&pack_out.stdout).unwrap();
    assert_eq!(packed["platforms"].as_array().unwrap().len(), 3);

    let verify_out = Command::new(protocol_bin())
        .args([
            "--config",
            &path_str(&cfg),
            "verify",
            "--repo-dir",
            &path_str(&repo_dir),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        verify_out.status.success(),
        "multi-platform verify failed: {}",
        String::from_utf8_lossy(&verify_out.stderr)
    );
    let verified: Value = serde_json::from_slice(&verify_out.stdout).unwrap();
    assert_eq!(verified["platforms"].as_array().unwrap().len(), 3);
    let probe_detail = verified["checks"][3]["detail"].as_str().unwrap();
    assert!(probe_detail.contains(pkg_ver), "{probe_detail}");
    assert!(probe_detail.contains("跳过非本机平台"), "{probe_detail}");

    let pub_out = Command::new(protocol_bin())
        .args([
            "--config",
            &path_str(&cfg),
            "publish",
            "--repo-dir",
            &path_str(&repo_dir),
            "--dry-run",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        pub_out.status.success(),
        "multi-platform publish failed: {}",
        String::from_utf8_lossy(&pub_out.stderr)
    );
    let logged_args: Vec<String> = fs::read_to_string(&release_log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert!(logged_args
        .windows(2)
        .any(|w| w == ["--release-repo", "noelle-silva/sample-cli"]));
    let asset_args: Vec<&str> = logged_args
        .windows(2)
        .filter(|w| w[0] == "--asset")
        .map(|w| w[1].as_str())
        .collect();
    assert_eq!(asset_args.len(), 7, "{asset_args:?}");
    assert!(asset_args[0].ends_with(&format!("sample-cli-v{pkg_ver}-windows-x86_64.zip")));
    assert!(asset_args[1].ends_with("sample-cli.exe"));
    assert!(asset_args[2].ends_with(&format!("sample-cli-v{pkg_ver}-linux-x86_64.tar.gz")));
    assert!(asset_args[3].ends_with("sample-cli-linux-x86_64"));
    assert!(asset_args[4].ends_with(&format!("sample-cli-v{pkg_ver}-linux-aarch64.tar.gz")));
    assert!(asset_args[5].ends_with("sample-cli-linux-aarch64"));
    assert!(asset_args[6].ends_with("SHA256SUMS.txt"));
}
