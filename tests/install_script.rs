#![cfg(unix)]

//! Behaviour of `scripts/install.sh`: the stable `~/.chrome-controller/bin`
//! install that MCP clients and Chrome Native Messaging run, so cleaning Cargo's
//! `target/` directory never breaks them.
//!
//! Every test runs the real script under `/bin/bash` against a throwaway
//! `HOME`, `TMPDIR`, isolated `CARGO_TARGET_DIR` (when invoking real `cargo`),
//! and stand-in binaries, so nothing here touches the real install or repo `target/`.

use std::fs;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

const BIN: &str = "chrome-controller";
const PREFIX_NAME: &str = ".chrome-controller";
const TIMEOUT_VAR: &str = "CHROME_CONTROLLER_INSTALL_SMOKE_TIMEOUT";

/// What the real server prints for `initialize` (`rust/mcp.rs`).
const INITIALIZE_REPLY: &str = r#"{"id":1,"jsonrpc":"2.0","result":{"capabilities":{"tools":{}},"protocolVersion":"2024-11-05","serverInfo":{"name":"chrome-controller","version":"1.4.0"}}}"#;

const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"install-smoke-test","version":"1"}}}"#;

/// A stand-in for the single `chrome-controller` binary.
/// - `--version`: prints `chrome-controller 1.4.0`
/// - `native-host`: idles like a running host
/// - `mcp`: reads one line from stdin, executes `on_smoke`, answers `initialize`
fn fake_body(tag: &str, on_smoke: &str) -> String {
    format!(
        "#!/bin/sh\n# {tag}\n\
         if [ \"$1\" = \"--version\" ]; then echo '{BIN} 1.4.0'; exit 0; fi\n\
         if [ \"$1\" = \"native-host\" ]; then while :; do sleep 1; done; fi\n\
         if [ \"$1\" = \"mcp\" ]; then\n\
           IFS= read -r line\n\
           {on_smoke}\n\
           case $line in *'\"method\":\"initialize\"'*) echo '{INITIALIZE_REPLY}' ;; esac\n\
           exit 0\n\
         fi\n\
         exit 1\n"
    )
}

/// A binary whose `mcp` subcommand answers `reply` and exits `status`.
fn replying_mcp_body(reply: &str, status: i32) -> String {
    format!(
        "#!/bin/sh\n\
         if [ \"$1\" = \"--version\" ]; then echo '{BIN} 1.4.0'; exit 0; fi\n\
         IFS= read -r line\n\
         echo '{reply}'\n\
         exit {status}\n"
    )
}

struct Sandbox {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir(root.join("home")).unwrap();
        fs::create_dir(root.join("tmp")).unwrap();
        Self { _dir: dir, root }
    }

    fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    fn tmp(&self) -> PathBuf {
        self.root.join("tmp")
    }

    fn prefix(&self) -> PathBuf {
        self.home().join(PREFIX_NAME)
    }

    fn bin_dir(&self) -> PathBuf {
        self.prefix().join("bin")
    }

    fn dest(&self) -> PathBuf {
        self.bin_dir().join(BIN)
    }

    fn previous(&self) -> PathBuf {
        self.bin_dir().join(format!("{BIN}.previous"))
    }

    fn lock(&self) -> PathBuf {
        self.prefix().join(".install.lock")
    }

    fn write_executable(&self, name: &str, body: &str) -> PathBuf {
        let path = self.root.join(name);
        fs::write(&path, body).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// Passes both `--version` and `mcp` smoke checks; `tag` makes its bytes unique.
    fn good_binary(&self, tag: &str) -> PathBuf {
        self.write_executable(tag, &fake_body(tag, ""))
    }

    fn binary_with_smoke_hook(&self, tag: &str, on_smoke: &str) -> PathBuf {
        self.write_executable(tag, &fake_body(tag, on_smoke))
    }

    fn command(&self, args: &[&str], env: &[(&str, &str)]) -> Command {
        let mut cmd = Command::new("/bin/bash");
        cmd.arg(script())
            .args(args)
            .env("HOME", self.home())
            .env("XDG_CONFIG_HOME", self.home().join(".config"))
            .env("CHROME_CONTROLLER_PQC_DIR", self.root.join("pqc"))
            .env("TMPDIR", self.tmp())
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_TARGET_DIR")
            .env_remove("CARGO_BUILD_TARGET")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove(TIMEOUT_VAR)
            .envs(env.iter().copied());
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_with_env(args, &[])
    }

    fn run_with_env(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        self.command(args, env).output().unwrap()
    }

    fn install(&self, binary: &Path) -> Output {
        self.run(&["--binary", binary.to_str().unwrap()])
    }

    fn spawn_install(&self, binary: &Path) -> Child {
        self.command(&["--binary", binary.to_str().unwrap()], &[])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    /// Nothing may remain from an install run except `.install.lock`:
    /// no staged copy, no lock state, no smoke-test output or input.
    fn assert_no_leftovers(&self) {
        if let Ok(entries) = fs::read_dir(self.bin_dir()) {
            for entry in entries {
                let name = entry.unwrap().file_name().into_string().unwrap();
                assert!(!name.starts_with('.'), "staged file left behind: {name}");
            }
        }
        if let Ok(entries) = fs::read_dir(self.prefix()) {
            for entry in entries {
                let name = entry.unwrap().file_name().into_string().unwrap();
                assert!(
                    !name.starts_with(".install.state")
                        && !name.starts_with(&format!(".{BIN}.smoke-")),
                    "temp file left behind: {name}"
                );
            }
        }
        let tmp: Vec<_> = fs::read_dir(self.tmp()).unwrap().collect();
        assert!(tmp.is_empty(), "smoke-test files left in TMPDIR: {tmp:?}");
    }
}

fn script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/install.sh")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn assert_success(out: &Output) {
    assert!(
        out.status.success(),
        "install failed\nstdout:\n{}\nstderr:\n{}",
        stdout(out),
        stderr(out)
    );
}

fn assert_failure_mentions(out: &Output, needle: &str) {
    assert!(
        !out.status.success(),
        "install unexpectedly succeeded:\n{}",
        stdout(out)
    );
    assert!(
        stderr(out).contains(needle),
        "stderr does not mention {needle:?}:\n{}",
        stderr(out)
    );
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
}

fn wait_for(what: &str, timeout: Duration, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < timeout, "timed out waiting for {what}");
        sleep(Duration::from_millis(50));
    }
}

fn read_pid(path: &Path) -> u32 {
    fs::read_to_string(path).unwrap().trim().parse().unwrap()
}

fn native_manifest_path(home: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        home.join("Library/Application Support/Google/Chrome/NativeMessagingHosts/com.dst.chrome_controller.json")
    } else {
        home.join(".config/google-chrome/NativeMessagingHosts/com.dst.chrome_controller.json")
    }
}

// --- install, reinstall, rollback -------------------------------------------

#[test]
fn fresh_install_puts_an_executable_copy_under_a_private_home_prefix() {
    let sb = Sandbox::new();
    let built = sb.good_binary("v1");

    let out = sb.install(&built);

    assert_success(&out);
    assert_eq!(fs::read(sb.dest()).unwrap(), fs::read(&built).unwrap());
    assert_eq!(mode(&sb.dest()), 0o755);
    assert_eq!(mode(&sb.prefix()), 0o700);
    assert!(
        !sb.previous().exists(),
        "a first install has nothing to keep"
    );
    assert!(stdout(&out).contains(sb.dest().to_str().unwrap()));
    sb.assert_no_leftovers();
}

#[test]
fn the_installed_copy_survives_deleting_the_build_output() {
    let sb = Sandbox::new();
    let built = sb.good_binary("v1");
    assert_success(&sb.install(&built));

    fs::remove_file(&built).unwrap();

    let mut child = Command::new(sb.dest())
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    writeln!(child.stdin.take().unwrap(), "{INITIALIZE}").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    assert!(stdout(&out).contains(&format!("\"name\":\"{BIN}\"")));
}

#[test]
fn reinstalling_an_identical_binary_leaves_the_install_untouched() {
    let sb = Sandbox::new();
    let built = sb.good_binary("v1");
    assert_success(&sb.install(&built));
    let inode = fs::metadata(sb.dest()).unwrap().ino();

    let out = sb.install(&built);

    assert_success(&out);
    assert!(stdout(&out).contains("already up to date"));
    assert_eq!(fs::metadata(sb.dest()).unwrap().ino(), inode);
    assert!(!sb.previous().exists());
    sb.assert_no_leftovers();
}

