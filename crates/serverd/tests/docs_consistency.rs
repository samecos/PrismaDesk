//! Offline checks that documentation, CLI help, protocol constants and deployment
//! configuration stay aligned.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use prismadesk_net::{REPLAY_WINDOW_SIZE, REPLAY_WINDOW_WORDS};
use prismadesk_proto::{
    DEFAULT_LAN_DISCOVERY_PORT, DEFAULT_RELAY_TLS_PORT, DEFAULT_RELAY_UDP_PORT,
    DEFAULT_SIGNALING_PORT, DEFAULT_STUN_PRIMARY_PORT, DEFAULT_STUN_SECONDARY_PORT,
    MAX_SAFE_UDP_MTU, VideoShardHeader, WireHeader,
};

fn repo_file(relative: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(relative);
    let raw =
        fs::read_to_string(&path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
    raw.replace("\r\n", "\n")
}

fn assert_contains(haystack: &str, needle: &str, label: &str) {
    assert!(haystack.contains(needle), "{label} must contain {needle:?}");
}

fn assert_not_contains(haystack: &str, needle: &str, label: &str) {
    assert!(
        !haystack.contains(needle),
        "{label} must not contain {needle:?}"
    );
}

fn run_bin_help(args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_prismadesk-serverd"))
        .args(args)
        .output()
        .expect("run prismadesk-serverd");
    assert!(
        output.status.success(),
        "prismadesk-serverd {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Returns the contents of fenced code blocks in `markdown`.
fn code_blocks(markdown: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut current: Option<String> = None;
    for line in markdown.lines() {
        if let Some(block) = current.as_mut() {
            if line.trim_start().starts_with("```") {
                blocks.push(std::mem::take(block));
                current = None;
            } else {
                block.push_str(line);
                block.push('\n');
            }
        } else if line.trim_start().starts_with("```") {
            current = Some(String::new());
        }
    }
    blocks
}

#[test]
fn protocol_constants_and_docs_agree() {
    assert_eq!(WireHeader::LEN, 28);
    assert_eq!(VideoShardHeader::LEN, 34);
    assert_eq!(MAX_SAFE_UDP_MTU, 1360);
    assert_eq!(REPLAY_WINDOW_WORDS, 1024);
    assert_eq!(REPLAY_WINDOW_SIZE, 65_536);
    assert_eq!(DEFAULT_SIGNALING_PORT, 21116);
    assert_eq!(DEFAULT_STUN_PRIMARY_PORT, 21117);
    assert_eq!(DEFAULT_STUN_SECONDARY_PORT, 21118);
    assert_eq!(DEFAULT_RELAY_UDP_PORT, 21119);
    assert_eq!(DEFAULT_RELAY_TLS_PORT, 443);
    assert_eq!(DEFAULT_LAN_DISCOVERY_PORT, 21120);

    let arch = repo_file("docs/ARCHITECTURE.md");
    assert_contains(&arch, "28 字节 `WireHeader`", "ARCHITECTURE.md");
    assert_contains(&arch, "34 字节 `VideoShardHeader`", "ARCHITECTURE.md");
    assert_contains(&arch, "65536 包滑动防重放窗口", "ARCHITECTURE.md");
    assert_not_contains(&arch, "22 字节 `VideoShardHeader`", "ARCHITECTURE.md");
    assert_not_contains(&arch, "64 包滑动防重放窗口", "ARCHITECTURE.md");
    assert_not_contains(&arch, "UDP/TLS-443", "ARCHITECTURE.md");
    assert_contains(&arch, "不是 TLS", "ARCHITECTURE.md");

    let guide = repo_file("docs/AGENT_GUIDE.md");
    assert_contains(&guide, "`WireHeader::LEN` 为 28", "AGENT_GUIDE.md");
    assert_contains(&guide, "`VideoShardHeader::LEN` 为 34", "AGENT_GUIDE.md");
    assert_contains(&guide, "65536 包抗重放窗口", "AGENT_GUIDE.md");
    assert_not_contains(&guide, "22 字节", "AGENT_GUIDE.md");

    let readme = repo_file("README.md");
    assert_contains(&readme, "65536 包抗重放窗口", "README.md");
    assert_not_contains(&readme, "22 字节 `VideoShardHeader`", "README.md");

    for (label, text) in [("README.md", &readme), ("AGENT_GUIDE.md", &guide)] {
        for port in ["21116", "21117", "21118", "21119", "21120", "21121"] {
            assert_contains(text, port, label);
        }
        assert_contains(text, "8443", label);
        assert_contains(text, "release-pin", label);
    }

    let compose = repo_file("deploy/docker-compose.yml");
    for mapping in [
        "21116:21116/tcp",
        "21117:21117/udp",
        "21118:21118/udp",
        "21119:21119/udp",
        "8443:8443/tcp",
    ] {
        assert_contains(&compose, mapping, "deploy/docker-compose.yml");
        assert_contains(&readme, mapping, "README.md");
    }
    assert_contains(
        &compose,
        "PRISMA_RELAY_TCP_BIND: \"0.0.0.0:8443\"",
        "deploy/docker-compose.yml",
    );
    assert_contains(&guide, "8443:8443", "AGENT_GUIDE.md");
    assert_contains(&readme, "不是 TLS", "README.md");
    assert_not_contains(&readme, "UDP/TLS-443", "README.md");
}

#[test]
fn readme_quick_start_stays_offline_and_documents_current_cli() {
    let readme = repo_file("README.md");
    assert_contains(
        &readme,
        "## 快速开始（安全路径：只编译与离线验证）",
        "README.md",
    );
    let quick_start_start = readme
        .find("## 快速开始（安全路径：只编译与离线验证）")
        .expect("quick start heading");
    let real_start = readme
        .find("### 真机验证（单独执行，会操作真实桌面）")
        .expect("real-device heading");
    assert!(
        quick_start_start < real_start,
        "quick start must come before real-device commands"
    );
    let quick_start = &readme[quick_start_start..real_start];

    // The safe quick start may mention the unsafe command in prose, but must never place it
    // inside a runnable code block.
    for block in code_blocks(quick_start) {
        assert_not_contains(&block, "cargo test --workspace", "quick-start code block");
        assert_not_contains(&block, "--ignored", "quick-start code block");
        assert_not_contains(&block, "live_control_machine_e2e", "quick-start code block");
    }
    for expected in [
        "cargo check --locked --workspace --all-targets",
        "cargo test --locked -p prismadesk-proto -p prismadesk-net --lib",
        "--test docs_consistency",
        "cargo test --locked -p prismadesk-wake-buddy",
        "cargo test --locked -p prismadesk-desktop --bin prismadesk-desktop -- config::tests::",
        "daemon \\\n  --server 203.0.113.10:21116",
        "--device-id home-nas-buddy",
        "release-pin --device-id",
        "Engine Preview Mode",
        "真实支持矩阵",
        "验证条件",
    ] {
        assert_contains(quick_start, expected, "README.md quick start");
    }
    for obsolete in [
        "--signaling 203.0.113.10:21116",
        "--buddy-id home-nas-buddy",
        "### 1. 编译与运行全套测试",
    ] {
        assert_not_contains(&readme, obsolete, "README.md");
    }

    // System-change and scheduled-task versus Windows-service documentation.
    assert_contains(&readme, "-EnableWol", "README.md");
    assert_contains(&readme, "-RegisterService", "README.md");
    assert_contains(&readme, "HiberbootEnabled=0", "README.md");
    assert_contains(&readme, "21120-21130", "README.md");
    assert_contains(&readme, "计划任务", "README.md");
    assert_contains(&readme, "`PrismaDeskHost`", "README.md");
    assert_contains(&readme, "`PrismaDeskService`", "README.md");

    let guide = repo_file("docs/AGENT_GUIDE.md");
    assert_contains(&guide, "HiberbootEnabled=0", "AGENT_GUIDE.md");
    assert_contains(&guide, "21120-21130", "AGENT_GUIDE.md");
    assert_contains(&guide, "`PrismaDeskHost`", "AGENT_GUIDE.md");
    assert_contains(&guide, "`PrismaDeskService`", "AGENT_GUIDE.md");
    assert_not_contains(
        &guide,
        "传入的 `--signaling` 与独立宿主实际接受的 `--server` 不符",
        "AGENT_GUIDE.md",
    );
    assert_not_contains(&guide, "README 里有几处和代码不一致", "AGENT_GUIDE.md");
}

#[test]
fn serverd_cli_help_matches_documented_flags() {
    let help = run_bin_help(&["--help"]);
    for flag in [
        "--signaling-bind",
        "--stun-primary-bind",
        "--stun-secondary-bind",
        "--relay-udp-bind",
        "--relay-tcp-bind",
        "--public-relay-ip",
        "--cluster-key",
        "--relay-ttl-secs",
        "--status-file",
        "release-pin",
    ] {
        assert_contains(&help, flag, "serverd --help");
    }
    let release_help = run_bin_help(&["release-pin", "--help"]);
    for expected in ["--device-id", "--server", "127.0.0.1:21116"] {
        assert_contains(&release_help, expected, "serverd release-pin --help");
    }
    let main = repo_file("crates/serverd/src/main.rs");
    for field in [
        "public_relay_ip",
        "relay_tcp_bind",
        "cluster_key",
        "ReleasePin",
        "device_id",
    ] {
        assert_contains(&main, field, "crates/serverd/src/main.rs");
    }
}

#[test]
fn install_script_has_utf8_bom_for_powershell_51() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("scripts/install-windows-host.ps1");
    let bytes = fs::read(&path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
    assert!(
        bytes.starts_with(&[0xEF, 0xBB, 0xBF]),
        "scripts/install-windows-host.ps1 must be UTF-8 with BOM so Windows PowerShell 5.1 \
         decodes its non-ASCII text as UTF-8 on non-CJK ANSI code pages"
    );
}

#[test]
fn install_script_and_host_cli_arguments_agree() {
    let script = repo_file("scripts/install-windows-host.ps1");
    let task_line = script
        .lines()
        .find(|line| line.trim_start().starts_with("$taskArgs ="))
        .expect("install script must define $taskArgs");
    assert_not_contains(
        task_line,
        "--cluster-key",
        "install script $taskArgs (cluster key stays in ACL-protected host.json)",
    );
    let mut flags: Vec<String> = task_line
        .split_whitespace()
        .map(|token| token.trim_matches('"'))
        .filter(|token| token.starts_with("--"))
        .map(str::to_string)
        .collect();
    flags.sort();
    flags.dedup();
    let expected = [
        "--config-json",
        "--device-id",
        "--device-name",
        "--quality",
        "--server",
        "--service-mode",
        "--stun-primary",
        "--stun-secondary",
    ];
    assert_eq!(
        flags,
        expected.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        "install script task arguments must match the standalone host CLI"
    );

    let host_main = repo_file("crates/host-win/src/main.rs");
    for flag in &expected {
        let field = flag.trim_start_matches("--").replace('-', "_");
        assert_contains(
            &host_main,
            &format!("{field}:"),
            "crates/host-win/src/main.rs",
        );
    }
    let readme = repo_file("README.md");
    for flag in [
        "--enable-host",
        "--controller-only",
        "--config",
        "--direct-port",
        "--no-password",
        "--connect",
        "--install-service",
    ] {
        assert_contains(&readme, flag, "README.md");
    }
    let desktop_main = repo_file("crates/desktop-client/src/main.rs");
    for field in [
        "enable_host",
        "controller_only",
        "direct_port",
        "no_password",
        "install_service",
    ] {
        assert_contains(
            &desktop_main,
            &format!("{field}:"),
            "crates/desktop-client/src/main.rs",
        );
    }
}
