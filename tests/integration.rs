mod common;

use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;

const TEA_LENS_BIN: &str = env!("CARGO_BIN_EXE_tea-lens");

struct TestEnv {
    home: TempDir,
    lsp_override: Option<(&'static str, String)>,
}

impl TestEnv {
    fn new(lsp_override: Option<(&'static str, String)>) -> Self {
        Self {
            home: tempfile::tempdir().expect("create temp TEA_LENS_HOME"),
            lsp_override,
        }
    }

    fn run(&self, cwd: &Path, args: &[&str]) -> Output {
        let mut cmd = Command::new(TEA_LENS_BIN);
        cmd.current_dir(cwd)
            .args(args)
            .env("TEA_LENS_HOME", self.home.path())
            .env_remove("TEA_LENS_GO_LSP")
            .env_remove("TEA_LENS_TS_LSP")
            .env_remove("TEA_LENS_RUST_LSP")
            .env_remove("TEA_LENS_PYTHON_LSP")
            .env_remove("TEA_LENS_JAVA_LSP")
            .env_remove("TEA_LENS_CPP_LSP")
            .env_remove("TEA_LENS_C_LSP");
        if let Some((k, v)) = &self.lsp_override {
            cmd.env(k, v);
        }
        cmd.output().expect("spawn tea-lens")
    }

    fn run_json(&self, cwd: &Path, args: &[&str]) -> (i32, Value) {
        let mut full = args.to_vec();
        full.push("--json");
        let out = self.run(cwd, &full);
        let code = out.status.code().unwrap_or(-1);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let raw = if !stdout.trim().is_empty() {
            stdout.as_ref()
        } else {
            stderr.as_ref()
        };
        let parsed: Value = serde_json::from_str(raw).unwrap_or_else(|e| {
            panic!("Invalid JSON (exit {code}): {e}\nSTDOUT:\n{stdout}\nSTDERR:\n{stderr}")
        });
        (code, parsed)
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = Command::new(TEA_LENS_BIN)
            .args(["daemon", "stop"])
            .env("TEA_LENS_HOME", self.home.path())
            .output();
    }
}

fn mock_lsp_cmd(extra_flags: &str) -> String {
    let exe = std::env::current_exe().expect("current test exe");
    if extra_flags.is_empty() {
        format!("{} --mock-lsp", exe.display())
    } else {
        format!("{} --mock-lsp {extra_flags}", exe.display())
    }
}

fn init_rust_fixture() -> TempDir {
    let dir = tempfile::tempdir().expect("create fixture dir");
    fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::create_dir_all(dir.path().join("tests")).unwrap();
    fs::write(
        dir.path().join("src/lib.rs"),
        "pub mod impl_worker;\npub mod caller;\n\npub fn compute_score(x: u32) -> u32 {\n    x + 1\n}\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("src/impl_worker.rs"),
        "use crate::compute_score;\npub fn run_impl() -> u32 { compute_score(10) }\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("src/caller.rs"),
        "use crate::compute_score;\npub fn call_site() -> u32 { compute_score(20) }\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("tests/basic_test.rs"),
        "#[test]\nfn it_works() { assert_eq!(fixture::compute_score(1), 2); }\n",
    )
    .unwrap();
    dir
}

fn test_outline_and_doctor_no_daemon_spawn() {
    let fixture = init_rust_fixture();
    let env = TestEnv::new(None);

    let (code, outline) = env.run_json(fixture.path(), &["outline", "src/lib.rs", "--exported"]);
    assert_eq!(code, 0);
    assert_eq!(outline["command"], "outline");
    assert_eq!(outline["confidence"], "exact");
    assert_eq!(outline["backend"], "tree-sitter");
    let items = outline["data"]["files"][0]["items"].as_array().unwrap();
    assert!(items.iter().any(|i| i["name"] == "compute_score"));

    // Verify outline did NOT start the daemon.
    let (doc_code, doctor) = env.run_json(fixture.path(), &["doctor"]);
    assert_eq!(doc_code, 0);
    assert_eq!(doctor["data"]["daemon_running"], false);
}

fn test_inspect_and_impact_completeness_and_retry() {
    let fixture = init_rust_fixture();

    // 1. Exact mode with ContentModified (-32801) once-retry.
    let env_exact = TestEnv::new(Some(("TEA_LENS_RUST_LSP", mock_lsp_cmd("--retry-once"))));
    let (code, inspect) =
        env_exact.run_json(fixture.path(), &["inspect", "src/lib.rs::compute_score"]);
    assert_eq!(code, 0, "inspect failed: {inspect}");
    assert_eq!(inspect["confidence"], "exact");
    assert!(
        inspect["data"]["signature"]
            .as_str()
            .unwrap()
            .contains("compute_score")
    );
    assert!(
        inspect["data"]["snippet"]
            .as_str()
            .unwrap()
            .contains("compute_score")
    );
    assert!(inspect["data"]["reference_count"].as_u64().unwrap() >= 3);

    let (imp_code, impact) =
        env_exact.run_json(fixture.path(), &["impact", "src/lib.rs::compute_score"]);
    assert_eq!(imp_code, 0, "impact failed: {impact}");
    assert_eq!(impact["confidence"], "exact");
    let impls = impact["data"]["implementations"]["total"].as_u64().unwrap();
    let callers = impact["data"]["callers"]["total"].as_u64().unwrap();
    let tests_cnt = impact["data"]["tests"]["total"].as_u64().unwrap();
    let imports_cnt = impact["data"]["imports"]["total"].as_u64().unwrap();
    let refs_cnt = impact["data"]["references"]["total"].as_u64().unwrap();
    assert!(impls >= 1);
    assert!(callers >= 1);
    assert!(tests_cnt >= 1);
    assert!(
        imports_cnt >= 1,
        "use crate::compute_score should be classified as imports: {impact}"
    );
    assert_eq!(
        impact["data"]["total_hits"].as_u64().unwrap(),
        impls + callers + tests_cnt + imports_cnt + refs_cnt,
        "total_hits must equal sum of all impact groups: {impact}"
    );

    // 2. Incomplete index omitting caller.rs -> completeness cross-check MUST downgrade to `partial`!
    let env_partial = TestEnv::new(Some((
        "TEA_LENS_RUST_LSP",
        mock_lsp_cmd("--omit-file=caller.rs"),
    )));
    let (p_code, p_impact) =
        env_partial.run_json(fixture.path(), &["impact", "src/lib.rs::compute_score"]);
    assert_eq!(p_code, 0);
    assert_eq!(p_impact["confidence"], "partial");
    assert!(
        p_impact["data"]["completeness"]["uncovered_count"]
            .as_u64()
            .unwrap()
            >= 1
    );
    let samples = p_impact["data"]["completeness"]["samples"]
        .as_array()
        .unwrap();
    assert!(
        samples
            .iter()
            .any(|s| s.as_str().unwrap().contains("caller.rs")),
        "expected caller.rs in uncovered samples: {samples:?}"
    );
}

fn test_check_delta_line_shift_pull_and_deferred_push() {
    let fixture = init_rust_fixture();
    let target = fixture.path().join("src/caller.rs");

    // 1. Pull mode: baseline -> line shift (0 delta!) -> introduce error (exit 2) -> fix error (resolved).
    let env_pull = TestEnv::new(Some(("TEA_LENS_RUST_LSP", mock_lsp_cmd("--mode=pull"))));
    fs::write(
        &target,
        "pub fn alpha() {\n    let a = 1; // DIAG:E0308:preexisting type mismatch\n}\n",
    )
    .unwrap();
    let (c1, r1) = env_pull.run_json(fixture.path(), &["check", "src/caller.rs", "--delta"]);
    assert_eq!(c1, 0);
    assert_eq!(r1["confidence"], "exact");
    assert_eq!(r1["data"]["error_count"], 1);
    assert_eq!(r1["data"]["introduced"].as_array().unwrap().len(), 1);

    // Shift lines down by inserting 4 comment lines above `alpha()` without fixing or adding errors.
    fs::write(
        &target,
        "// line 1\n// line 2\n// line 3\n// line 4\npub fn alpha() {\n    let a = 1; // DIAG:E0308:preexisting type mismatch\n}\n",
    )
    .unwrap();
    let (c2, r2) = env_pull.run_json(fixture.path(), &["check", "src/caller.rs", "--delta"]);
    assert_eq!(c2, 0);
    assert_eq!(
        r2["data"]["introduced"].as_array().unwrap().len(),
        0,
        "line shift must not cause false introduced: {r2}"
    );
    assert_eq!(
        r2["data"]["resolved"].as_array().unwrap().len(),
        0,
        "line shift must not cause false resolved: {r2}"
    );
    assert_eq!(r2["data"]["error_count"], 1);

    // Introduce a brand-new error and pass --fail-on-error (expect exit code 2).
    fs::write(
        &target,
        "// line 1\n// line 2\n// line 3\n// line 4\npub fn alpha() {\n    let a = 1; // DIAG:E0308:preexisting type mismatch\n    let b = 2; // DIAG:E0425:unknown value b\n}\n",
    )
    .unwrap();
    let (c3, r3) = env_pull.run_json(
        fixture.path(),
        &["check", "src/caller.rs", "--delta", "--fail-on-error"],
    );
    assert_eq!(c3, 2, "fail-on-error must return exit code 2");
    assert_eq!(r3["data"]["error_count"], 2);
    let intro = r3["data"]["introduced"].as_array().unwrap();
    assert_eq!(intro.len(), 1);
    assert!(
        intro[0]["message"]
            .as_str()
            .unwrap()
            .contains("unknown value b")
    );

    // Resolve the introduced error.
    fs::write(
        &target,
        "// line 1\n// line 2\n// line 3\n// line 4\npub fn alpha() {\n    let a = 1; // DIAG:E0308:preexisting type mismatch\n}\n",
    )
    .unwrap();
    let (c4, r4) = env_pull.run_json(fixture.path(), &["check", "src/caller.rs", "--delta"]);
    assert_eq!(c4, 0);
    assert_eq!(r4["data"]["introduced"].as_array().unwrap().len(), 0);
    let resolved = r4["data"]["resolved"].as_array().unwrap();
    assert_eq!(resolved.len(), 1);
    assert!(
        resolved[0]["message"]
            .as_str()
            .unwrap()
            .contains("unknown value b")
    );

    // 2. Push mode with delay > --wait-ms -> deferred: true -> still-pending re-check stays deferred -> next call delivers error.
    let env_push = TestEnv::new(Some((
        "TEA_LENS_RUST_LSP",
        mock_lsp_cmd("--mode=push --delay-ms=700"),
    )));
    fs::write(&target, "pub fn clean_fn() {}\n").unwrap();
    let (p0, r_p0) = env_push.run_json(
        fixture.path(),
        &["check", "src/caller.rs", "--delta", "--wait-ms", "1500"],
    );
    assert_eq!(p0, 0);
    assert_eq!(r_p0["data"]["deferred"], false);
    assert_eq!(r_p0["data"]["error_count"], 0);

    // Edit file to add error, then query with short --wait-ms 150 -> must NOT block, returns deferred: true.
    fs::write(
        &target,
        "pub fn clean_fn() {\n    let bad = 1; // DIAG:E0999:delayed boom\n}\n",
    )
    .unwrap();
    let (p1, r_p1) = env_push.run_json(
        fixture.path(),
        &["check", "src/caller.rs", "--delta", "--wait-ms", "150"],
    );
    assert_eq!(p1, 0);
    assert_eq!(
        r_p1["data"]["deferred"], true,
        "expected deferred=true: {r_p1}"
    );
    assert_eq!(r_p1["confidence"], "warming");

    // Re-check immediately BEFORE the 700ms push arrives (file unchanged on disk):
    // MUST STILL report deferred=true instead of falsely serving stale v1 cache as `exact`!
    let (p1b, r_p1b) = env_push.run_json(
        fixture.path(),
        &["check", "src/caller.rs", "--delta", "--wait-ms", "120"],
    );
    assert_eq!(p1b, 0);
    assert_eq!(
        r_p1b["data"]["deferred"], true,
        "still-pending v2 must NOT falsely return stale v1 as exact: {r_p1b}"
    );
    assert_eq!(r_p1b["confidence"], "warming");

    // Wait for background push notification to land in daemon, then next check delivers `introduced`.
    std::thread::sleep(Duration::from_millis(800));
    let (p2, r_p2) = env_push.run_json(
        fixture.path(),
        &["check", "src/caller.rs", "--delta", "--wait-ms", "1000"],
    );
    assert_eq!(p2, 0);
    assert_eq!(r_p2["data"]["deferred"], false);
    assert_eq!(r_p2["data"]["error_count"], 1);
    let delayed_intro = r_p2["data"]["introduced"].as_array().unwrap();
    assert_eq!(
        delayed_intro.len(),
        1,
        "deferred error must appear in introduced on next check: {r_p2}"
    );
    assert!(
        delayed_intro[0]["message"]
            .as_str()
            .unwrap()
            .contains("delayed boom")
    );

    // 3. Same-size immediate edit (identical byte length within same mtime tick) MUST be detected!
    fs::write(
        &target,
        "pub fn clean_fn() {\n    let bad = 2; // DIAG:E0888:samelen edit\n}\n",
    )
    .unwrap();
    let (p3, r_p3) = env_push.run_json(
        fixture.path(),
        &["check", "src/caller.rs", "--delta", "--wait-ms", "1500"],
    );
    assert_eq!(p3, 0);
    assert_eq!(r_p3["data"]["deferred"], false);
    assert!(
        r_p3["data"]["introduced"][0]["message"]
            .as_str()
            .unwrap_or("")
            .contains("samelen edit"),
        "same-size fast edit must trigger didChange: {r_p3}"
    );

    // 4. Pull-mode timeout returns deferred=true promptly without falling through to a second wait.
    let env_slow_pull = TestEnv::new(Some((
        "TEA_LENS_RUST_LSP",
        mock_lsp_cmd("--mode=pull --delay-ms=700"),
    )));
    let t_pull = Instant::now();
    let (cp, rp) = env_slow_pull.run_json(
        fixture.path(),
        &["check", "src/caller.rs", "--delta", "--wait-ms", "200"],
    );
    assert_eq!(cp, 0);
    assert_eq!(
        rp["data"]["deferred"], true,
        "slow pull must return deferred: {rp}"
    );
    assert_eq!(rp["confidence"], "warming");
    assert!(
        t_pull.elapsed() < Duration::from_secs(3),
        "slow pull should not stall indefinitely"
    );
}

fn test_rename_dry_run_safety_gates_utf16_and_confinement() {
    let fixture = init_rust_fixture();
    // Put CJK + surrogate-pair emoji BEFORE the symbol on the same line to verify UTF-16 byte offsets!
    fs::write(
        fixture.path().join("src/caller.rs"),
        "use crate::compute_score;\npub fn call_site() -> u32 { let _ = \"中🚀\"; compute_score(20) }\n",
    )
    .unwrap();

    // 1. Default dry-run previews edits without touching disk.
    let env_exact = TestEnv::new(Some(("TEA_LENS_RUST_LSP", mock_lsp_cmd(""))));
    let (c_dry, dry) = env_exact.run_json(
        fixture.path(),
        &["rename", "src/lib.rs::compute_score", "calc_total"],
    );
    assert_eq!(c_dry, 0, "dry-run failed: {dry}");
    assert_eq!(dry["data"]["applied"], false);
    assert_eq!(dry["confidence"], "exact");
    assert!(dry["data"]["total_edits"].as_u64().unwrap() >= 4);
    assert!(
        fs::read_to_string(fixture.path().join("src/lib.rs"))
            .unwrap()
            .contains("compute_score"),
        "dry-run must NOT modify disk"
    );

    // 2. Partial index refuses --apply with exit code 4 unless --force is passed.
    let env_partial = TestEnv::new(Some((
        "TEA_LENS_RUST_LSP",
        mock_lsp_cmd("--omit-file=caller.rs"),
    )));
    let (c_refuse, refuse) = env_partial.run_json(
        fixture.path(),
        &[
            "rename",
            "src/lib.rs::compute_score",
            "calc_total",
            "--apply",
        ],
    );
    assert_eq!(
        c_refuse, 4,
        "partial rename --apply must refuse with exit 4: {refuse}"
    );
    assert_eq!(refuse["error"]["category"], "refused");
    assert!(
        fs::read_to_string(fixture.path().join("src/lib.rs"))
            .unwrap()
            .contains("compute_score"),
        "refused apply must NOT modify disk"
    );

    // 2b. Partial index with --apply --force overrides safety gate on a separate copy.
    let force_fixture = init_rust_fixture();
    let (c_force, forced) = env_partial.run_json(
        force_fixture.path(),
        &[
            "rename",
            "src/lib.rs::compute_score",
            "calc_total",
            "--apply",
            "--force",
        ],
    );
    assert_eq!(c_force, 0, "forced partial rename should succeed: {forced}");
    assert_eq!(forced["data"]["applied"], true);
    assert_eq!(forced["confidence"], "partial");
    assert!(
        fs::read_to_string(force_fixture.path().join("src/lib.rs"))
            .unwrap()
            .contains("calc_total")
    );

    // 3. Malicious out-of-workspace WorkspaceEdit refuses with exit code 4 and mutates ZERO files.
    let outside = tempfile::tempdir().unwrap();
    let outside_file = outside.path().join("secret.rs");
    fs::write(&outside_file, "secret\n").unwrap();
    let env_escape = TestEnv::new(Some((
        "TEA_LENS_RUST_LSP",
        mock_lsp_cmd(&format!("--escape-rename={}", outside_file.display())),
    )));
    let (c_esc, esc) = env_escape.run_json(
        fixture.path(),
        &[
            "rename",
            "src/lib.rs::compute_score",
            "calc_total",
            "--apply",
        ],
    );
    assert_eq!(
        c_esc, 4,
        "out-of-workspace edit must refuse with exit 4: {esc}"
    );
    assert_eq!(fs::read_to_string(&outside_file).unwrap(), "secret\n");
    assert!(
        fs::read_to_string(fixture.path().join("src/lib.rs"))
            .unwrap()
            .contains("compute_score")
    );

    // 4. Symlink target AND symlinked ancestor directory inside workspace must be refused by rename --apply.
    #[cfg(unix)]
    {
        let link_path = fixture.path().join("src/sym_link.rs");
        let target_outside = outside.path().join("linked.rs");
        fs::write(&target_outside, "pub fn use_it() { compute_score(1); }\n").unwrap();
        std::os::unix::fs::symlink(&target_outside, &link_path).unwrap();
        let (c_sym, sym_res) = env_exact.run_json(
            fixture.path(),
            &[
                "rename",
                "src/lib.rs::compute_score",
                "calc_total",
                "--apply",
            ],
        );
        assert_eq!(c_sym, 4, "symlink edit must refuse with exit 4: {sym_res}");
        assert_eq!(
            fs::read_to_string(&target_outside).unwrap(),
            "pub fn use_it() { compute_score(1); }\n"
        );
        let _ = fs::remove_file(&link_path);

        // Symlinked directory inside workspace (`src/linked_dir/nested.rs`) returned explicitly by LSP.
        let real_dir = fixture.path().join("src/real_sub");
        fs::create_dir_all(&real_dir).unwrap();
        fs::write(
            real_dir.join("nested.rs"),
            "pub fn nested() { compute_score(1); }\n",
        )
        .unwrap();
        let link_dir = fixture.path().join("src/linked_dir");
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
        let through_symlink = link_dir.join("nested.rs");
        let env_dir_sym = TestEnv::new(Some((
            "TEA_LENS_RUST_LSP",
            mock_lsp_cmd(&format!("--escape-rename={}", through_symlink.display())),
        )));
        let (c_dir_sym, dir_sym_res) = env_dir_sym.run_json(
            fixture.path(),
            &[
                "rename",
                "src/lib.rs::compute_score",
                "calc_total",
                "--apply",
            ],
        );
        assert_eq!(
            c_dir_sym, 4,
            "symlinked ancestor directory edit must refuse with exit 4: {dir_sym_res}"
        );
        let _ = fs::remove_file(&link_dir);
        let _ = fs::remove_dir_all(&real_dir);
    }

    // 4b. Out-of-bounds LSP edit and `documentChanges` resource operation must be rejected cleanly.
    let env_oob = TestEnv::new(Some(("TEA_LENS_RUST_LSP", mock_lsp_cmd("--oob-rename"))));
    let (c_oob, oob_res) = env_oob.run_json(
        fixture.path(),
        &[
            "rename",
            "src/lib.rs::compute_score",
            "calc_total",
            "--apply",
        ],
    );
    assert_ne!(c_oob, 0, "out-of-bounds edit must fail: {oob_res}");
    assert!(
        fs::read_to_string(fixture.path().join("src/lib.rs"))
            .unwrap()
            .contains("compute_score")
    );

    let env_resop = TestEnv::new(Some((
        "TEA_LENS_RUST_LSP",
        mock_lsp_cmd("--resource-op-rename"),
    )));
    let (c_resop, resop_res) = env_resop.run_json(
        fixture.path(),
        &[
            "rename",
            "src/lib.rs::compute_score",
            "calc_total",
            "--apply",
        ],
    );
    assert_eq!(
        c_resop, 4,
        "documentChanges resource op must refuse with exit 4: {resop_res}"
    );

    // 5. Exact --apply succeeds with exact UTF-16 emoji preservation!
    let (c_ok, ok) = env_exact.run_json(
        fixture.path(),
        &[
            "rename",
            "src/lib.rs::compute_score",
            "calc_total",
            "--apply",
        ],
    );
    assert_eq!(c_ok, 0, "exact rename --apply failed: {ok}");
    assert_eq!(ok["data"]["applied"], true);
    let updated_caller = fs::read_to_string(fixture.path().join("src/caller.rs")).unwrap();
    assert_eq!(
        updated_caller,
        "use crate::calc_total;\npub fn call_site() -> u32 { let _ = \"中🚀\"; calc_total(20) }\n"
    );
}

fn test_worktree_isolation_and_daemon_lifecycle() {
    let ws_a = init_rust_fixture();
    let ws_b = init_rust_fixture();
    fs::write(
        ws_a.path().join("src/caller.rs"),
        "pub fn a() { let x = 1; // DIAG:E0001:error only in A\n}\n",
    )
    .unwrap();
    fs::write(ws_b.path().join("src/caller.rs"), "pub fn b() {}\n").unwrap();

    let env = TestEnv::new(Some(("TEA_LENS_RUST_LSP", mock_lsp_cmd("--mode=pull"))));
    let (ca, ra) = env.run_json(ws_a.path(), &["check", "src/caller.rs", "--delta"]);
    let (cb, rb) = env.run_json(ws_b.path(), &["check", "src/caller.rs", "--delta"]);
    assert_eq!(ca, 0);
    assert_eq!(cb, 0);
    assert_eq!(ra["data"]["error_count"], 1);
    assert_eq!(rb["data"]["error_count"], 0);

    let (cs, status) = env.run_json(ws_a.path(), &["daemon", "status"]);
    assert_eq!(cs, 0);
    assert_eq!(status["data"]["running"], true);
    assert_eq!(status["data"]["workers"].as_array().unwrap().len(), 2);

    let (cr, reload) = env.run_json(ws_a.path(), &["daemon", "reload", "--all"]);
    assert_eq!(cr, 0);
    assert_eq!(reload["data"]["reloaded_workers"], 2);

    let (cstop, stopped) = env.run_json(ws_a.path(), &["daemon", "stop"]);
    assert_eq!(cstop, 0);
    assert_eq!(stopped["data"]["stopped"], true);

    // Immediate post-stop L3 command must autostart cleanly without `ipc_eof`!
    let (c_after, after) = env.run_json(ws_a.path(), &["inspect", "compute_score"]);
    assert_eq!(
        c_after, 0,
        "immediate post-stop command + bare symbol must succeed: {after}"
    );
    assert_eq!(after["data"]["symbol"], "compute_score");

    // Regression test for P1-1: active slow-shutdown LSP worker during `daemon stop` MUST NOT
    // block an immediate follow-up L3 command from spawning a replacement daemon.
    let env_slow = TestEnv::new(Some((
        "TEA_LENS_RUST_LSP",
        mock_lsp_cmd("--mode=pull --slow-shutdown-ms=600"),
    )));
    let (c_warm, _) = env_slow.run_json(ws_a.path(), &["inspect", "src/lib.rs::compute_score"]);
    assert_eq!(c_warm, 0);
    let (c_stop_slow, _) = env_slow.run_json(ws_a.path(), &["daemon", "stop"]);
    assert_eq!(c_stop_slow, 0);
    let (c_immed, immed) =
        env_slow.run_json(ws_a.path(), &["inspect", "src/lib.rs::compute_score"]);
    assert_eq!(
        c_immed, 0,
        "immediate post-stop command while old LSP shuts down must succeed: {immed}"
    );
}

fn test_workspace_compiler_check() {
    let fixture = init_rust_fixture();
    let env = TestEnv::new(None);

    let (c1, r1) = env.run_json(fixture.path(), &["check", "--workspace", "--fail-on-error"]);
    assert_eq!(c1, 0, "expected valid workspace check to pass: {r1}");
    assert_eq!(r1["data"]["mode"], "workspace");
    assert_eq!(r1["data"]["compiler_sections"][0]["ok"], true);

    // Introduce a real Rust compiler type error.
    fs::write(
        fixture.path().join("src/caller.rs"),
        "pub fn broken() -> u32 { \"not a u32\" }\n",
    )
    .unwrap();
    let (c2, r2) = env.run_json(fixture.path(), &["check", "--workspace", "--fail-on-error"]);
    assert_eq!(c2, 2, "expected failing workspace check to exit 2: {r2}");
    assert_eq!(r2["data"]["compiler_sections"][0]["ok"], false);
    assert!(r2["data"]["error_count"].as_u64().unwrap() >= 1);
}

fn test_dependents_disambiguation_and_textual_fallback() {
    let fixture = init_rust_fixture();
    fs::write(
        fixture.path().join("src/dup.rs"),
        "pub struct A;\nimpl A { pub fn handle(&self) {} }\npub struct B;\nimpl B { pub fn handle(&self) {} }\n",
    )
    .unwrap();

    // 1. Ambiguous symbol returns exit code 1 with structured candidates list.
    let env = TestEnv::new(Some(("TEA_LENS_RUST_LSP", mock_lsp_cmd("--mode=pull"))));
    let (c_amb, amb) = env.run_json(fixture.path(), &["inspect", "src/dup.rs::handle"]);
    assert_eq!(c_amb, 1, "ambiguous symbol must exit 1: {amb}");
    assert_eq!(amb["error"]["category"], "ambiguous_symbol");
    assert_eq!(amb["error"]["candidates"].as_array().unwrap().len(), 2);

    // Disambiguated with container succeeds.
    let (c_ok, ok) = env.run_json(fixture.path(), &["inspect", "src/dup.rs::B.handle"]);
    assert_eq!(c_ok, 0, "container-qualified symbol must succeed: {ok}");
    assert_eq!(ok["data"]["resolved_at"]["line"], 4);

    // 2. `--dependents` pulls in local importers via L1 import graph.
    fs::write(
        fixture.path().join("src/caller.rs"),
        "use crate::impl_worker;\npub fn call_site() { let _ = impl_worker::run_impl(); // DIAG:E0002:dep err\n}\n",
    )
    .unwrap();
    let (c_dep, dep) = env.run_json(
        fixture.path(),
        &["check", "src/impl_worker.rs", "--dependents", "--delta"],
    );
    assert_eq!(c_dep, 0, "check --dependents failed: {dep}");
    let checked = dep["data"]["checked_files"].as_array().unwrap();
    assert!(
        checked.iter().any(|f| f.as_str() == Some("src/caller.rs")),
        "expected src/caller.rs in checked_files: {checked:?}"
    );
    assert_eq!(dep["data"]["error_count"], 1);

    // 3. Trait method addressing (`file::Trait.method`) and Clap `--json` usage exit code 1.
    fs::write(
        fixture.path().join("src/traits.rs"),
        "pub trait Greeter {\n    fn say_hi(&self) -> u32;\n}\n",
    )
    .unwrap();
    let (c_trait, tr) = env.run_json(
        fixture.path(),
        &["inspect", "src/traits.rs::Greeter.say_hi"],
    );
    assert_eq!(c_trait, 0, "trait method target must resolve: {tr}");
    assert_eq!(tr["data"]["resolved_at"]["line"], 2);

    let (c_bad_flag, bad_flag) = env.run_json(fixture.path(), &["--unknown-flag-xyz"]);
    assert_eq!(c_bad_flag, 1, "Clap usage error must exit 1: {bad_flag}");
    assert_eq!(bad_flag["error"]["category"], "usage");

    // 4. Graceful textual fallback when no LSP is available AND `--fail-on-error` exits 2 on missing backend.
    let ts_dir = tempfile::tempdir().unwrap();
    fs::write(ts_dir.path().join("package.json"), "{\"name\":\"demo\"}\n").unwrap();
    fs::write(
        ts_dir.path().join("app.ts"),
        "export function greetUser(name: string): string { return name; }\nconst x = greetUser('tea');\n",
    )
    .unwrap();
    let env_no_lsp = TestEnv::new(Some((
        "TEA_LENS_TS_LSP",
        "/nonexistent/tea-lens-missing-lsp".into(),
    )));
    let (c_fb, fb) = env_no_lsp.run_json(ts_dir.path(), &["impact", "app.ts::greetUser"]);
    assert_eq!(c_fb, 0, "textual fallback must still succeed: {fb}");
    assert_eq!(fb["confidence"], "textual");

    let (c_chk_miss, chk_miss) =
        env_no_lsp.run_json(ts_dir.path(), &["check", "app.ts", "--fail-on-error"]);
    assert_eq!(
        c_chk_miss, 2,
        "check --fail-on-error must exit 2 when LSP backend is missing: {chk_miss}"
    );
}

fn test_live_rust_analyzer_smoke() {
    let has_ra = Command::new("rust-analyzer")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !has_ra {
        println!("  [SKIP] live rust-analyzer test (rust-analyzer not found on PATH)");
        return;
    }

    let fixture = init_rust_fixture();
    let env = TestEnv::new(None);

    let (cw, _) = env.run_json(fixture.path(), &["daemon", "warm", "--language", "rust"]);
    assert_eq!(cw, 0);

    // Poll until rust-analyzer finishes indexing the tiny crate (up to 15s).
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut inspect = Value::Null;
    while Instant::now() < deadline {
        let (ci, val) = env.run_json(fixture.path(), &["inspect", "src/lib.rs::compute_score"]);
        assert_eq!(ci, 0);
        inspect = val;
        if inspect["confidence"] == "exact" && inspect["data"]["signature"].is_string() {
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    assert_eq!(inspect["backend"], "rust-analyzer");
    assert!(
        inspect["data"]["signature"]
            .as_str()
            .unwrap_or("")
            .contains("compute_score"),
        "live rust-analyzer hover missing signature: {inspect}"
    );

    let mut impact = Value::Null;
    while Instant::now() < deadline {
        let (cimp, val) = env.run_json(fixture.path(), &["impact", "src/lib.rs::compute_score"]);
        assert_eq!(cimp, 0);
        impact = val;
        if impact["confidence"] != "warming" {
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    assert_eq!(impact["backend"], "rust-analyzer");
    assert!(
        impact["data"]["total_hits"].as_u64().unwrap() >= 2,
        "expected real cross-file refs: {impact}"
    );

    let (cren, ren) = env.run_json(
        fixture.path(),
        &["rename", "src/lib.rs::compute_score", "calc_value"],
    );
    assert_eq!(cren, 0);
    assert_eq!(ren["data"]["applied"], false);
    assert!(
        ren["data"]["total_edits"].as_u64().unwrap() >= 3,
        "expected real rename edits: {ren}"
    );
}

fn test_v02_sessions_quiet_endpoint_forbid_and_plan_hash() {
    let fixture = init_rust_fixture();
    let env = TestEnv::new(Some(("TEA_LENS_RUST_LSP", mock_lsp_cmd(""))));

    // 1. `daemon endpoint` works read-only without starting the daemon.
    let (ep_code, ep) = env.run_json(fixture.path(), &["daemon", "endpoint"]);
    assert_eq!(ep_code, 0);
    assert_eq!(ep["command"], "daemon.endpoint");
    assert!(
        ep["data"]["endpoint"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "endpoint must be non-empty: {ep}"
    );
    let (_, st0) = env.run_json(fixture.path(), &["daemon", "status"]);
    assert_eq!(
        st0["data"]["running"], false,
        "endpoint must not spawn daemon"
    );

    // 2. `--format agent` works cleanly for `outline`.
    let out_agent = env.run(
        fixture.path(),
        &["outline", "src/lib.rs", "--format", "agent"],
    );
    assert_eq!(out_agent.status.code(), Some(0));
    let out_text = String::from_utf8_lossy(&out_agent.stdout);
    assert!(out_text.starts_with("tea-lens outline [exact · tree-sitter"));

    // 3. Session-isolated `--delta` baselines + `--quiet-when-clean` + `--reset-baseline`.
    let lib_path = fixture.path().join("src/lib.rs");
    fs::write(
        &lib_path,
        "pub fn compute_score(x: u32) -> u32 {\n    let broken = 1; // DIAG:E0308:type mismatch\n    x + 1\n}\n",
    )
    .unwrap();

    let (c1, d1) = env.run_json(
        fixture.path(),
        &["check", "src/lib.rs", "--delta", "--session", "sess-a"],
    );
    assert_eq!(c1, 0);
    assert_eq!(d1["data"]["session_id"], "sess-a");
    assert_eq!(d1["data"]["introduced"].as_array().unwrap().len(), 1);
    assert_eq!(d1["data"]["clean"], false);

    // Repeat on sess-a with --quiet-when-clean: introduced=0, clean=true, agent output is empty!
    let quiet_out = env.run(
        fixture.path(),
        &[
            "check",
            "src/lib.rs",
            "--delta",
            "--session",
            "sess-a",
            "--quiet-when-clean",
            "--format",
            "agent",
        ],
    );
    assert_eq!(quiet_out.status.code(), Some(0));
    assert!(
        quiet_out.stdout.is_empty(),
        "quiet-when-clean must emit empty stdout when no new diagnostics introduced, got: {}",
        String::from_utf8_lossy(&quiet_out.stdout)
    );

    // Independent session `sess-b` still sees the error as introduced once.
    let (c2, d2) = env.run_json(
        fixture.path(),
        &["check", "src/lib.rs", "--delta", "--session", "sess-b"],
    );
    assert_eq!(c2, 0);
    assert_eq!(d2["data"]["introduced"].as_array().unwrap().len(), 1);

    // Resetting `sess-a` clears only `sess-a`, leaving `sess-b` intact.
    let (rc, rr) = env.run_json(
        fixture.path(),
        &["check", "--reset-baseline", "--session", "sess-a"],
    );
    assert_eq!(rc, 0);
    assert_eq!(rr["data"]["session_id"], "sess-a");
    assert!(rr["data"]["cleared_entries"].as_u64().unwrap() >= 1);

    let (_, d_b_again) = env.run_json(
        fixture.path(),
        &["check", "src/lib.rs", "--delta", "--session", "sess-b"],
    );
    assert_eq!(d_b_again["data"]["introduced"].as_array().unwrap().len(), 0);
    let (_, d_a_again) = env.run_json(
        fixture.path(),
        &["check", "src/lib.rs", "--delta", "--session", "sess-a"],
    );
    assert_eq!(d_a_again["data"]["introduced"].as_array().unwrap().len(), 1);

    // 4. Rename `forbid_globs`, `plan_hash` mismatch refusal, and `mutated_files`.
    // Restore clean lib.rs first.
    fs::write(
        &lib_path,
        "pub mod impl_worker;\npub mod caller;\n\npub fn compute_score(x: u32) -> u32 {\n    x + 1\n}\n",
    )
    .unwrap();
    let (pc, preview) = env.run_json(
        fixture.path(),
        &[
            "rename",
            "src/lib.rs::compute_score",
            "calc_score",
            "--forbid-glob",
            "src/caller.rs",
        ],
    );
    assert_eq!(pc, 0);
    let plan_hash = preview["data"]["plan_hash"].as_str().unwrap().to_string();
    assert_eq!(plan_hash.len(), 64);
    assert_eq!(
        preview["data"]["blocked_paths"],
        serde_json::json!(["src/caller.rs"])
    );

    // `--apply` with forbidden glob MUST refuse even when `--force` is passed!
    let (fc, ferr) = env.run_json(
        fixture.path(),
        &[
            "rename",
            "src/lib.rs::compute_score",
            "calc_score",
            "--apply",
            "--force",
            "--forbid-glob",
            "src/caller.rs",
        ],
    );
    assert_eq!(fc, 4);
    assert_eq!(ferr["error"]["category"], "refused");

    // `--apply` with explicit empty `--plan-hash ""` MUST refuse fail-closed.
    let (ec, eerr) = env.run_json(
        fixture.path(),
        &[
            "rename",
            "src/lib.rs::compute_score",
            "calc_score",
            "--apply",
            "--plan-hash",
            "",
        ],
    );
    assert_eq!(ec, 4);
    assert_eq!(eerr["error"]["category"], "refused");

    // `--apply` with mismatched `--plan-hash` MUST refuse.
    let (mc, merr) = env.run_json(
        fixture.path(),
        &[
            "rename",
            "src/lib.rs::compute_score",
            "calc_score",
            "--apply",
            "--plan-hash",
            "0000000000000000000000000000000000000000000000000000000000000000",
        ],
    );
    assert_eq!(mc, 4);
    assert_eq!(merr["error"]["category"], "refused");

    // `--apply` with matching `--plan-hash` succeeds and reports `mutated_files`.
    let (ac, applied) = env.run_json(
        fixture.path(),
        &[
            "rename",
            "src/lib.rs::compute_score",
            "calc_score",
            "--apply",
            "--plan-hash",
            &plan_hash,
        ],
    );
    assert_eq!(ac, 0, "matching plan_hash apply failed: {applied}");
    assert_eq!(applied["data"]["applied"], true);
    let mutated = applied["data"]["mutated_files"].as_array().unwrap();
    assert!(mutated.iter().any(|v| v == "src/lib.rs"));
    assert!(mutated.iter().any(|v| v == "src/caller.rs"));
}

fn test_scoped_workspace_bins_isolation_and_revocation() {
    let make_ts_ws = || {
        let dir = tempfile::tempdir().expect("create ts workspace");
        fs::write(dir.path().join("tsconfig.json"), "{}\n").unwrap();
        fs::write(
            dir.path().join("app.ts"),
            "export function greetUser(name: string): string { return name; }\n",
        )
        .unwrap();
        let bin_dir = dir.path().join("node_modules").join(".bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let exe_name = if cfg!(windows) { "tsgo.exe" } else { "tsgo" };
        let dst = bin_dir.join(exe_name);
        fs::copy(std::env::current_exe().unwrap(), &dst).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&dst).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&dst, perms).unwrap();
        }
        dir
    };

    let trusted_ws = make_ts_ws();
    let untrusted_ws = make_ts_ws();
    let empty_path_dir = tempfile::tempdir().unwrap();
    let state_home = tempfile::tempdir().unwrap();

    let run_with_empty_path = |cwd: &Path, args: &[&str]| -> (i32, Value) {
        let out = Command::new(TEA_LENS_BIN)
            .current_dir(cwd)
            .args(args)
            .arg("--json")
            .env("TEA_LENS_HOME", state_home.path())
            .env("PATH", empty_path_dir.path())
            .env_remove("TEA_LENS_TS_LSP")
            .env_remove("TEA_LENS_ALLOW_WORKSPACE_BINS")
            .output()
            .expect("spawn tea-lens");
        let code = out.status.code().unwrap_or(-1);
        let raw = if !out.stdout.is_empty() {
            String::from_utf8_lossy(&out.stdout).into_owned()
        } else {
            String::from_utf8_lossy(&out.stderr).into_owned()
        };
        let val: Value = serde_json::from_str(&raw).unwrap_or_else(|e| {
            panic!("invalid JSON (exit {code}): {e}\n{raw}");
        });
        (code, val)
    };

    // 1. Doctor without `--allow-workspace-bins` does NOT see local node_modules/.bin/tsgo.
    let (dc0, d0) = run_with_empty_path(trusted_ws.path(), &["doctor"]);
    assert_eq!(dc0, 0);
    let ts_b0 = d0["data"]["backends"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["language"] == "typescript")
        .unwrap();
    assert_eq!(ts_b0["status"], "missing_lsp_fallback_l1");

    // 2. Doctor WITH `--allow-workspace-bins` resolves local node_modules/.bin/tsgo.
    let (dc1, d1) = run_with_empty_path(trusted_ws.path(), &["--allow-workspace-bins", "doctor"]);
    assert_eq!(dc1, 0);
    let ts_b1 = d1["data"]["backends"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["language"] == "typescript")
        .unwrap();
    assert_eq!(ts_b1["status"], "ready");

    // 3. Trusted workspace starts shared daemon and runs L3 inspect using its local tsgo.
    let (tc, t_res) = run_with_empty_path(
        trusted_ws.path(),
        &["--allow-workspace-bins", "inspect", "app.ts::greetUser"],
    );
    assert_eq!(tc, 0, "trusted inspect failed: {t_res}");
    assert_eq!(t_res["confidence"], "exact");
    assert_eq!(t_res["backend"], "tsgo");

    // 4. Untrusted workspace hitting the SAME warm daemon MUST NOT inherit workspace-bin permission.
    let (uc, u_res) = run_with_empty_path(untrusted_ws.path(), &["inspect", "app.ts::greetUser"]);
    assert_eq!(uc, 0, "untrusted inspect failed: {u_res}");
    assert_eq!(
        u_res["confidence"], "textual",
        "untrusted workspace must NOT execute node_modules/.bin/tsgo: {u_res}"
    );

    // 5. Trust revocation: re-querying trusted_ws WITHOUT `--allow-workspace-bins` evicts the
    // workspace-bin worker and degrades cleanly to L1 textual instead of reusing it.
    let (rc, r_res) = run_with_empty_path(trusted_ws.path(), &["inspect", "app.ts::greetUser"]);
    assert_eq!(rc, 0, "revoked inspect failed: {r_res}");
    assert_eq!(
        r_res["confidence"], "textual",
        "revoked workspace must evict workspace-bin worker: {r_res}"
    );

    let _ = Command::new(TEA_LENS_BIN)
        .args(["daemon", "stop"])
        .env("TEA_LENS_HOME", state_home.path())
        .output();

    // 6. Cold-start with one-shot TEA_LENS_ALLOW_WORKSPACE_BINS=1 must work for trusted_ws AND
    // must NOT leak workspace-bin trust into the autostarted shared daemon for untrusted_ws.
    let env_cold_out = Command::new(TEA_LENS_BIN)
        .current_dir(trusted_ws.path())
        .args(["inspect", "app.ts::greetUser", "--json"])
        .env("TEA_LENS_HOME", state_home.path())
        .env("PATH", empty_path_dir.path())
        .env("TEA_LENS_ALLOW_WORKSPACE_BINS", "1")
        .env_remove("TEA_LENS_TS_LSP")
        .output()
        .expect("spawn tea-lens cold env");
    assert_eq!(env_cold_out.status.code(), Some(0));
    let env_cold_val: Value =
        serde_json::from_slice(&env_cold_out.stdout).expect("parse cold env inspect");
    assert_eq!(env_cold_val["confidence"], "exact");
    assert_eq!(env_cold_val["backend"], "tsgo");

    let (uc2, u_res2) = run_with_empty_path(untrusted_ws.path(), &["inspect", "app.ts::greetUser"]);
    assert_eq!(uc2, 0);
    assert_eq!(
        u_res2["confidence"], "textual",
        "cold-started daemon must NOT inherit TEA_LENS_ALLOW_WORKSPACE_BINS across workspaces: {u_res2}"
    );

    let _ = Command::new(TEA_LENS_BIN)
        .args(["daemon", "stop"])
        .env("TEA_LENS_HOME", state_home.path())
        .output();
}

fn test_python_l1_l3_and_venv_trust_isolation() {
    let exe = std::env::current_exe().expect("current test exe");
    let state_home = tempfile::tempdir().expect("create shared state home");
    let empty_home = tempfile::tempdir().expect("create empty HOME");
    let empty_path_dir = tempfile::tempdir().expect("create empty PATH dir");

    let py_ws = tempfile::tempdir().expect("create python workspace");
    fs::write(
        py_ws.path().join("pyproject.toml"),
        "[project]\nname = \"pydemo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::create_dir_all(py_ws.path().join("app")).unwrap();
    fs::create_dir_all(py_ws.path().join("tests")).unwrap();
    fs::create_dir_all(py_ws.path().join("venv/lib")).unwrap();
    fs::create_dir_all(py_ws.path().join("__pycache__")).unwrap();

    fs::write(
        py_ws.path().join("app/__init__.py"),
        "from .auth import AuthService\n",
    )
    .unwrap();
    fs::write(
        py_ws.path().join("app/auth.py"),
        "MAX_TRIES = 3\n\nclass AuthService:\n    \"\"\"Verify bearer tokens.\"\"\"\n\n    @staticmethod\n    async def verify_token(token: str) -> bool:\n        \"\"\"Check token validity.\"\"\"\n        return bool(token)\n\n    def _internal(self) -> None:\n        pass\n",
    )
    .unwrap();
    fs::write(
        py_ws.path().join("app/caller.py"),
        "from .auth import AuthService\n\nasync def handle(tok: str) -> bool:\n    return await AuthService.verify_token(tok)\n",
    )
    .unwrap();
    fs::write(
        py_ws.path().join("tests/test_auth.py"),
        "from app.auth import AuthService\n\nasync def test_verify() -> None:\n    assert await AuthService.verify_token('ok')\n",
    )
    .unwrap();
    // Noise dirs that MUST be ignored by L1 crawls and completeness scans.
    fs::write(
        py_ws.path().join("venv/lib/noise.py"),
        "def verify_token(): pass\n",
    )
    .unwrap();
    fs::write(
        py_ws.path().join("__pycache__/noise.py"),
        "def verify_token(): pass\n",
    )
    .unwrap();

    let venv_bin_dir = if cfg!(windows) {
        py_ws.path().join(".venv").join("Scripts")
    } else {
        py_ws.path().join(".venv").join("bin")
    };
    fs::create_dir_all(&venv_bin_dir).unwrap();
    let bin_name = if cfg!(windows) {
        "basedpyright-langserver.exe"
    } else {
        "basedpyright-langserver"
    };
    fs::copy(&exe, venv_bin_dir.join(bin_name)).expect("copy mock basedpyright-langserver");

    let run_isolated = |args: &[&str]| -> (i32, Value) {
        let mut full = args.to_vec();
        full.push("--json");
        let out = Command::new(TEA_LENS_BIN)
            .current_dir(py_ws.path())
            .args(&full)
            .env("TEA_LENS_HOME", state_home.path())
            .env("HOME", empty_home.path())
            .env("USERPROFILE", empty_home.path())
            .env("PATH", empty_path_dir.path())
            .env_remove("TEA_LENS_PYTHON_LSP")
            .env_remove("TEA_LENS_ALLOW_WORKSPACE_BINS")
            .output()
            .expect("spawn tea-lens");
        let code = out.status.code().unwrap_or(-1);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let raw = if !stdout.trim().is_empty() {
            stdout.as_ref()
        } else {
            stderr.as_ref()
        };
        let val: Value = serde_json::from_str(raw).unwrap_or_else(|e| {
            panic!("Invalid JSON (exit {code}): {e}\nSTDOUT:\n{stdout}\nSTDERR:\n{stderr}")
        });
        (code, val)
    };

    // 1. L1 outline extracts Python symbols/docstrings and skips venv/ and __pycache__/.
    let (oc, outline) = run_isolated(&["outline", ".", "--exported"]);
    assert_eq!(oc, 0, "outline failed: {outline}");
    let files = outline["data"]["files"].as_array().unwrap();
    assert!(
        !files
            .iter()
            .any(|f| f["file"].as_str().unwrap_or("").contains("venv")
                || f["file"].as_str().unwrap_or("").contains("__pycache__")),
        "outline must ignore venv/ and __pycache__/: {outline}"
    );
    let auth_file = files
        .iter()
        .find(|f| f["file"] == "app/auth.py")
        .expect("app/auth.py in outline");
    assert_eq!(auth_file["language"], "python");
    let items = auth_file["items"].as_array().unwrap();
    assert!(
        items
            .iter()
            .any(|i| i["name"] == "AuthService" && i["kind"] == "class")
    );
    assert!(items.iter().any(|i| {
        i["name"] == "verify_token"
            && i["container"] == "AuthService"
            && i["doc"] == "Check token validity."
    }));
    assert!(
        !items.iter().any(|i| i["name"] == "_internal"),
        "--exported should exclude _internal"
    );

    // 2. Doctor without --allow-workspace-bins refuses .venv/bin and reports install_hint.
    let (dc0, d0) = run_isolated(&["doctor"]);
    assert_eq!(dc0, 0);
    assert!(
        d0["data"]["l1_tree_sitter"]
            .as_str()
            .unwrap_or("")
            .contains("python")
    );
    let py_b0 = d0["data"]["backends"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["language"] == "python")
        .expect("python backend in doctor");
    assert_eq!(py_b0["detected_in_workspace"], true);
    assert_eq!(py_b0["status"], "missing_lsp_fallback_l1");
    assert!(
        py_b0["install_hint"]
            .as_str()
            .unwrap_or("")
            .contains("basedpyright")
    );

    // 3. Doctor WITH --allow-workspace-bins resolves .venv/bin/basedpyright-langserver.
    let (dc1, d1) = run_isolated(&["--allow-workspace-bins", "doctor"]);
    assert_eq!(dc1, 0);
    let py_b1 = d1["data"]["backends"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["language"] == "python")
        .unwrap();
    assert_eq!(py_b1["status"], "ready");

    // 4. L3 inspect + impact (grouping test_auth.py into tests) using trusted .venv/bin LSP.
    let (ic, inspect) = run_isolated(&[
        "--allow-workspace-bins",
        "inspect",
        "app/auth.py::AuthService.verify_token",
    ]);
    assert_eq!(ic, 0, "python inspect failed: {inspect}");
    assert_eq!(inspect["language"], "python");
    assert_eq!(inspect["backend"], "basedpyright-langserver");
    assert_eq!(inspect["confidence"], "exact");

    let (imc, impact) = run_isolated(&[
        "--allow-workspace-bins",
        "impact",
        "app/auth.py::AuthService.verify_token",
    ]);
    assert_eq!(imc, 0, "python impact failed: {impact}");
    assert_eq!(impact["confidence"], "exact");
    assert!(
        impact["data"]["tests"]["total"].as_u64().unwrap_or(0) >= 1,
        "tests/test_auth.py should be grouped under tests: {impact}"
    );
    assert!(
        impact["data"]["callers"]["total"].as_u64().unwrap_or(0) >= 1,
        "app/caller.py should be grouped under callers: {impact}"
    );

    // 5. Trust revocation: re-querying WITHOUT --allow-workspace-bins evicts the .venv worker.
    let (rc, revoked) = run_isolated(&["inspect", "app/auth.py::AuthService.verify_token"]);
    assert_eq!(rc, 0, "revoked python inspect failed: {revoked}");
    assert_eq!(
        revoked["confidence"], "textual",
        "revoked python workspace must evict .venv worker: {revoked}"
    );

    let _ = Command::new(TEA_LENS_BIN)
        .args(["daemon", "stop"])
        .env("TEA_LENS_HOME", state_home.path())
        .output();
}

fn test_java_and_c_cpp_l1_l3_and_worker_sharing() {
    // 1. Java workspace: L1 outline, doctor, L3 inspect + impact test grouping.
    let java_ws = tempfile::tempdir().expect("create java workspace");
    fs::write(java_ws.path().join("pom.xml"), "<project></project>\n").unwrap();
    fs::create_dir_all(java_ws.path().join("src/main/java/com/acme")).unwrap();
    fs::create_dir_all(java_ws.path().join("src/test/java/com/acme")).unwrap();
    fs::write(
        java_ws
            .path()
            .join("src/main/java/com/acme/AuthService.java"),
        "package com.acme;\n\n/** Authenticates tokens. */\npublic class AuthService {\n    public boolean verifyToken(String tok) {\n        return tok != null;\n    }\n    private void internalAudit() {}\n}\n",
    )
    .unwrap();
    fs::write(
        java_ws.path().join("src/main/java/com/acme/Caller.java"),
        "package com.acme;\npublic class Caller {\n    public boolean run(AuthService s) { return s.verifyToken(\"ok\"); }\n}\n",
    )
    .unwrap();
    fs::write(
        java_ws
            .path()
            .join("src/test/java/com/acme/AuthServiceTest.java"),
        "package com.acme;\npublic class AuthServiceTest {\n    void t() { new AuthService().verifyToken(\"ok\"); }\n}\n",
    )
    .unwrap();

    let java_env = TestEnv::new(Some(("TEA_LENS_JAVA_LSP", mock_lsp_cmd("--mode=pull"))));
    let (joc, jout) = java_env.run_json(java_ws.path(), &["outline", "src/main", "--exported"]);
    assert_eq!(joc, 0, "java outline failed: {jout}");
    let auth_java = jout["data"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| {
            f["file"]
                .as_str()
                .unwrap_or("")
                .ends_with("AuthService.java")
        })
        .expect("AuthService.java in outline");
    assert_eq!(auth_java["language"], "java");
    let jitems = auth_java["items"].as_array().unwrap();
    assert!(jitems.iter().any(|i| i["name"] == "AuthService"));
    assert!(
        jitems
            .iter()
            .any(|i| i["name"] == "verifyToken" && i["container"] == "AuthService")
    );
    assert!(!jitems.iter().any(|i| i["name"] == "internalAudit"));

    let (jic, jimp) = java_env.run_json(
        java_ws.path(),
        &[
            "impact",
            "src/main/java/com/acme/AuthService.java::AuthService.verifyToken",
        ],
    );
    assert_eq!(jic, 0, "java impact failed: {jimp}");
    assert_eq!(jimp["language"], "java");
    assert_eq!(jimp["confidence"], "exact");
    assert!(jimp["data"]["callers"]["total"].as_u64().unwrap_or(0) >= 1);
    assert!(jimp["data"]["tests"]["total"].as_u64().unwrap_or(0) >= 1);

    // 2. Mixed C + C++ workspace: `.c` and `.cpp`/`.h` share ONE `cpp` worker.
    let cpp_ws = tempfile::tempdir().expect("create c/cpp workspace");
    fs::write(
        cpp_ws.path().join("CMakeLists.txt"),
        "cmake_minimum_required(VERSION 3.20)\nproject(demo)\n",
    )
    .unwrap();
    fs::create_dir_all(cpp_ws.path().join("include")).unwrap();
    fs::create_dir_all(cpp_ws.path().join("src")).unwrap();
    fs::create_dir_all(cpp_ws.path().join("tests")).unwrap();
    fs::write(
        cpp_ws.path().join("include/auth.h"),
        "#pragma once\nint verify_token(const char *tok);\n",
    )
    .unwrap();
    fs::write(
        cpp_ws.path().join("src/auth.c"),
        "#include \"auth.h\"\nstatic int helper(int n) { return n; }\nint verify_token(const char *tok) { return helper(tok != 0); }\n",
    )
    .unwrap();
    fs::write(
        cpp_ws.path().join("src/service.cpp"),
        "#include \"auth.h\"\nnamespace acme {\nclass Gate {\npublic:\n  bool allow(const char *t) { return verify_token(t) != 0; }\n};\n}\n",
    )
    .unwrap();
    fs::write(
        cpp_ws.path().join("tests/auth_test.cpp"),
        "#include \"auth.h\"\nint main() { return verify_token(\"ok\") ? 0 : 1; }\n",
    )
    .unwrap();

    let cpp_env = TestEnv::new(Some(("TEA_LENS_CPP_LSP", mock_lsp_cmd("--mode=pull"))));
    let (coc, cout) = cpp_env.run_json(cpp_ws.path(), &["outline", ".", "--exported"]);
    assert_eq!(coc, 0, "c/cpp outline failed: {cout}");
    let cfiles = cout["data"]["files"].as_array().unwrap();
    let c_file = cfiles
        .iter()
        .find(|f| f["file"] == "src/auth.c")
        .expect("src/auth.c in outline");
    assert_eq!(c_file["language"], "c");
    assert!(
        c_file["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["name"] == "verify_token")
    );
    let cpp_file = cfiles
        .iter()
        .find(|f| f["file"] == "src/service.cpp")
        .expect("src/service.cpp in outline");
    assert_eq!(cpp_file["language"], "cpp");
    assert!(
        cpp_file["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["name"] == "allow" && i["container"] == "acme.Gate")
    );

    let (cic, cimp) = cpp_env.run_json(cpp_ws.path(), &["impact", "src/auth.c::verify_token"]);
    assert_eq!(cic, 0, "c impact failed: {cimp}");
    assert_eq!(cimp["confidence"], "exact");
    assert!(cimp["data"]["callers"]["total"].as_u64().unwrap_or(0) >= 1);
    assert!(cimp["data"]["tests"]["total"].as_u64().unwrap_or(0) >= 1);

    // Querying a .cpp file in the same workspace reuses the single shared `cpp` worker.
    let (c2c, c2res) = cpp_env.run_json(
        cpp_ws.path(),
        &["inspect", "src/service.cpp::acme.Gate.allow"],
    );
    assert_eq!(c2c, 0, "cpp inspect failed: {c2res}");
    let (sc, status) = cpp_env.run_json(cpp_ws.path(), &["daemon", "status"]);
    assert_eq!(sc, 0);
    let workers = status["data"]["workers"].as_array().unwrap();
    assert_eq!(
        workers.len(),
        1,
        "C and C++ files in the same workspace must share one clangd worker: {status}"
    );
    assert_eq!(workers[0]["language"], "cpp");
}

fn test_live_clangd_smoke() {
    let has_clangd = Command::new("clangd")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !has_clangd {
        println!("  [SKIP] live clangd test (clangd not found on PATH)");
        return;
    }

    let ws = tempfile::tempdir().expect("create live clangd workspace");
    fs::write(ws.path().join("compile_flags.txt"), "-std=c++17\n").unwrap();
    fs::write(
        ws.path().join("math.hpp"),
        "#pragma once\nint add_numbers(int a, int b);\n",
    )
    .unwrap();
    fs::write(
        ws.path().join("math.cpp"),
        "#include \"math.hpp\"\nint add_numbers(int a, int b) { return a + b; }\nint caller() { return add_numbers(2, 3); }\n",
    )
    .unwrap();

    let env = TestEnv::new(None);
    let (dc, doc) = env.run_json(ws.path(), &["doctor"]);
    assert_eq!(dc, 0);
    let cpp_b = doc["data"]["backends"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["language"] == "cpp")
        .expect("cpp backend in doctor");
    assert_eq!(cpp_b["detected_in_workspace"], true);
    assert_eq!(cpp_b["status"], "ready");

    let (ic, insp) = env.run_json(ws.path(), &["inspect", "math.cpp::add_numbers"]);
    assert_eq!(ic, 0, "live clangd inspect failed: {insp}");
    assert_eq!(insp["backend"], "clangd");
    assert_eq!(insp["data"]["symbol"], "add_numbers");
    assert!(
        insp["data"]["definition"]["file"]
            .as_str()
            .is_some_and(|f| f.ends_with("math.cpp") || f.ends_with("math.hpp")),
        "live clangd should resolve definition: {insp}"
    );

    let (cc, chk) = env.run_json(ws.path(), &["check", "math.cpp", "--wait-ms", "4000"]);
    assert_eq!(cc, 0, "live clangd check failed: {chk}");
    assert_eq!(chk["backend"], "clangd");
}

fn test_impact_reference_classification_and_inline_rust_tests() {
    let dir = tempfile::tempdir().expect("create classification fixture");
    fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"classify_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::create_dir_all(dir.path().join("src/commands")).unwrap();
    fs::write(
        dir.path().join("src/output.rs"),
        r#"pub fn truncate_human(text: &str) -> String {
    text.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_truncation() {
        let a = truncate_human("hello");
        assert_eq!(truncate_human(&a), "hello");
    }
}
"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("src/commands/prompt.rs"),
        r#"use crate::output::truncate_human;

pub fn run(text: &str) {
    println!("{}", truncate_human(text));
    let _fn_ref: fn(&str) -> String = truncate_human;
}
"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("src/commands/tool.rs"),
        r#"use crate::output::truncate_human;

pub fn list(a: &str, b: &str) {
    println!("🚀 {}", truncate_human(a));
    println!("{}", truncate_human(b));
}
"#,
    )
    .unwrap();

    // 1. L3 (mock LSP) classification + strict conservation.
    let env = TestEnv::new(Some(("TEA_LENS_RUST_LSP", mock_lsp_cmd("--mode=pull"))));
    let (code, imp) = env.run_json(dir.path(), &["impact", "src/output.rs::truncate_human"]);
    assert_eq!(code, 0, "impact failed: {imp}");
    assert_eq!(imp["confidence"], "exact");
    assert_eq!(imp["data"]["callers"]["total"], 3, "callers: {imp}");
    assert_eq!(imp["data"]["tests"]["total"], 2, "inline cfg(test): {imp}");
    assert_eq!(imp["data"]["imports"]["total"], 2, "use imports: {imp}");
    assert_eq!(imp["data"]["references"]["total"], 1, "fn value ref: {imp}");
    assert_eq!(imp["data"]["total_hits"], 8, "conservation: {imp}");

    // 2. --format agent surfaces all groups cleanly.
    let agent_out = env.run(
        dir.path(),
        &[
            "impact",
            "src/output.rs::truncate_human",
            "--format",
            "agent",
        ],
    );
    assert_eq!(agent_out.status.code(), Some(0));
    let agent_txt = String::from_utf8_lossy(&agent_out.stdout);
    assert!(
        agent_txt.contains("total=8 impls=0 callers=3 tests=2 imports=2 refs=1"),
        "agent header mismatch:\n{agent_txt}"
    );
    assert!(
        agent_txt.contains("imports (2):"),
        "missing imports block:\n{agent_txt}"
    );
    assert!(
        agent_txt.contains("refs (1):"),
        "missing refs block:\n{agent_txt}"
    );

    // 3. L1 textual fallback (no LSP installed) also classifies accurately via Tree-sitter.
    let env_l1 = TestEnv::new(Some(("TEA_LENS_RUST_LSP", "/nonexistent/fake-lsp".into())));
    let (l1_code, l1_imp) =
        env_l1.run_json(dir.path(), &["impact", "src/output.rs::truncate_human"]);
    assert_eq!(l1_code, 0, "textual impact failed: {l1_imp}");
    assert_eq!(l1_imp["confidence"], "textual");
    assert_eq!(
        l1_imp["data"]["callers"]["total"], 3,
        "l1 callers: {l1_imp}"
    );
    assert_eq!(l1_imp["data"]["tests"]["total"], 2, "l1 tests: {l1_imp}");
    assert_eq!(
        l1_imp["data"]["imports"]["total"], 2,
        "l1 imports: {l1_imp}"
    );
    assert_eq!(
        l1_imp["data"]["references"]["total"], 1,
        "l1 refs: {l1_imp}"
    );
    assert_eq!(l1_imp["data"]["total_hits"], 8);
}

fn test_extended_languages_l1_l3_and_doctor() {
    struct Case {
        lang: &'static str,
        warm_arg: &'static str,
        env_key: &'static str,
        manifest: (&'static str, &'static str),
        src_file: (&'static str, &'static str),
        caller_file: (&'static str, &'static str),
        test_file: (&'static str, &'static str),
        target: &'static str,
        expected_symbol: &'static str,
    }

    let cases = [
        Case {
            lang: "kotlin",
            warm_arg: "kt",
            env_key: "TEA_LENS_KOTLIN_LSP",
            manifest: ("build.gradle.kts", "plugins {}\n"),
            src_file: (
                "src/main/kotlin/Auth.kt",
                "class AuthService {\n    fun verifyToken(t: String): Boolean = t.isNotEmpty()\n}\n",
            ),
            caller_file: (
                "src/main/kotlin/Caller.kt",
                "fun run(s: AuthService): Boolean = s.verifyToken(\"ok\")\n",
            ),
            test_file: (
                "src/test/kotlin/AuthTest.kt",
                "fun testVerify(s: AuthService): Boolean = s.verifyToken(\"t\")\n",
            ),
            target: "src/main/kotlin/Auth.kt::AuthService.verifyToken",
            expected_symbol: "verifyToken",
        },
        Case {
            lang: "scala",
            warm_arg: "scala",
            env_key: "TEA_LENS_SCALA_LSP",
            manifest: ("build.sbt", "name := \"demo\"\n"),
            src_file: (
                "src/main/scala/Auth.scala",
                "class AuthService {\n  def verifyToken(t: String): Boolean = t.nonEmpty\n}\n",
            ),
            caller_file: (
                "src/main/scala/Caller.scala",
                "object Caller { def run(s: AuthService) = s.verifyToken(\"ok\") }\n",
            ),
            test_file: (
                "src/test/scala/AuthSpec.scala",
                "object AuthSpec { def check(s: AuthService) = s.verifyToken(\"t\") }\n",
            ),
            target: "src/main/scala/Auth.scala::AuthService.verifyToken",
            expected_symbol: "verifyToken",
        },
        Case {
            lang: "swift",
            warm_arg: "swift",
            env_key: "TEA_LENS_SWIFT_LSP",
            manifest: ("Package.swift", "// swift-tools-version: 5.9\n"),
            src_file: (
                "Sources/Auth.swift",
                "public struct AuthService {\n    public func verifyToken(_ t: String) -> Bool { !t.isEmpty }\n}\n",
            ),
            caller_file: (
                "Sources/Caller.swift",
                "func run(_ s: AuthService) -> Bool { s.verifyToken(\"ok\") }\n",
            ),
            test_file: (
                "Tests/AuthTests.swift",
                "func testVerify(_ s: AuthService) -> Bool { s.verifyToken(\"t\") }\n",
            ),
            target: "Sources/Auth.swift::AuthService.verifyToken",
            expected_symbol: "verifyToken",
        },
        Case {
            lang: "php",
            warm_arg: "php",
            env_key: "TEA_LENS_PHP_LSP",
            manifest: ("composer.json", "{}\n"),
            src_file: (
                "src/Auth.php",
                "<?php\nclass AuthService {\n    public function verifyToken(string $t): bool { return $t !== ''; }\n}\n",
            ),
            caller_file: (
                "src/Caller.php",
                "<?php\nfunction run(AuthService $s): bool { return $s->verifyToken('ok'); }\n",
            ),
            test_file: (
                "tests/AuthTest.php",
                "<?php\nfunction check(AuthService $s): bool { return $s->verifyToken('t'); }\n",
            ),
            target: "src/Auth.php::AuthService.verifyToken",
            expected_symbol: "verifyToken",
        },
        Case {
            lang: "ruby",
            warm_arg: "rb",
            env_key: "TEA_LENS_RUBY_LSP",
            manifest: ("Gemfile", "source 'https://rubygems.org'\n"),
            src_file: (
                "lib/auth.rb",
                "class AuthService\n  def verify_token(t)\n    !t.empty?\n  end\nend\n",
            ),
            caller_file: ("lib/caller.rb", "def run(s)\n  s.verify_token('ok')\nend\n"),
            test_file: (
                "spec/auth_spec.rb",
                "def check(s)\n  s.verify_token('t')\nend\n",
            ),
            target: "lib/auth.rb::AuthService.verify_token",
            expected_symbol: "verify_token",
        },
        Case {
            lang: "csharp",
            warm_arg: "cs",
            env_key: "TEA_LENS_CSHARP_LSP",
            manifest: ("Demo.csproj", "<Project />\n"),
            src_file: (
                "src/Auth.cs",
                "public class AuthService {\n    public bool VerifyToken(string t) => t.Length > 0;\n}\n",
            ),
            caller_file: (
                "src/Caller.cs",
                "public class Caller { public bool Run(AuthService s) => s.VerifyToken(\"ok\"); }\n",
            ),
            test_file: (
                "tests/AuthTests.cs",
                "public class AuthTests { public bool Check(AuthService s) => s.VerifyToken(\"t\"); }\n",
            ),
            target: "src/Auth.cs::AuthService.VerifyToken",
            expected_symbol: "VerifyToken",
        },
        Case {
            lang: "lua",
            warm_arg: "lua",
            env_key: "TEA_LENS_LUA_LSP",
            manifest: (".luarc.json", "{}\n"),
            src_file: (
                "lua/auth.lua",
                "local M = {}\nfunction M.verify_token(t)\n  return #t > 0\nend\nreturn M\n",
            ),
            caller_file: (
                "lua/caller.lua",
                "local function run(m) return m.verify_token('ok') end\n",
            ),
            test_file: (
                "spec/auth_spec.lua",
                "local function check(m) return m.verify_token('t') end\n",
            ),
            target: "lua/auth.lua::M.verify_token",
            expected_symbol: "verify_token",
        },
    ];

    for c in &cases {
        let ws = tempfile::tempdir().expect("create lang workspace");
        for (rel, body) in [c.manifest, c.src_file, c.caller_file, c.test_file] {
            let full = ws.path().join(rel);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(full, body).unwrap();
        }
        let env = TestEnv::new(Some((c.env_key, mock_lsp_cmd("--mode=pull"))));

        // 1. Doctor detects the language and reports L3 backend ready via override.
        let (dc, doc) = env.run_json(ws.path(), &["doctor"]);
        assert_eq!(dc, 0, "{} doctor failed: {doc}", c.lang);
        let backend = doc["data"]["backends"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["language"] == c.lang)
            .unwrap_or_else(|| panic!("{} missing in doctor: {doc}", c.lang));
        assert_eq!(
            backend["detected_in_workspace"], true,
            "{} should be detected: {doc}",
            c.lang
        );
        assert_eq!(
            backend["status"], "ready",
            "{} doctor status: {doc}",
            c.lang
        );

        // 2. L1 outline discovers exported symbols cleanly without daemon.
        let (oc, out) = env.run_json(ws.path(), &["outline", c.src_file.0, "--exported"]);
        assert_eq!(oc, 0, "{} outline failed: {out}", c.lang);
        let items = out["data"]["files"][0]["items"].as_array().unwrap();
        assert!(
            items.iter().any(|i| i["name"] == c.expected_symbol),
            "{} outline missing {}: {out}",
            c.lang,
            c.expected_symbol
        );

        // 3. L3 inspect + impact group callers and tests with exact confidence.
        let (ic, insp) = env.run_json(ws.path(), &["inspect", c.target]);
        assert_eq!(ic, 0, "{} inspect failed: {insp}", c.lang);
        assert_eq!(insp["language"], c.lang);
        assert_eq!(insp["confidence"], "exact");

        let (mc, imp) = env.run_json(ws.path(), &["impact", c.target]);
        assert_eq!(mc, 0, "{} impact failed: {imp}", c.lang);
        assert_eq!(imp["language"], c.lang);
        assert_eq!(imp["confidence"], "exact", "{} impact: {imp}", c.lang);
        assert!(
            imp["data"]["callers"]["total"].as_u64().unwrap_or(0) >= 1,
            "{} callers missing: {imp}",
            c.lang
        );
        assert!(
            imp["data"]["tests"]["total"].as_u64().unwrap_or(0) >= 1,
            "{} tests missing: {imp}",
            c.lang
        );

        // 4. `daemon warm --language <alias>` accepts the language alias.
        let (wc, warm) = env.run_json(ws.path(), &["daemon", "warm", "--language", c.warm_arg]);
        assert_eq!(wc, 0, "{} warm failed: {warm}", c.lang);
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if let Some(stem) = Path::new(&args[0]).file_stem().and_then(|s| s.to_str()) {
        if stem.eq_ignore_ascii_case("tsgo") {
            if args.iter().any(|a| a == "--version") {
                println!("tsgo 0.0.1-mock");
                return;
            }
            if args.iter().any(|a| a == "--lsp") {
                common::mock_lsp::run_mock_lsp(&["--mode=pull".into()]);
                return;
            }
        }
        if stem.eq_ignore_ascii_case("basedpyright-langserver")
            && args.iter().any(|a| a == "--stdio")
        {
            common::mock_lsp::run_mock_lsp(&["--mode=pull".into()]);
            return;
        }
    }
    if args.iter().any(|a| a == "--mock-lsp") {
        common::mock_lsp::run_mock_lsp(&args[1..]);
        return;
    }

    let filter = args.get(1).map(String::as_str);
    let tests: &[(&str, fn())] = &[
        (
            "outline_and_doctor_no_daemon_spawn",
            test_outline_and_doctor_no_daemon_spawn,
        ),
        (
            "inspect_and_impact_completeness_and_retry",
            test_inspect_and_impact_completeness_and_retry,
        ),
        (
            "check_delta_line_shift_pull_and_deferred_push",
            test_check_delta_line_shift_pull_and_deferred_push,
        ),
        (
            "rename_dry_run_safety_gates_utf16_and_confinement",
            test_rename_dry_run_safety_gates_utf16_and_confinement,
        ),
        (
            "worktree_isolation_and_daemon_lifecycle",
            test_worktree_isolation_and_daemon_lifecycle,
        ),
        (
            "dependents_disambiguation_and_textual_fallback",
            test_dependents_disambiguation_and_textual_fallback,
        ),
        ("workspace_compiler_check", test_workspace_compiler_check),
        (
            "v02_sessions_quiet_endpoint_forbid_and_plan_hash",
            test_v02_sessions_quiet_endpoint_forbid_and_plan_hash,
        ),
        (
            "scoped_workspace_bins_isolation_and_revocation",
            test_scoped_workspace_bins_isolation_and_revocation,
        ),
        (
            "python_l1_l3_and_venv_trust_isolation",
            test_python_l1_l3_and_venv_trust_isolation,
        ),
        (
            "java_and_c_cpp_l1_l3_and_worker_sharing",
            test_java_and_c_cpp_l1_l3_and_worker_sharing,
        ),
        (
            "impact_reference_classification_and_inline_rust_tests",
            test_impact_reference_classification_and_inline_rust_tests,
        ),
        (
            "extended_languages_l1_l3_and_doctor",
            test_extended_languages_l1_l3_and_doctor,
        ),
        ("live_clangd_smoke", test_live_clangd_smoke),
        ("live_rust_analyzer_smoke", test_live_rust_analyzer_smoke),
    ];

    let mut passed = 0usize;
    for (name, func) in tests {
        if let Some(f) = filter
            && !name.contains(f)
        {
            continue;
        }
        let t0 = Instant::now();
        func();
        println!(
            "test integration::{name} ... ok ({}ms)",
            t0.elapsed().as_millis()
        );
        passed += 1;
    }
    println!("\nintegration suite passed: {passed} test(s)");
}