#[test]
fn upgrading_swaps_in_a_new_file_and_keeps_the_old_one_as_previous() {
    let sb = Sandbox::new();
    let v1 = sb.good_binary("v1");
    let v2 = sb.good_binary("v2");
    assert_success(&sb.install(&v1));
    let old_inode = fs::metadata(sb.dest()).unwrap().ino();

    let out = sb.install(&v2);

    assert_success(&out);
    assert_eq!(fs::read(sb.dest()).unwrap(), fs::read(&v2).unwrap());
    assert_eq!(fs::read(sb.previous()).unwrap(), fs::read(&v1).unwrap());
    // Atomic rename: running processes keep their inode and macOS code
    // signature validation does not fault on an overwritten binary.
    assert_ne!(fs::metadata(sb.dest()).unwrap().ino(), old_inode);
    assert!(
        !stdout(&out).contains("until restarted"),
        "nothing runs the installed binary, so there is nothing to restart"
    );
    sb.assert_no_leftovers();
}

#[test]
fn installing_the_previous_binary_rolls_back() {
    let sb = Sandbox::new();
    let v1 = sb.good_binary("v1");
    let v2 = sb.good_binary("v2");
    assert_success(&sb.install(&v1));
    assert_success(&sb.install(&v2));

    let out = sb.install(&sb.previous());

    assert_success(&out);
    assert_eq!(fs::read(sb.dest()).unwrap(), fs::read(&v1).unwrap());
    assert_eq!(fs::read(sb.previous()).unwrap(), fs::read(&v2).unwrap());
    sb.assert_no_leftovers();
}

#[test]
fn the_real_binary_passes_the_smoke_test_and_extension_id_registers_manifest() {
    let sb = Sandbox::new();
    let real = env!("CARGO_BIN_EXE_chrome-controller");
    let ext_id = "abcdefghijklmnopabcdefghijklmnop";

    let out = sb.run(&["--binary", real, "--extension-id", ext_id]);

    assert_success(&out);
    assert_eq!(fs::read(sb.dest()).unwrap(), fs::read(real).unwrap());
    let manifest_path = native_manifest_path(&sb.home());
    assert!(manifest_path.exists());
    let manifest: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
    assert_eq!(manifest["path"], sb.dest().to_str().unwrap());
    assert_eq!(
        manifest["allowed_origins"],
        serde_json::json!([format!("chrome-extension://{ext_id}/")])
    );
    assert!(!stdout(&out).contains("warning:"), "{}", stdout(&out));
    sb.assert_no_leftovers();
}

#[test]
fn an_explicit_absolute_prefix_is_honoured() {
    let sb = Sandbox::new();
    let prefix = sb.root.join("custom-prefix");
    let built = sb.good_binary("v1");

    let out = sb.run(&[
        "--prefix",
        prefix.to_str().unwrap(),
        "--binary",
        built.to_str().unwrap(),
    ]);

    assert_success(&out);
    assert!(prefix.join("bin").join(BIN).exists());
    assert!(!sb.dest().exists());
}

#[test]
fn an_explicit_prefix_works_without_home() {
    let sb = Sandbox::new();
    let prefix = sb.root.join("custom-prefix");
    let built = sb.good_binary("v1");

    let out = sb
        .command(
            &[
                "--prefix",
                prefix.to_str().unwrap(),
                "--binary",
                built.to_str().unwrap(),
            ],
            &[],
        )
        .env_remove("HOME")
        .output()
        .unwrap();

    assert_success(&out);
    assert!(prefix.join("bin").join(BIN).exists());
    assert!(!stderr(&out).contains("unbound"), "{}", stderr(&out));
}

// --- the build and cleanup step ---------------------------------------------

/// A `cargo` stand-in: records its invocations, emits build artifact JSON,
/// responds to `metadata`, and honours `clean`.
fn cargo_stub(
    sb: &Sandbox,
    artifact: &Path,
    target_dir: &Path,
    build_status: i32,
) -> (PathBuf, PathBuf) {
    let log = sb.root.join("cargo.log");
    let stub = sb.write_executable(
        "cargo-stub",
        &format!(
            "#!/bin/sh\necho \"$@\" >> '{log}'\n\
             if [ \"$1\" = build ]; then\n\
               [ {build_status} -eq 0 ] || exit {build_status}\n\
               echo '{{\"reason\":\"build-script-executed\"}}'\n\
               echo '{{\"reason\":\"compiler-artifact\",\"executable\":\"{exe}\"}}'\n\
               exit 0\n\
             fi\n\
             if [ \"$1\" = metadata ]; then\n\
               echo '{{\"packages\":[],\"target_directory\":\"{target}\",\"version\":1}}'\n\
               exit 0\n\
             fi\n\
             if [ \"$1\" = clean ]; then\n\
               rm -rf '{target}'\n\
               exit 0\n\
             fi\n\
             exit 1\n",
            log = log.display(),
            exe = artifact.display(),
            target = target_dir.display(),
        ),
    );
    (stub, log)
}

fn stub_artifact(sb: &Sandbox, tag: &str) -> (PathBuf, PathBuf) {
    let target_dir = sb.root.join("stub-target").join(tag);
    let release_dir = target_dir.join("release");
    fs::create_dir_all(&release_dir).unwrap();
    let artifact = release_dir.join(BIN);
    fs::copy(sb.good_binary(tag), &artifact).unwrap();
    (artifact, target_dir)
}

#[test]
fn the_default_run_builds_locked_installs_and_cleans_target() {
    let sb = Sandbox::new();
    let (artifact, target_dir) = stub_artifact(&sb, "built");
    let artifact_bytes = fs::read(&artifact).unwrap();
    let (stub, log) = cargo_stub(&sb, &artifact, &target_dir, 0);

    let out = sb.run_with_env(&[], &[("CARGO", stub.to_str().unwrap())]);

    assert_success(&out);
    let args = fs::read_to_string(&log).unwrap();
    assert!(
        args.contains(&format!("build --release --locked --bin {BIN}")),
        "{args}"
    );
    assert!(args.contains("clean --manifest-path"), "{args}");
    assert!(!target_dir.exists(), "default install must clean target/");
    assert_eq!(fs::read(sb.dest()).unwrap(), artifact_bytes);
    assert!(stdout(&out).contains("cleaned Cargo target directory"));
    sb.assert_no_leftovers();
}

#[test]
fn keep_target_skips_cargo_clean() {
    let sb = Sandbox::new();
    let (artifact, target_dir) = stub_artifact(&sb, "kept");
    let (stub, log) = cargo_stub(&sb, &artifact, &target_dir, 0);

    let out = sb.run_with_env(&["--keep-target"], &[("CARGO", stub.to_str().unwrap())]);

    assert_success(&out);
    let args = fs::read_to_string(&log).unwrap();
    assert!(!args.contains("clean "), "{args}");
    assert!(target_dir.exists(), "--keep-target must keep target/");
    assert_eq!(fs::read(sb.dest()).unwrap(), fs::read(&artifact).unwrap());
    sb.assert_no_leftovers();
}

#[test]
fn a_failed_build_leaves_installed_binary_and_target_unchanged() {
    let sb = Sandbox::new();
    let v1 = sb.good_binary("v1");
    assert_success(&sb.install(&v1));
    let (artifact, target_dir) = stub_artifact(&sb, "never");
    let (stub, log) = cargo_stub(&sb, &artifact, &target_dir, 101);

    let out = sb.run_with_env(&[], &[("CARGO", stub.to_str().unwrap())]);

    assert_failure_mentions(&out, "cargo build failed");
    assert_eq!(fs::read(sb.dest()).unwrap(), fs::read(&v1).unwrap());
    assert!(!sb.previous().exists());
    assert!(target_dir.exists());
    assert!(!fs::read_to_string(&log).unwrap().contains("clean "));
    sb.assert_no_leftovers();
}

#[test]
fn a_build_that_reports_no_executable_is_an_error() {
    let sb = Sandbox::new();
    let log = sb.root.join("cargo.log");
    let stub = sb.write_executable(
        "cargo-stub",
        &format!(
            "#!/bin/sh\necho \"$@\" >> '{}'\necho '{{\"reason\":\"build-finished\"}}'\n",
            log.display()
        ),
    );

    let out = sb.run_with_env(&[], &[("CARGO", stub.to_str().unwrap())]);

    assert_failure_mentions(&out, "did not report");
    assert!(!sb.dest().exists());
    assert!(!fs::read_to_string(&log).unwrap().contains("clean "));
}

