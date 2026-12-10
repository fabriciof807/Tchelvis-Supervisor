use std::fs::{self, File, FileTimes};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use tchelvis::loops::build_cache::{
    acquire_cache_lease, cargo_registry_src_dirs, promote_from_overlay, BUILD_CACHE_MOUNT_POINT,
};
use tchelvis::loops::sandbox::{BuildCacheMount, BwrapSandbox};
use tempfile::TempDir;

fn find_cached_crate_version(home: &Path, crate_name: &str) -> Option<String> {
    let reg_src = home.join(".cargo/registry/src");
    let entries = fs::read_dir(&reg_src).ok()?;
    let prefix = format!("{crate_name}-");
    for index_dir in entries.flatten() {
        if !index_dir.file_type().is_ok_and(|ft| ft.is_dir()) {
            continue;
        }
        let Ok(crates) = fs::read_dir(index_dir.path()) else {
            continue;
        };
        for c in crates.flatten() {
            if let Some(name) = c.file_name().to_str() {
                if let Some(ver) = name.strip_prefix(&prefix) {
                    if ver.chars().next().is_some_and(|ch| ch.is_ascii_digit()) {
                        return Some(ver.to_string());
                    }
                }
            }
        }
    }
    None
}

fn copy_tree_preserving_mtime(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let sp = entry.path();
        let dp = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&sp)?;
        if meta.file_type().is_dir() {
            copy_tree_preserving_mtime(&sp, &dp)?;
        } else if meta.file_type().is_file() {
            fs::copy(&sp, &dp)?;
            let _ = fs::set_permissions(&dp, fs::Permissions::from_mode(meta.permissions().mode()));
            if let Ok(mtime) = meta.modified() {
                if let Ok(f) = File::options().write(true).open(&dp) {
                    let _ = f.set_times(FileTimes::new().set_modified(mtime));
                }
            }
        }
    }
    Ok(())
}

fn write_demo_project(dir: &Path, itoa_ver: &str, anyhow_ver: &str, msg: &str) {
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        format!(
            r#"[package]
name = "demo_cached_app"
version = "0.1.0"
edition = "2021"

[dependencies]
itoa = "={itoa_ver}"
anyhow = "={anyhow_ver}"
"#
        ),
    )
    .unwrap();
    fs::write(
        dir.join("src/main.rs"),
        format!(
            r#"fn main() -> anyhow::Result<()> {{
    let mut buf = itoa::Buffer::new();
    println!("{msg}: {{}}", buf.format(42u32));
    Ok(())
}}
"#
        ),
    )
    .unwrap();
}

