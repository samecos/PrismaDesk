//! Offline checks that wake-buddy CLI help stays current and matches the docs.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn repo_file(relative: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(relative);
    let raw =
        fs::read_to_string(&path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
    raw.replace("\r\n", "\n")
}

fn run_help(args: &[&str], secret_env: Option<&str>) -> String {
    let mut command = Command::new(env!("CARGO_BIN_EXE_prismadesk-wake-buddy"));
    command.args(args);
    if let Some(secret) = secret_env {
        command.env("PRISMA_CLUSTER_KEY", secret);
    }
    let output = command.output().expect("run prismadesk-wake-buddy");
    assert!(
        output.status.success(),
        "prismadesk-wake-buddy {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn cli_help_lists_current_arguments_and_subcommands() {
    let top = run_help(&["--help"], None);
    for subcommand in ["daemon", "wol", "webhook", "selftest"] {
        assert!(
            top.contains(subcommand),
            "top-level help must list {subcommand}"
        );
    }

    let secret = "super-secret-cluster-key";
    let daemon = run_help(&["daemon", "--help"], Some(secret));
    for expected in [
        "--server",
        "--device-id",
        "--device-name",
        "--cluster-key",
        "--identity-dir",
        "--rotate-identity",
        "--heartbeat-secs",
        "--probe-target",
        "--probe-timeout-secs",
        "--wol-source-port",
        "--power-cycle-delay-secs",
        "127.0.0.1:21116",
        "release-pin",
    ] {
        assert!(
            daemon.contains(expected),
            "daemon --help must contain {expected}"
        );
    }
    assert!(
        !daemon.contains("--signaling"),
        "daemon must not advertise the obsolete --signaling flag"
    );
    assert!(
        !daemon.contains("--buddy-id"),
        "daemon must not advertise the obsolete --buddy-id flag"
    );
    assert!(
        !daemon.contains(secret),
        "daemon --help must hide PRISMA_CLUSTER_KEY values"
    );

    let wol = run_help(&["wol", "--help"], None);
    for expected in ["--mac", "--target", "--source-port", "255.255.255.255:9"] {
        assert!(wol.contains(expected), "wol --help must contain {expected}");
    }
    let webhook = run_help(&["webhook", "--help"], None);
    for expected in [
        "--provider",
        "--url",
        "--entity",
        "--bearer",
        "--power-cycle",
        "--cycle-delay-secs",
        "--timeout-secs",
    ] {
        assert!(
            webhook.contains(expected),
            "webhook --help must contain {expected}"
        );
    }
}

#[test]
fn docs_match_wake_buddy_cli_and_safe_test_entry() {
    let readme = repo_file("README.md");
    let guide = repo_file("docs/AGENT_GUIDE.md");
    for expected in [
        "daemon \\\n  --server 203.0.113.10:21116",
        "--device-id home-nas-buddy",
        "release-pin --device-id",
        "不存在 `--signaling` 或 `--buddy-id`",
        "## 快速开始（安全路径：只编译与离线验证）",
        "### 真机验证（单独执行，会操作真实桌面）",
    ] {
        assert!(
            readme.contains(expected),
            "README.md must contain {expected:?}"
        );
    }
    for obsolete in [
        "--signaling 203.0.113.10:21116",
        "--buddy-id home-nas-buddy",
        "### 1. 编译与运行全套测试",
    ] {
        assert!(
            !readme.contains(obsolete),
            "README.md must not contain obsolete {obsolete:?}"
        );
    }
    assert!(
        guide.contains("daemon --server 主机:21116 --device-id 节点号"),
        "AGENT_GUIDE.md must show the current daemon arguments"
    );
    assert!(
        guide.contains("release-pin"),
        "AGENT_GUIDE.md must document the serverd release-pin command"
    );
    let main = repo_file("crates/wake-buddy/src/main.rs");
    for field in [
        "server: String",
        "device_id: String",
        "rotate_identity: bool",
    ] {
        assert!(
            main.contains(field),
            "wake-buddy main.rs must define {field}"
        );
    }
    for env_name in ["PRISMA_SERVER", "PRISMA_BUDDY_ID", "PRISMA_CLUSTER_KEY"] {
        assert!(
            main.contains(env_name),
            "wake-buddy main.rs must reference {env_name}"
        );
    }
}