#[test]
fn an_explicit_binary_never_invokes_cargo() {
    let sb = Sandbox::new();
    let (artifact, target_dir) = stub_artifact(&sb, "unused");
    let (stub, log) = cargo_stub(&sb, &artifact, &target_dir, 0);
    let built = sb.good_binary("v1");

    let out = sb.run_with_env(
        &["--binary", built.to_str().unwrap()],
        &[("CARGO", stub.to_str().unwrap())],
    );

    assert_success(&out);
    assert!(!log.exists(), "cargo ran: {:?}", fs::read_to_string(&log));
    assert_eq!(fs::read(sb.dest()).unwrap(), fs::read(&built).unwrap());
}

#[test]
fn skip_build_finds_artifact_through_cargo_metadata_and_keep_target_keeps_it() {
    let sb = Sandbox::new();
    let target = sb.root.join("metadata-target");
    fs::create_dir_all(target.join("release")).unwrap();
    let artifact = target.join("release").join(BIN);
    fs::copy(sb.good_binary("artifact"), &artifact).unwrap();
    let stub = sb.write_executable(
        "cargo-metadata-stub",
        &format!(
            "#!/bin/sh\n[ \"$1\" = metadata ] || exit 1\necho '{{\"packages\":[],\"target_directory\":\"{}\",\"version\":1}}'\n",
            target.display()
        ),
    );

    let out = sb.run_with_env(
        &["--skip-build", "--keep-target"],
        &[("CARGO", stub.to_str().unwrap())],
    );

    assert_success(&out);
    assert_eq!(fs::read(sb.dest()).unwrap(), fs::read(&artifact).unwrap());
}

#[test]
fn skip_build_honours_cargo_target_dir_and_cleans_only_isolated_target_with_real_cargo() {
    let sb = Sandbox::new();
    let isolated_target = sb.root.join("isolated-target");
    let triple = "aarch64-apple-darwin";
    fs::create_dir_all(isolated_target.join(triple).join("release")).unwrap();
    let artifact = isolated_target.join(triple).join("release").join(BIN);
    fs::copy(sb.good_binary("artifact"), &artifact).unwrap();
    let artifact_bytes = fs::read(&artifact).unwrap();

    let out = sb.run_with_env(
        &["--skip-build"],
        &[
            ("CARGO_TARGET_DIR", isolated_target.to_str().unwrap()),
            ("CARGO_BUILD_TARGET", triple),
        ],
    );

    assert_success(&out);
    assert_eq!(fs::read(sb.dest()).unwrap(), artifact_bytes);
    assert!(
        !isolated_target.exists(),
        "real cargo clean should remove isolated CARGO_TARGET_DIR"
    );

    // Installed binary still executes cleanly after target cleanup.
    let ver = Command::new(sb.dest()).arg("--version").output().unwrap();
    assert!(ver.status.success());
}

#[test]
fn skip_build_without_an_artifact_says_how_to_build_it() {
    let sb = Sandbox::new();
    let empty = sb.root.join("empty-target");

    let out = sb.run_with_env(
        &["--skip-build"],
        &[("CARGO_TARGET_DIR", empty.to_str().unwrap())],
    );

    assert_failure_mentions(&out, "without --skip-build");
    assert!(!sb.dest().exists());
}

// --- rejected candidates ------------------------------------------------------

#[test]
fn a_binary_that_fails_version_check_is_rejected() {
    let sb = Sandbox::new();
    let v1 = sb.good_binary("v1");
    let bad_ver = sb.write_executable("bad-ver", "#!/bin/sh\necho 'other-tool 1.0'\n");
    assert_success(&sb.install(&v1));

    let out = sb.install(&bad_ver);

    assert_failure_mentions(&out, "smoke test");
    assert_eq!(fs::read(sb.dest()).unwrap(), fs::read(&v1).unwrap());
    sb.assert_no_leftovers();
}

#[test]
fn a_binary_that_fails_smoke_test_never_triggers_cargo_clean() {
    let sb = Sandbox::new();
    let target_dir = sb.root.join("stub-target").join("broken");
    let release_dir = target_dir.join("release");
    fs::create_dir_all(&release_dir).unwrap();
    let artifact = release_dir.join(BIN);
    fs::write(&artifact, "#!/bin/sh\nexit 3\n").unwrap();
    fs::set_permissions(&artifact, fs::Permissions::from_mode(0o755)).unwrap();
    let (stub, log) = cargo_stub(&sb, &artifact, &target_dir, 0);

    let out = sb.run_with_env(&[], &[("CARGO", stub.to_str().unwrap())]);

    assert_failure_mentions(&out, "smoke test");
    assert!(target_dir.exists(), "target/ must remain on failed smoke");
    assert!(!fs::read_to_string(&log).unwrap().contains("clean "));
    sb.assert_no_leftovers();
}

#[test]
fn a_server_reporting_a_different_name_is_rejected() {
    let sb = Sandbox::new();
    let impostor = sb.write_executable(
        "impostor",
        &replying_mcp_body(&INITIALIZE_REPLY.replace(BIN, "other-server"), 0),
    );

    let out = sb.install(&impostor);

    assert_failure_mentions(&out, "smoke test");
    assert!(!sb.dest().exists());
    sb.assert_no_leftovers();
}

#[test]
fn a_server_answering_initialize_with_an_error_is_rejected() {
    let sb = Sandbox::new();
    let failing = sb.write_executable(
        "failing",
        &replying_mcp_body(
            r#"{"id":1,"jsonrpc":"2.0","error":{"code":-32603,"message":"chrome-controller"}}"#,
            0,
        ),
    );

    let out = sb.install(&failing);

    assert_failure_mentions(&out, "smoke test");
    assert!(!sb.dest().exists());
    sb.assert_no_leftovers();
}

#[test]
fn a_server_that_answers_but_exits_with_failure_is_rejected() {
    let sb = Sandbox::new();
    let crashing = sb.write_executable("crashing", &replying_mcp_body(INITIALIZE_REPLY, 1));

    let out = sb.install(&crashing);

    assert_failure_mentions(&out, "smoke test");
    assert!(!sb.dest().exists());
    sb.assert_no_leftovers();
}

#[test]
fn a_binary_that_hangs_is_rejected_after_the_smoke_timeout() {
    let sb = Sandbox::new();
    let hanging = sb.binary_with_smoke_hook("hanging", "while :; do sleep 1; done");
    let started = Instant::now();

    let out = sb.run_with_env(
        &["--binary", hanging.to_str().unwrap()],
        &[(TIMEOUT_VAR, "1")],
    );

    assert_failure_mentions(&out, "smoke test");
    assert!(started.elapsed() < Duration::from_secs(15));
    assert!(!sb.dest().exists());
    sb.assert_no_leftovers();
}

#[test]
fn a_hanging_binary_that_ignores_sigterm_and_spawns_children_is_killed() {
    let sb = Sandbox::new();
    let pid_file = sb.root.join("candidate.pid");
    let child_pid_file = sb.root.join("child.pid");
    let stubborn = sb.binary_with_smoke_hook(
        "stubborn",
        &format!(
            "trap '' TERM\n\
             echo $$ > '{pid}'\n\
             sleep 30 &\n\
             echo $! > '{child}'\n\
             wait",
            pid = pid_file.display(),
            child = child_pid_file.display(),
        ),
    );
    let started = Instant::now();

    let out = sb.run_with_env(
        &["--binary", stubborn.to_str().unwrap()],
        &[(TIMEOUT_VAR, "2")],
    );

    assert_failure_mentions(&out, "smoke test");
    assert!(started.elapsed() < Duration::from_secs(15));
    assert!(
        !alive(read_pid(&pid_file)),
        "the candidate outlived the install"
    );
    assert!(
        child_pid_file.exists(),
        "expected candidate to spawn a child before timeout"
    );
    assert!(
        !alive(read_pid(&child_pid_file)),
        "the candidate child outlived the install"
    );
    sb.assert_no_leftovers();
}

#[test]
fn a_missing_binary_fails_without_installing_anything() {
    let sb = Sandbox::new();

    let out = sb.install(&sb.root.join("does-not-exist"));

    assert_failure_mentions(&out, "binary not found");
    assert!(!sb.dest().exists());
}

#[test]
fn a_non_executable_binary_is_rejected() {
    let sb = Sandbox::new();
    let built = sb.good_binary("v1");
    fs::set_permissions(&built, fs::Permissions::from_mode(0o644)).unwrap();

    let out = sb.install(&built);

    assert_failure_mentions(&out, "not executable");
    assert!(!sb.dest().exists());
}