fn current_rustc_version() -> String {
    let out = Command::new("rustc")
        .arg("--version")
        .output()
        .expect("rustc --version");
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn bwrap_available() -> bool {
    Command::new("bwrap")
        .args(["--ro-bind", "/", "/", "--dev", "/dev", "--", "/bin/true"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[test]
fn promoted_cache_reuses_real_cargo_registry_deps_across_different_workspaces_and_excludes_workspace_crate(
) {
    let home = PathBuf::from(std::env::var_os("HOME").expect("HOME"));
    let Some(itoa_ver) = find_cached_crate_version(&home, "itoa") else {
        eprintln!("skipping real cargo test: itoa not present in ~/.cargo/registry/src");
        return;
    };
    let Some(anyhow_ver) = find_cached_crate_version(&home, "anyhow") else {
        eprintln!("skipping real cargo test: anyhow not present in ~/.cargo/registry/src");
        return;
    };

    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    // Fixed target dir path (simulating the fixed `/tmp/tchelvis-target` overlay mount point).
    let fixed_target = tmp.path().canonicalize().unwrap().join("fixed-target");
    let ws1 = tmp.path().join("run-1/workspace");
    let ws2 = tmp.path().join("run-2/workspace");

    write_demo_project(&ws1, &itoa_ver, &anyhow_ver, "run1");
    let rustc_ver = current_rustc_version();

    // 1. Cold build in ws1 (offline, using local ~/.cargo/registry).
    let out1 = Command::new("cargo")
        .args(["build", "--offline"])
        .current_dir(&ws1)
        .env("CARGO_TARGET_DIR", &fixed_target)
        .env("CARGO_TERM_COLOR", "never")
        .output()
        .expect("cargo build ws1");
    let stderr1 = String::from_utf8_lossy(&out1.stderr);
    assert!(out1.status.success(), "ws1 build failed:\n{stderr1}");
    assert!(
        stderr1.contains("Compiling itoa"),
        "expected cold compile of itoa:\n{stderr1}"
    );
    assert!(
        stderr1.contains("Compiling anyhow"),
        "expected cold compile of anyhow:\n{stderr1}"
    );
    assert!(
        stderr1.contains("Compiling demo_cached_app"),
        "expected compile of workspace crate:\n{stderr1}"
    );

    // 2. Promote from ws1's target dir into the build cache.
    let reg_dirs = cargo_registry_src_dirs(&home, None);
    let report = promote_from_overlay(
        &state_dir,
        "demo-e2e",
        &fixed_target,
        &reg_dirs,
        std::slice::from_ref(&fixed_target),
        Some(&rustc_ver),
        1024 * 1024 * 1024,
        "warm",
    )
    .expect("promote");
    assert!(report.promoted, "expected promotion to succeed");
    assert!(
        report.copied_units >= 3,
        "expected at least itoa + anyhow build-script + anyhow run + anyhow lib, got {}",
        report.copied_units
    );

    // Verify workspace crate was NEVER promoted into the lower cache!
    let lease = acquire_cache_lease(&state_dir, "demo-e2e", Some(&rustc_ver)).unwrap();
    let lower = lease.lower_target.as_ref().expect("lower target");
    assert!(
        !lower.join("debug/build/demo_cached_app").exists(),
        "workspace crate must never be in lower cache"
    );
    assert!(
        !lower.join("debug/demo_cached_app").exists(),
        "workspace binary must never be in lower cache"
    );
    assert!(
        !lower.join("debug/incremental").exists(),
        "incremental dir must never be in lower cache"
    );

    // 3. Simulate Run 2: wipe fixed_target, seed it from lower cache (preserving mtimes),
    //    and build a DIFFERENT workspace path (`ws2`) with modified project source!
    fs::remove_dir_all(&fixed_target).unwrap();
    copy_tree_preserving_mtime(lower, &fixed_target).unwrap();

    write_demo_project(&ws2, &itoa_ver, &anyhow_ver, "run2-modified");
    // Copy Cargo.lock from ws1 so exact dependency resolution matches.
    fs::copy(ws1.join("Cargo.lock"), ws2.join("Cargo.lock")).unwrap();

    let out2 = Command::new("cargo")
        .args(["build", "--offline"])
        .current_dir(&ws2)
        .env("CARGO_TARGET_DIR", &fixed_target)
        .env("CARGO_TERM_COLOR", "never")
        .output()
        .expect("cargo build ws2");
    let stderr2 = String::from_utf8_lossy(&out2.stderr);
    assert!(out2.status.success(), "ws2 build failed:\n{stderr2}");

    // CRITICAL ACCEPTANCE CRITERION: ZERO registry dependencies recompiled!
    assert!(
        !stderr2.contains("Compiling itoa"),
        "itoa should NOT recompile on warm cache!\n{stderr2}"
    );
    assert!(
        !stderr2.contains("Compiling anyhow"),
        "anyhow (including build.rs) should NOT recompile on warm cache!\n{stderr2}"
    );
    assert!(
        stderr2.contains("Compiling demo_cached_app"),
        "workspace crate should compile:\n{stderr2}"
    );
}

#[test]
fn bwrap_real_parallel_cargo_runs_share_warm_cache_without_recompiling_deps_or_locking() {
    if !bwrap_available() {
        return;
    }
    let home = PathBuf::from(std::env::var_os("HOME").expect("HOME"));
    let Some(itoa_ver) = find_cached_crate_version(&home, "itoa") else {
        return;
    };
    let Some(anyhow_ver) = find_cached_crate_version(&home, "anyhow") else {
        return;
    };

    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let state_dir = root.join("state");
    let ws_warm = root.join("ws-warm");
    let ws_a = root.join("ws-a");
    let ws_b = root.join("ws-b");
    write_demo_project(&ws_warm, &itoa_ver, &anyhow_ver, "warm");

    let mount_point = PathBuf::from(BUILD_CACHE_MOUNT_POINT);
    let path_var = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
    let env = [
        ("HOME", home.to_str().unwrap()),
        ("PATH", path_var.as_str()),
    ];
    let rustc_ver = current_rustc_version();

    // 1. Warm inside bwrap using a cold overlay at BUILD_CACHE_MOUNT_POINT.
    let warm_ov = state_dir.join("loops/warm/target-overlay");
    let warm_home_ov = state_dir.join("loops/warm/home-overlay");
    let sb_warm = BwrapSandbox::new(vec![".rustup".into()], vec![], state_dir.clone())
        .with_home_overlay(vec![".cargo".into()])
        .with_overlay_root(warm_home_ov)
        .with_command_network(false)
        .with_build_cache(BuildCacheMount {
            env_var: "CARGO_TARGET_DIR".into(),
            mount_point: mount_point.clone(),
            lower_dir: None,
            overlay_root: Some(warm_ov.clone()),
        });
    let cmd_warm = sb_warm
        .wrap_command_with_env(
            &[
                "/bin/sh".into(),
                "-c".into(),
                "cargo build --offline".into(),
            ],
            &ws_warm,
            &env,
        )
        .unwrap();
    let out_warm = Command::new(&cmd_warm.argv[0])
        .args(&cmd_warm.argv[1..])
        .env_clear()
        .envs(cmd_warm.env.iter().map(|(k, v)| (k, v)))
        .current_dir(&cmd_warm.cwd)
        .output()
        .unwrap();
    let stderr_warm = String::from_utf8_lossy(&out_warm.stderr);
    assert!(out_warm.status.success(), "warm failed:\n{stderr_warm}");

    // 2. Promote registry deps into lower cache.
    let reg_dirs = cargo_registry_src_dirs(&home, None);
    let rep = promote_from_overlay(
        &state_dir,
        "bwrap-parallel",
        &warm_ov.join("upper"),
        &reg_dirs,
        std::slice::from_ref(&mount_point),
        Some(&rustc_ver),
        1024 * 1024 * 1024,
        "warm",
    )
    .unwrap();
    assert!(rep.promoted);

    let lease = acquire_cache_lease(&state_dir, "bwrap-parallel", Some(&rustc_ver)).unwrap();
    let lower = lease.lower_target.clone().expect("warmed lower");

    // 3. Run TWO parallel cargo builds in ws_a and ws_b over the SAME lower cache!
    write_demo_project(&ws_a, &itoa_ver, &anyhow_ver, "run-a");
    write_demo_project(&ws_b, &itoa_ver, &anyhow_ver, "run-b");
    fs::copy(ws_warm.join("Cargo.lock"), ws_a.join("Cargo.lock")).unwrap();
    fs::copy(ws_warm.join("Cargo.lock"), ws_b.join("Cargo.lock")).unwrap();

    let run_one = |ws: PathBuf, run_name: &str, lower: PathBuf, state_dir: PathBuf| {
        let home = home.clone();
        let path_var = path_var.clone();
        let mount_point = mount_point.clone();
        let run_name = run_name.to_string();
        std::thread::spawn(move || {
            let ov = state_dir.join(format!("loops/{run_name}/target-overlay"));
            let hov = state_dir.join(format!("loops/{run_name}/home-overlay"));
            let sb = BwrapSandbox::new(vec![".rustup".into()], vec![], state_dir)
                .with_home_overlay(vec![".cargo".into()])
                .with_overlay_root(hov)
                .with_command_network(false)
                .with_build_cache(BuildCacheMount {
                    env_var: "CARGO_TARGET_DIR".into(),
                    mount_point,
                    lower_dir: Some(lower),
                    overlay_root: Some(ov),
                });
            let env = [
                ("HOME", home.to_str().unwrap()),
                ("PATH", path_var.as_str()),
            ];
            let cmd = sb
                .wrap_command_with_env(
                    &[
                        "/bin/sh".into(),
                        "-c".into(),
                        format!(
                            "cargo build --offline && printf '%s' '{run_name}' > \"$CARGO_TARGET_DIR/{run_name}.marker\""
                        )
                        .into(),
                    ],
                    &ws,
                    &env,
                )
                .unwrap();
            Command::new(&cmd.argv[0])
                .args(&cmd.argv[1..])
                .env_clear()
                .envs(cmd.env.iter().map(|(k, v)| (k, v)))
                .current_dir(&cmd.cwd)
                .output()
                .unwrap()
        })
    };

    let ha = run_one(ws_a, "run-a", lower.clone(), state_dir.clone());
    let hb = run_one(ws_b, "run-b", lower.clone(), state_dir.clone());
    let out_a = ha.join().unwrap();
    let out_b = hb.join().unwrap();

    for (label, out) in [("run-a", out_a), ("run-b", out_b)] {
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{label} failed:\n{stderr}");
        assert!(
            !stderr.contains("Blocking waiting for file lock"),
            "{label} should never block on cargo lock:\n{stderr}"
        );
        assert!(
            !stderr.contains("Compiling itoa"),
            "{label} recompiled itoa:\n{stderr}"
        );
        assert!(
            !stderr.contains("Compiling anyhow"),
            "{label} recompiled anyhow:\n{stderr}"
        );
        assert!(
            stderr.contains("Compiling demo_cached_app"),
            "{label} should compile project crate:\n{stderr}"
        );
    }

    // Marker files stay strictly isolated in each run's upper layer and never touch lower.
    assert!(!lower.join("run-a.marker").exists());
    assert!(!lower.join("run-b.marker").exists());
    assert!(state_dir
        .join("loops/run-a/target-overlay/upper/run-a.marker")
        .is_file());
    assert!(!state_dir
        .join("loops/run-a/target-overlay/upper/run-b.marker")
        .exists());
    assert!(state_dir
        .join("loops/run-b/target-overlay/upper/run-b.marker")
        .is_file());
    assert!(!state_dir
        .join("loops/run-b/target-overlay/upper/run-a.marker")
        .exists());
}