// --- interruption -------------------------------------------------------------

#[test]
fn a_signal_during_the_smoke_test_kills_the_candidate_and_cleans_up() {
    for signal in ["TERM", "INT", "QUIT", "HUP"] {
        let sb = Sandbox::new();
        let v1 = sb.good_binary("v1");
        assert_success(&sb.install(&v1));
        let pid_file = sb.root.join("candidate.pid");
        let slow = sb.binary_with_smoke_hook(
            "slow",
            &format!(
                "echo $$ > '{}'\nwhile :; do sleep 1; done",
                pid_file.display()
            ),
        );

        let mut installer = sb.spawn_install(&slow);
        wait_for("the smoke test to start", Duration::from_secs(10), || {
            fs::read_to_string(&pid_file).is_ok_and(|s| s.ends_with('\n'))
        });
        let candidate = read_pid(&pid_file);
        let sent = Command::new("kill")
            .args(["-s", signal, &installer.id().to_string()])
            .status()
            .unwrap();
        assert!(sent.success());
        let status = installer.wait().unwrap();

        assert!(!status.success(), "SIG{signal}: install reported success");
        wait_for("the candidate to die", Duration::from_secs(3), || {
            !alive(candidate)
        });
        assert_eq!(
            fs::read(sb.dest()).unwrap(),
            fs::read(&v1).unwrap(),
            "SIG{signal}"
        );
        assert!(!sb.previous().exists(), "SIG{signal}");
        sb.assert_no_leftovers();
    }
}

#[test]
fn orphans_of_a_killed_install_are_swept_by_the_next_one() {
    let sb = Sandbox::new();
    fs::create_dir_all(sb.bin_dir()).unwrap();
    fs::write(
        sb.bin_dir().join(format!(".{BIN}.install.AbC123")),
        "partial",
    )
    .unwrap();
    fs::write(
        sb.bin_dir().join(format!(".{BIN}.previous.XyZ789")),
        "partial",
    )
    .unwrap();

    let out = sb.install(&sb.good_binary("v1"));

    assert_success(&out);
    sb.assert_no_leftovers();
}

// --- refused filesystem states ------------------------------------------------

#[test]
fn a_symlinked_destination_is_refused_and_its_target_left_alone() {
    let sb = Sandbox::new();
    let elsewhere = sb.root.join("elsewhere");
    fs::write(&elsewhere, "keep me").unwrap();
    fs::create_dir_all(sb.bin_dir()).unwrap();
    symlink(&elsewhere, sb.dest()).unwrap();

    let out = sb.install(&sb.good_binary("v1"));

    assert_failure_mentions(&out, "symlink");
    assert_eq!(fs::read_to_string(&elsewhere).unwrap(), "keep me");
    assert!(fs::symlink_metadata(sb.dest())
        .unwrap()
        .file_type()
        .is_symlink());
    sb.assert_no_leftovers();
}

#[test]
fn a_directory_at_the_destination_is_refused() {
    let sb = Sandbox::new();
    fs::create_dir_all(sb.dest()).unwrap();

    let out = sb.install(&sb.good_binary("v1"));

    assert_failure_mentions(&out, "not a regular file");
    assert!(sb.dest().is_dir());
    sb.assert_no_leftovers();
}

#[test]
fn a_symlinked_bin_directory_is_refused() {
    let sb = Sandbox::new();
    let elsewhere = sb.root.join("elsewhere-bin");
    fs::create_dir(&elsewhere).unwrap();
    fs::create_dir_all(sb.prefix()).unwrap();
    symlink(&elsewhere, sb.bin_dir()).unwrap();

    let out = sb.install(&sb.good_binary("v1"));

    assert_failure_mentions(&out, "symlink");
    assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
}

#[test]
fn a_symlinked_prefix_is_refused() {
    let sb = Sandbox::new();
    let elsewhere = sb.root.join("elsewhere-prefix");
    fs::create_dir(&elsewhere).unwrap();
    symlink(&elsewhere, sb.prefix()).unwrap();

    let out = sb.install(&sb.good_binary("v1"));

    assert_failure_mentions(&out, "symlink");
    assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
}

#[test]
fn a_directory_in_place_of_the_previous_slot_blocks_the_upgrade() {
    let sb = Sandbox::new();
    let v1 = sb.good_binary("v1");
    assert_success(&sb.install(&v1));
    fs::create_dir(sb.previous()).unwrap();

    let out = sb.install(&sb.good_binary("v2"));

    assert_failure_mentions(&out, "previous");
    assert_eq!(fs::read(sb.dest()).unwrap(), fs::read(&v1).unwrap());
    sb.assert_no_leftovers();
}

// --- locking ------------------------------------------------------------------

#[test]
fn an_install_holding_the_lock_blocks_a_concurrent_one() {
    let sb = Sandbox::new();
    fs::create_dir_all(sb.prefix()).unwrap();
    #[cfg(target_os = "macos")]
    let out = {
        let ready = sb.root.join("lock.ready");
        let mut holder = Command::new("/usr/bin/lockf")
            .arg("-k")
            .arg(sb.lock())
            .args([
                "/bin/sh",
                "-c",
                &format!("touch '{}' && exec sleep 60", ready.display()),
            ])
            .spawn()
            .unwrap();
        wait_for("the lock holder", Duration::from_secs(5), || ready.exists());
        let out = sb.install(&sb.good_binary("v1"));
        holder.kill().unwrap();
        holder.wait().unwrap();
        out
    };
    #[cfg(not(target_os = "macos"))]
    let out = {
        use std::io::Read;
        let mut holder = Command::new("flock")
            .arg("-x")
            .arg(sb.lock())
            .args(["/bin/sh", "-c", "echo ok; exec cat"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut byte = [0u8; 1];
        holder
            .stdout
            .as_mut()
            .unwrap()
            .read_exact(&mut byte)
            .unwrap();
        let out = sb.install(&sb.good_binary("v1"));
        drop(holder.stdin.take());
        holder.wait().unwrap();
        out
    };

    assert_failure_mentions(&out, "another install is running");
    assert!(!sb.dest().exists());
    sb.assert_no_leftovers();
}

#[test]
fn a_lock_file_left_by_a_finished_install_does_not_block() {
    let sb = Sandbox::new();
    fs::create_dir_all(sb.prefix()).unwrap();
    fs::write(sb.lock(), "").unwrap();

    let out = sb.install(&sb.good_binary("v1"));

    assert_success(&out);
    sb.assert_no_leftovers();
}

#[test]
fn a_symlinked_lock_file_is_refused() {
    let sb = Sandbox::new();
    let elsewhere = sb.root.join("elsewhere-lock");
    fs::write(&elsewhere, "keep me").unwrap();
    fs::create_dir_all(sb.prefix()).unwrap();
    symlink(&elsewhere, sb.lock()).unwrap();

    let out = sb.install(&sb.good_binary("v1"));

    assert_failure_mentions(&out, "symlink");
    assert_eq!(fs::read_to_string(&elsewhere).unwrap(), "keep me");
}

#[test]
fn concurrent_installs_never_overlap() {
    let sb = Sandbox::new();
    let log = sb.root.join("critical-section.log");
    let candidates: Vec<PathBuf> = (0..6)
        .map(|i| {
            sb.binary_with_smoke_hook(
                &format!("c{i}"),
                &format!(
                    "echo start >> '{log}'\nsleep 0.3\necho end >> '{log}'",
                    log = log.display()
                ),
            )
        })
        .collect();

    let installers: Vec<Child> = candidates.iter().map(|c| sb.spawn_install(c)).collect();
    let outputs: Vec<Output> = installers
        .into_iter()
        .map(|c| c.wait_with_output().unwrap())
        .collect();

    let lines: Vec<String> = fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    for pair in lines.chunks(2) {
        assert_eq!(pair, ["start", "end"], "smoke tests overlapped: {lines:?}");
    }
    let installed = fs::read(sb.dest()).unwrap();
    let mut successes = 0;
    for (out, candidate) in outputs.iter().zip(&candidates) {
        if out.status.success() {
            successes += 1;
        } else {
            assert!(
                stderr(out).contains("another install is running"),
                "{}",
                stderr(out)
            );
            assert_ne!(installed, fs::read(candidate).unwrap());
        }
    }
    assert!(successes >= 1);
    assert!(candidates.iter().any(|c| fs::read(c).unwrap() == installed));
    sb.assert_no_leftovers();
}

// --- arguments and environment ------------------------------------------------

#[test]
fn a_relative_prefix_is_rejected() {
    let sb = Sandbox::new();
    let built = sb.good_binary("v1");

    let out = sb.run(&[
        "--prefix",
        "relative/dir",
        "--binary",
        built.to_str().unwrap(),
    ]);

    assert_failure_mentions(&out, "absolute");
}

#[test]
fn an_unknown_argument_prints_usage_and_exits_with_2() {
    let sb = Sandbox::new();

    let out = sb.run(&["--bogus"]);

    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("Usage:"));
}

#[test]
fn an_option_missing_or_with_an_empty_value_exits_with_2() {
    for args in [
        vec!["--binary"],
        vec!["--prefix"],
        vec!["--extension-id"],
        vec!["--binary", ""],
        vec!["--prefix", ""],
        vec!["--extension-id", ""],
    ] {
        let sb = Sandbox::new();

        let out = sb.run(&args);

        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(stderr(&out).contains("Usage:"), "{args:?}");
        assert!(!sb.prefix().exists(), "{args:?} started an install");
    }
}

#[test]
fn an_invalid_extension_id_is_rejected_before_installing() {
    let sb = Sandbox::new();
    let out = sb.run(&["--extension-id", "not-valid-id"]);
    assert_failure_mentions(&out, "--extension-id");
    assert!(!sb.dest().exists());
}

#[test]
fn an_invalid_smoke_timeout_is_rejected_before_installing() {
    for value in ["soon", "0", "00", "08", "010", "-1", "99999"] {
        let sb = Sandbox::new();
        let built = sb.good_binary("v1");

        let out = sb.run_with_env(
            &["--binary", built.to_str().unwrap()],
            &[(TIMEOUT_VAR, value)],
        );

        assert_failure_mentions(&out, TIMEOUT_VAR);
        assert!(!sb.dest().exists(), "timeout {value:?}");
    }
}

// --- notices ------------------------------------------------------------------

#[test]
fn a_running_installed_copy_is_reported_as_still_on_the_old_binary() {
    let sb = Sandbox::new();
    assert_success(&sb.install(&sb.good_binary("v1")));
    let mut running = Command::new(sb.dest()).arg("native-host").spawn().unwrap();

    let out = sb.install(&sb.good_binary("v2"));
    running.kill().unwrap();
    running.wait().unwrap();

    assert_success(&out);
    assert!(
        stdout(&out).contains("until restarted (pids:")
            && stdout(&out).contains(&running.id().to_string()),
        "no restart notice:\n{}",
        stdout(&out)
    );
}

#[test]
fn stale_mcp_configs_and_native_manifest_are_reported() {
    let sb = Sandbox::new();
    let codex = sb.home().join(".codex");
    fs::create_dir_all(&codex).unwrap();
    fs::write(
        codex.join("config.toml"),
        format!("[mcp_servers.x]\ncommand = '/src/{BIN}/target/release/{BIN}'\n"),
    )
    .unwrap();
    let account = sb.home().join(".claude-account-2");
    fs::create_dir_all(&account).unwrap();
    fs::write(
        account.join(".claude.json"),
        format!("{{\"command\": \"/src/{BIN}/dist/mcp.js\"}}"),
    )
    .unwrap();
    let manifest = native_manifest_path(&sb.home());
    fs::create_dir_all(manifest.parent().unwrap()).unwrap();
    fs::write(
        &manifest,
        r#"{"name":"com.dst.chrome_controller","path":"/old/scripts/native-host-launcher.sh","type":"stdio"}"#,
    )
    .unwrap();

    let out = sb.install(&sb.good_binary("v1"));

    assert_success(&out);
    let text = stdout(&out);
    assert!(
        text.contains("still reference target/ or dist/mcp.js"),
        "{text}"
    );
    assert!(text.contains(".codex/config.toml"), "{text}");
    assert!(text.contains(".claude-account-2/.claude.json"), "{text}");
    assert!(
        text.contains("Native Messaging manifest") && text.contains("--extension-id"),
        "{text}"
    );
}

#[test]
fn up_to_date_mcp_configs_and_manifest_produce_no_warning() {
    let sb = Sandbox::new();
    fs::write(
        sb.home().join(".claude.json"),
        format!("{{\"command\": \"{}\"}}", sb.dest().display()),
    )
    .unwrap();
    let manifest = native_manifest_path(&sb.home());
    fs::create_dir_all(manifest.parent().unwrap()).unwrap();
    fs::write(
        &manifest,
        format!(
            "{{\"name\":\"com.dst.chrome_controller\",\"path\":\"{}\",\"type\":\"stdio\"}}",
            sb.dest().display()
        ),
    )
    .unwrap();

    let out = sb.install(&sb.good_binary("v1"));

    assert_success(&out);
    assert!(!stdout(&out).contains("warning"), "{}", stdout(&out));
}

#[test]
fn trailing_slash_on_symlinked_prefix_is_still_refused() {
    let sb = Sandbox::new();
    let elsewhere = sb.root.join("elsewhere-prefix");
    fs::create_dir(&elsewhere).unwrap();
    let link = sb.root.join("link-prefix");
    symlink(&elsewhere, &link).unwrap();

    let out = sb.run(&[
        "--prefix",
        &format!("{}/", link.display()),
        "--binary",
        sb.good_binary("v1").to_str().unwrap(),
    ]);

    assert_failure_mentions(&out, "symlink");
    assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
}

#[test]
fn existing_loose_prefix_permissions_are_tightened_and_world_writable_refused() {
    let sb = Sandbox::new();
    fs::create_dir_all(sb.prefix()).unwrap();
    fs::set_permissions(sb.prefix(), fs::Permissions::from_mode(0o755)).unwrap();

    let real = env!("CARGO_BIN_EXE_chrome-controller");
    let out = sb.run(&[
        "--binary",
        real,
        "--extension-id",
        "abcdefghijklmnopabcdefghijklmnop",
    ]);
    assert_success(&out);
    assert_eq!(mode(&sb.prefix()), 0o700);
    assert_eq!(mode(&sb.bin_dir()), 0o700);

    let bad_prefix = sb.root.join("writable-prefix");
    fs::create_dir(&bad_prefix).unwrap();
    fs::set_permissions(&bad_prefix, fs::Permissions::from_mode(0o777)).unwrap();
    let bad_out = sb.run(&[
        "--prefix",
        bad_prefix.to_str().unwrap(),
        "--binary",
        sb.good_binary("v1").to_str().unwrap(),
    ]);
    assert_failure_mentions(&bad_out, "writable");
}

#[test]
fn multiline_extension_id_is_rejected() {
    let sb = Sandbox::new();
    let built = sb.good_binary("v1");
    let multiline = "abcdefghijklmnopabcdefghijklmnop\nevil";
    let out = sb.run(&[
        "--extension-id",
        multiline,
        "--binary",
        built.to_str().unwrap(),
    ]);
    assert_failure_mentions(&out, "--extension-id");
    assert!(!sb.dest().exists());
}

#[test]
fn regex_metacharacters_in_prefix_are_escaped_in_warn_running() {
    let sb = Sandbox::new();
    let special_prefix = sb.root.join("build+1.[test]");
    let v1 = sb.good_binary("v1");
    assert_success(&sb.run(&[
        "--prefix",
        special_prefix.to_str().unwrap(),
        "--binary",
        v1.to_str().unwrap(),
    ]));
    let installed = special_prefix.join("bin").join(BIN);
    let mut running = Command::new(&installed).arg("native-host").spawn().unwrap();

    let out = sb.run(&[
        "--prefix",
        special_prefix.to_str().unwrap(),
        "--binary",
        sb.good_binary("v2").to_str().unwrap(),
    ]);
    running.kill().unwrap();
    running.wait().unwrap();

    assert_success(&out);
    assert!(
        stdout(&out).contains("until restarted (pids:")
            && stdout(&out).contains(&running.id().to_string()),
        "{}",
        stdout(&out)
    );
}

#[test]
fn mcp_spoofed_stderr_or_error_payload_fails_smoke_test() {
    let sb = Sandbox::new();
    let stderr_only = sb.write_executable(
        "stderr-only",
        &format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo '{BIN} 1.4.0'; exit 0; fi\n\
             IFS= read -r line\necho '{INITIALIZE_REPLY}' >&2\nexit 0\n"
        ),
    );
    let err_with_result_word = sb.write_executable(
        "err-payload",
        &replying_mcp_body(
            r#"{"id":1,"jsonrpc":"2.0","error":{"code":-32000,"message":"result name:chrome-controller"}}"#,
            0,
        ),
    );

    assert_failure_mentions(&sb.install(&stderr_only), "smoke test");
    assert_failure_mentions(&sb.install(&err_with_result_word), "smoke test");
    assert!(!sb.dest().exists());
    sb.assert_no_leftovers();
}

#[test]
fn grandchild_is_killed_and_lock_fd_is_never_leaked_to_candidates() {
    let sb = Sandbox::new();
    let grandchild_pid_file = sb.root.join("grandchild.pid");
    let leak_file = sb.root.join("fd9.leaked");
    let spawner = sb.binary_with_smoke_hook(
        "spawner",
        &format!(
            "trap '' TERM\n\
             if ( : >&9 ) 2>/dev/null; then echo leaked > '{leak}'; fi\n\
             /bin/sh -c 'trap \"\" TERM; sleep 30 & echo $! > \"{gc}\"; wait' &\n\
             while [ ! -s \"{gc}\" ]; do sleep 0.05; done\n\
             wait",
            leak = leak_file.display(),
            gc = grandchild_pid_file.display(),
        ),
    );
    let started = Instant::now();

    let out = sb.run_with_env(
        &["--binary", spawner.to_str().unwrap()],
        &[(TIMEOUT_VAR, "2")],
    );

    assert_failure_mentions(&out, "smoke test");
    assert!(started.elapsed() < Duration::from_secs(15));
    assert!(
        !leak_file.exists(),
        "install lock fd 9 leaked into smoke candidate"
    );
    assert!(grandchild_pid_file.exists(), "expected grandchild pid file");
    assert!(
        !alive(read_pid(&grandchild_pid_file)),
        "grandchild outlived smoke timeout"
    );

    // Subsequent install must immediately acquire `.install.lock` with no deadlock.
    let ok = sb.install(&sb.good_binary("v1"));
    assert_success(&ok);
    sb.assert_no_leftovers();
}

#[test]
fn a_non_directory_prefix_is_rejected() {
    let sb = Sandbox::new();
    fs::write(sb.prefix(), "not a directory").unwrap();

    let out = sb.install(&sb.good_binary("v1"));

    assert_failure_mentions(&out, "not a directory");
    assert!(sb.prefix().is_file());
    assert_eq!(fs::read_to_string(sb.prefix()).unwrap(), "not a directory");
}

#[test]
fn a_symlinked_previous_slot_blocks_the_upgrade() {
    let sb = Sandbox::new();
    let v1 = sb.good_binary("v1");
    assert_success(&sb.install(&v1));
    let elsewhere = sb.root.join("elsewhere-previous");
    fs::write(&elsewhere, "keep me").unwrap();
    symlink(&elsewhere, sb.previous()).unwrap();

    let out = sb.install(&sb.good_binary("v2"));

    assert_failure_mentions(&out, "previous");
    assert_eq!(fs::read(sb.dest()).unwrap(), fs::read(&v1).unwrap());
    assert_eq!(fs::read_to_string(&elsewhere).unwrap(), "keep me");
    sb.assert_no_leftovers();
}

#[test]
fn post_install_extension_id_failure_keeps_installed_binary_and_exits_nonzero() {
    let sb = Sandbox::new();
    let v1 = sb.good_binary("v1");

    // `good_binary` passes `--version` and `mcp` smoke checks, then returns 1 on `install-host`.
    let out = sb.run(&[
        "--binary",
        v1.to_str().unwrap(),
        "--extension-id",
        "abcdefghijklmnopabcdefghijklmnop",
    ]);

    assert_failure_mentions(&out, "install-host failed");
    assert_eq!(fs::read(sb.dest()).unwrap(), fs::read(&v1).unwrap());
    sb.assert_no_leftovers();
}

// --- audit regressions: install.sh --------------------------------------------

#[test]
fn native_manifest_path_only_uses_absolute_xdg_config_home_on_linux() {
    let sb = Sandbox::new();
    let lib = sb.root.join("install-lib.sh");
    fs::write(
        &lib,
        fs::read_to_string(script())
            .unwrap()
            .lines()
            .filter(|l| *l != r#"main "$@""#)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();
    let probe = "source \"$1\"; uname() { echo Linux; }; native_manifest_path";
    for (xdg, expected) in [
        (
            "relative/config",
            sb.home()
                .join(".config/google-chrome/NativeMessagingHosts/com.dst.chrome_controller.json"),
        ),
        (
            "",
            sb.home()
                .join(".config/google-chrome/NativeMessagingHosts/com.dst.chrome_controller.json"),
        ),
        (
            "/custom/xdg/",
            PathBuf::from(
                "/custom/xdg/google-chrome/NativeMessagingHosts/com.dst.chrome_controller.json",
            ),
        ),
    ] {
        let out = Command::new("/bin/bash")
            .args(["-c", probe, "_", lib.to_str().unwrap()])
            .env("HOME", sb.home())
            .env("XDG_CONFIG_HOME", xdg)
            .output()
            .unwrap();
        assert_success(&out);
        assert_eq!(
            stdout(&out).trim(),
            expected.to_str().unwrap(),
            "XDG_CONFIG_HOME={xdg:?}"
        );
    }
}

#[test]
fn ensure_dir_rejects_special_mode_bits_and_reports_stat_failure() {
    let sb = Sandbox::new();
    let built = sb.good_binary("v1");

    for special_mode in [0o1700u32, 0o2700u32] {
        let dir = sb.root.join(format!("special-{special_mode:o}"));
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(special_mode)).unwrap();
        let actual = fs::metadata(&dir).unwrap().permissions().mode() & 0o7777;
        assert_eq!(actual, special_mode, "filesystem dropped special bit");

        let out = sb.run(&[
            "--prefix",
            dir.to_str().unwrap(),
            "--binary",
            built.to_str().unwrap(),
        ]);

        assert_failure_mentions(&out, "special");
    }

    // `stat` failure must be captured before `read` rather than reporting bad ownership.
    let existing = sb.root.join("existing-dir");
    fs::create_dir(&existing).unwrap();
    fs::set_permissions(&existing, fs::Permissions::from_mode(0o700)).unwrap();
    let fake_bin = sb.root.join("fake-bin");
    fs::create_dir(&fake_bin).unwrap();
    let stat_stub = fake_bin.join("stat");
    fs::write(&stat_stub, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&stat_stub, fs::Permissions::from_mode(0o755)).unwrap();
    let path_env = format!("{}:{}", fake_bin.display(), std::env::var("PATH").unwrap());

    let out = sb.run_with_env(
        &[
            "--prefix",
            existing.to_str().unwrap(),
            "--binary",
            built.to_str().unwrap(),
        ],
        &[("PATH", &path_env)],
    );

    assert_failure_mentions(&out, "cannot inspect directory permissions");
}

#[test]
fn cleanup_kills_lock_helper_descendants_before_closing_fd_9() {
    let sb = Sandbox::new();
    let helper_pid_file = sb.root.join("helper.pid");
    let child_pid_file = sb.root.join("helper-child.pid");
    let grandchild_pid_file = sb.root.join("helper-grandchild.pid");
    let lock_state = sb.root.join("lock.state");
    fs::write(&lock_state, "").unwrap();
    let lib = sb.root.join("install-lib.sh");
    fs::write(
        &lib,
        fs::read_to_string(script())
            .unwrap()
            .lines()
            .filter(|l| *l != r#"main "$@""#)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();
    let probe = format!(
        "source \"$1\"\n\
         LOCK_STATE='{lock_state}'\n\
         fifo=\"$LOCK_STATE.fifo\"\n\
         mkfifo -m 600 \"$fifo\"\n\
         /bin/sh -c 'echo $$ > \"{helper}\"; /bin/sh -c \"echo \\$\\$ > \\\"{child}\\\"; sleep 30 & echo \\$! > \\\"{gc}\\\"; wait\" & cat >/dev/null' <\"$fifo\" &\n\
         LOCK_HELPER_PID=$!\n\
         exec 9>\"$fifo\"\n\
         while [ ! -s '{gc}' ]; do sleep 0.05; done\n\
         cleanup\n",
        lock_state = lock_state.display(),
        helper = helper_pid_file.display(),
        child = child_pid_file.display(),
        gc = grandchild_pid_file.display(),
    );

    let out = Command::new("/bin/bash")
        .args(["-c", &probe, "_", lib.to_str().unwrap()])
        .output()
        .unwrap();

    assert_success(&out);
    let helper = read_pid(&helper_pid_file);
    let child = read_pid(&child_pid_file);
    let grandchild = read_pid(&grandchild_pid_file);
    let result = (!alive(helper), !alive(child), !alive(grandchild));
    // Ensure we never leak sleepers if the regression fails.
    for pid in [helper, child, grandchild] {
        if alive(pid) {
            let _ = Command::new("kill")
                .args(["-KILL", &pid.to_string()])
                .status();
        }
    }
    assert_eq!(
        result,
        (true, true, true),
        "expected helper, child, and grandchild to be dead after cleanup()"
    );
}

#[test]
fn warn_stale_configs_reports_cursor_agents_and_paths_with_spaces() {
    let sb = Sandbox::new();
    let spaced_home = sb.root.join("home with spaces");
    let cursor = spaced_home.join(".cursor");
    fs::create_dir_all(&cursor).unwrap();
    fs::write(
        cursor.join("mcp.json"),
        format!("{{\"command\":\"/src/{BIN}/target/release/{BIN}\"}}"),
    )
    .unwrap();
    let fake_repo = sb.root.join("repo with spaces");
    fs::create_dir_all(fake_repo.join(".agents")).unwrap();
    fs::write(
        fake_repo.join(".agents/mcp_config.json"),
        format!("{{\"command\":\"/src/{BIN}/dist/mcp.js\"}}"),
    )
    .unwrap();
    let dest = spaced_home.join(".chrome-controller/bin").join(BIN);
    let lib = sb.root.join("install-lib.sh");
    fs::write(
        &lib,
        fs::read_to_string(script())
            .unwrap()
            .lines()
            .filter(|l| *l != r#"main "$@""#)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();

    let probe = "source \"$1\"; warn_stale_configs \"$2\" \"$3\"";
    let out = Command::new("/bin/bash")
        .args([
            "-c",
            probe,
            "_",
            lib.to_str().unwrap(),
            dest.to_str().unwrap(),
            fake_repo.to_str().unwrap(),
        ])
        .env("HOME", &spaced_home)
        .env_remove("CLAUDE_CONFIG_DIR")
        .output()
        .unwrap();

    assert_success(&out);
    let text = stdout(&out);
    assert!(
        text.contains("still reference target/ or dist/mcp.js"),
        "{text}"
    );
    assert!(text.contains(".cursor/mcp.json"), "{text}");
    assert!(text.contains(".agents/mcp_config.json"), "{text}");
}

#[test]
fn warn_running_ignores_wrapper_argv_and_ppid_but_reports_real_execution() {
    let sb = Sandbox::new();
    assert_success(&sb.install(&sb.good_binary("v1")));
    let dest = sb.dest();
    let lib = sb.root.join("install-lib.sh");
    fs::write(
        &lib,
        fs::read_to_string(script())
            .unwrap()
            .lines()
            .filter(|l| *l != r#"main "$@""#)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();

    // A wrapper command carrying `dest` in its argv (not executing `dest`) must not match.
    let mut wrapper = Command::new("/bin/sh")
        .args(["-c", "sleep 30", "_", dest.to_str().unwrap()])
        .spawn()
        .unwrap();
    let probe = "source \"$1\"; warn_running \"$2\"";
    let out_wrapper = Command::new("/bin/bash")
        .args([
            "-c",
            probe,
            "_",
            lib.to_str().unwrap(),
            dest.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    wrapper.kill().unwrap();
    wrapper.wait().unwrap();
    assert_success(&out_wrapper);
    assert!(
        !stdout(&out_wrapper).contains(&wrapper.id().to_string()),
        "wrapper argv falsely matched: {}",
        stdout(&out_wrapper)
    );

    // Executing `dest` directly still gets reported.
    let mut direct = Command::new(&dest).arg("native-host").spawn().unwrap();
    let out_direct = Command::new("/bin/bash")
        .args([
            "-c",
            probe,
            "_",
            lib.to_str().unwrap(),
            dest.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    direct.kill().unwrap();
    direct.wait().unwrap();
    assert_success(&out_direct);
    assert!(
        stdout(&out_direct).contains(&direct.id().to_string()),
        "direct execution not reported: {}",
        stdout(&out_direct)
    );

    // A parent script executing `dest` (as $PPID) must be excluded.
    let ppid_driver = sb.write_executable(
        "ppid-driver",
        "#!/bin/bash\n\
         /bin/bash -c 'source \"$1\"; warn_running \"$2\"' _ \"$1\" \"$2\"\n",
    );
    let out_ppid = Command::new("/bin/bash")
        .args([
            ppid_driver.to_str().unwrap(),
            lib.to_str().unwrap(),
            dest.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_success(&out_ppid);
    assert!(
        !stdout(&out_ppid).contains("until restarted"),
        "parent wrapper falsely matched: {}",
        stdout(&out_ppid)
    );
}

// --- companion scripts --------------------------------------------------------

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn copy_scripts_sandbox(sb: &Sandbox, names: &[&str]) -> PathBuf {
    let fake_repo = sb.root.join("repo");
    fs::create_dir_all(fake_repo.join("scripts")).unwrap();
    for name in names {
        let src = repo_root().join("scripts").join(name);
        let dst = fake_repo.join("scripts").join(name);
        fs::copy(&src, &dst).unwrap();
        let perms = fs::metadata(&src).unwrap().permissions();
        fs::set_permissions(&dst, perms).unwrap();
    }
    fake_repo
}

#[test]
fn binary_path_skips_directories_and_non_executable_files() {
    let sb = Sandbox::new();
    let fake_repo = copy_scripts_sandbox(&sb, &["binary-path.js"]);
    let release_bin = fake_repo.join("target/release").join(BIN);
    fs::create_dir_all(&release_bin).unwrap(); // directory, not a file
    let installed_bin = sb.dest();
    fs::create_dir_all(installed_bin.parent().unwrap()).unwrap();
    fs::write(&installed_bin, "not executable").unwrap();
    fs::set_permissions(&installed_bin, fs::Permissions::from_mode(0o644)).unwrap();
    let debug_bin = fake_repo.join("target/debug").join(BIN);
    fs::create_dir_all(debug_bin.parent().unwrap()).unwrap();
    fs::write(&debug_bin, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&debug_bin, fs::Permissions::from_mode(0o755)).unwrap();

    let module_url = format!(
        "file://{}",
        fake_repo.join("scripts/binary-path.js").display()
    );
    let out = Command::new("node")
        .args([
            "--input-type=module",
            "-e",
            &format!("import {{ resolveChromeControllerBinary }} from '{module_url}'; console.log(resolveChromeControllerBinary());"),
        ])
        .env("HOME", sb.home())
        .env_remove("CHROME_CONTROLLER_BIN")
        .output()
        .unwrap();

    assert_success(&out);
    assert_eq!(stdout(&out).trim(), debug_bin.to_str().unwrap());
}

#[test]
fn native_host_launcher_rejects_directories_and_handles_unset_home_and_symlinks() {
    let sb = Sandbox::new();
    let fake_repo = copy_scripts_sandbox(&sb, &["native-host-launcher.sh"]);
    fs::create_dir_all(fake_repo.join("target/release").join(BIN)).unwrap(); // directory trap
    let debug_bin = fake_repo.join("target/debug").join(BIN);
    fs::create_dir_all(debug_bin.parent().unwrap()).unwrap();
    fs::write(&debug_bin, "#!/bin/sh\necho \"PATH=$PATH\"\n").unwrap();
    fs::set_permissions(&debug_bin, fs::Permissions::from_mode(0o755)).unwrap();

    let symlink_dir = sb.root.join("linked-scripts");
    symlink(fake_repo.join("scripts"), &symlink_dir).unwrap();
    let out = Command::new(symlink_dir.join("native-host-launcher.sh"))
        .env_remove("HOME")
        .env_remove("CHROME_CONTROLLER_BIN")
        .output()
        .unwrap();

    assert_success(&out);
    let text = stdout(&out);
    assert!(
        !text.contains(":/.cargo/bin:"),
        "empty HOME leaked /.cargo/bin into PATH: {text}"
    );

    let bad_dir = sb.root.join("not-a-bin");
    fs::create_dir(&bad_dir).unwrap();
    let bad_out = Command::new(fake_repo.join("scripts/native-host-launcher.sh"))
        .env("CHROME_CONTROLLER_BIN", &bad_dir)
        .output()
        .unwrap();
    assert_failure_mentions(&bad_out, "not an executable file");
}

#[test]
fn install_native_host_checks_lstat_and_warns_when_release_is_newer() {
    let sb = Sandbox::new();
    let fake_repo = copy_scripts_sandbox(&sb, &["binary-path.js", "install-native-host.js"]);
    let release_bin = fake_repo.join("target/release").join(BIN);
    fs::create_dir_all(release_bin.parent().unwrap()).unwrap();
    fs::write(&release_bin, "#!/bin/sh\necho \"ARGS:$*\"\n").unwrap();
    fs::set_permissions(&release_bin, fs::Permissions::from_mode(0o755)).unwrap();

    // Symlinked installedBin must NOT count as installed binary (falls back to --launcher).
    let target = sb.good_binary("sym-target");
    fs::create_dir_all(sb.bin_dir()).unwrap();
    symlink(&target, sb.dest()).unwrap();
    let out_sym = Command::new("node")
        .arg(fake_repo.join("scripts/install-native-host.js"))
        .arg("abcdefghijklmnopabcdefghijklmnop")
        .env("HOME", sb.home())
        .env_remove("CHROME_CONTROLLER_BIN")
        .output()
        .unwrap();
    assert_success(&out_sym);
    assert!(
        stdout(&out_sym)
            .lines()
            .any(|line| line.starts_with("ARGS:") && line.contains("--launcher")),
        "symlinked installedBin must fall back to --launcher: {}",
        stdout(&out_sym)
    );

    // Replace symlink with older regular executable -> must warn release is newer.
    fs::remove_file(sb.dest()).unwrap();
    fs::write(sb.dest(), "#!/bin/sh\necho old\n").unwrap();
    fs::set_permissions(sb.dest(), fs::Permissions::from_mode(0o755)).unwrap();
    sleep(Duration::from_millis(20));
    fs::write(&release_bin, "#!/bin/sh\necho \"ARGS:$*\"\n").unwrap();
    fs::set_permissions(&release_bin, fs::Permissions::from_mode(0o755)).unwrap();
    let out_stale = Command::new("node")
        .arg(fake_repo.join("scripts/install-native-host.js"))
        .arg("abcdefghijklmnopabcdefghijklmnop")
        .env("HOME", sb.home())
        .env_remove("CHROME_CONTROLLER_BIN")
        .output()
        .unwrap();
    assert_success(&out_stale);
    assert!(
        stderr(&out_stale).contains("newer than"),
        "expected staleness warning on stderr:\n{}",
        stderr(&out_stale)
    );
}

#[test]
fn start_js_handles_spawn_errors_early_exit_kills_both_ports_and_checks_release_bin() {
    let sb = Sandbox::new();
    let fake_repo = copy_scripts_sandbox(&sb, &["binary-path.js", "start.js"]);
    fs::write(fake_repo.join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
    fs::create_dir_all(fake_repo.join("rust")).unwrap();
    fs::write(fake_repo.join("rust/main.rs"), "fn main(){}\n").unwrap();
    let release_bin = fake_repo.join("target/release").join(BIN);
    fs::create_dir_all(release_bin.parent().unwrap()).unwrap();
    sleep(Duration::from_millis(20));
    // Binary that exits 0 immediately without starting /health.
    fs::write(&release_bin, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&release_bin, fs::Permissions::from_mode(0o755)).unwrap();

    let lsof_log = sb.root.join("lsof.log");
    let npm_log = sb.root.join("npm.log");
    let fake_bin = sb.root.join("fake-bin");
    fs::create_dir(&fake_bin).unwrap();
    let lsof_stub = fake_bin.join("lsof");
    fs::write(
        &lsof_stub,
        format!(
            "#!/bin/sh\necho \"$@\" >> '{}'\nexit 1\n",
            lsof_log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&lsof_stub, fs::Permissions::from_mode(0o755)).unwrap();
    let npm_stub = fake_bin.join("npm");
    fs::write(
        &npm_stub,
        format!(
            "#!/bin/sh\necho \"$@\" >> '{}'\nexit 1\n",
            npm_log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&npm_stub, fs::Permissions::from_mode(0o755)).unwrap();
    let path_env = format!("{}:{}", fake_bin.display(), std::env::var("PATH").unwrap());

    let started = Instant::now();
    let out = Command::new("node")
        .arg(fake_repo.join("scripts/start.js"))
        .args(["--no-rebuild"])
        .env("HOME", sb.home())
        .env("HTTP_PORT", "18898")
        .env("WS_PORT", "18899")
        .env("PATH", &path_env)
        .env_remove("CHROME_CONTROLLER_BIN")
        .output()
        .unwrap();

    assert_failure_mentions(&out, "exited before becoming healthy");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "start.js should fail immediately instead of polling for 10s"
    );
    let lsof_args = fs::read_to_string(&lsof_log).unwrap_or_default();
    assert!(
        lsof_args.contains("-nP -tiTCP:18898 -sTCP:LISTEN"),
        "{lsof_args}"
    );
    assert!(
        lsof_args.contains("-nP -tiTCP:18899 -sTCP:LISTEN"),
        "{lsof_args}"
    );
    assert!(
        !stdout(&out).contains("Signaled"),
        "must not log Signaled when 0 PIDs were signaled: {}",
        stdout(&out)
    );

    // Spawn error (missing binary) must fail immediately rather than crashing unhandled.
    let missing_out = Command::new("node")
        .arg(fake_repo.join("scripts/start.js"))
        .args(["--no-rebuild"])
        .env("HOME", sb.home())
        .env("HTTP_PORT", "18898")
        .env("WS_PORT", "18899")
        .env("PATH", &path_env)
        .env("CHROME_CONTROLLER_BIN", sb.root.join("no-such-bin"))
        .output()
        .unwrap();
    assert_failure_mentions(&missing_out, "Failed to start");

    // When target/release/chrome-controller is absent, needsRebuild() must trigger
    // `npm run build` even if a newer installed copy exists in HOME.
    fs::remove_file(&release_bin).unwrap();
    fs::create_dir_all(sb.bin_dir()).unwrap();
    fs::write(sb.dest(), "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(sb.dest(), fs::Permissions::from_mode(0o755)).unwrap();
    let _rebuild_out = Command::new("node")
        .arg(fake_repo.join("scripts/start.js"))
        .env("HOME", sb.home())
        .env("HTTP_PORT", "18898")
        .env("WS_PORT", "18899")
        .env("PATH", &path_env)
        .env_remove("CHROME_CONTROLLER_BIN")
        .output()
        .unwrap();
    assert!(
        fs::read_to_string(&npm_log)
            .unwrap_or_default()
            .contains("run build"),
        "expected start.js to trigger npm run build when target/release binary is missing"
    );
}

#[test]
fn package_extension_excludes_svg_and_ds_store_and_requires_manifest_version() {
    let sb = Sandbox::new();
    let fake_repo = copy_scripts_sandbox(&sb, &["package-extension.js"]);
    let ext_dir = fake_repo.join("Chrome Extension");
    fs::create_dir_all(&ext_dir).unwrap();
    fs::write(
        ext_dir.join("manifest.json"),
        r#"{"name":"ext","version":"1.4.0","author":"dst.works@gmail.com"}"#,
    )
    .unwrap();
    fs::write(ext_dir.join("background.js"), "// ok\n").unwrap();
    fs::write(ext_dir.join("icon128.svg"), "<svg/>").unwrap();
    fs::write(ext_dir.join(".DS_Store"), "junk").unwrap();

    let out = Command::new("node")
        .arg(fake_repo.join("scripts/package-extension.js"))
        .output()
        .unwrap();
    assert_success(&out);
    let zip_path = fake_repo.join("dist/chrome-extension-v1.4.0.zip");
    assert!(zip_path.exists());
    let listing = Command::new("unzip")
        .args(["-Z1", zip_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert_success(&listing);
    let entries = stdout(&listing);
    assert!(entries.contains("manifest.json"), "{entries}");
    assert!(entries.contains("background.js"), "{entries}");
    assert!(!entries.contains(".svg"), "SVG leaked into zip: {entries}");
    assert!(
        !entries.contains(".DS_Store"),
        ".DS_Store leaked into zip: {entries}"
    );

    // Missing version must fail instead of falling back to '1.1.0'.
    fs::write(ext_dir.join("manifest.json"), r#"{"name":"ext"}"#).unwrap();
    let bad = Command::new("node")
        .arg(fake_repo.join("scripts/package-extension.js"))
        .output()
        .unwrap();
    assert_failure_mentions(&bad, "version");
    assert!(!fake_repo.join("dist/chrome-extension-v1.1.0.zip").exists());
}
