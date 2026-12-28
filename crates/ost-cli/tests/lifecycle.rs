// SPDX-License-Identifier: Apache-2.0
//! End-to-end tests for the build lifecycle (§ test 方針).
//!
//! These drive the real `ost` binary against a throwaway store (`OST_HOME`) and a
//! throwaway project, so nothing touches the developer's machine. Most assert the
//! *file-level* guarantees that hold without a C++ toolchain:
//!
//! - an existing `CMakePresets.json` survives `ost configure` byte-for-byte, and a
//!   malformed one is never clobbered (the user's hand-written file is sacred);
//! - `ost build --check` / `--dry-run` write nothing;
//! - different platform/profile targets get their own `.strata/targets/<id>` so a
//!   second target can never reuse the first's CMake cache.
//!
//! The full `init → pull → build → package` round-trip needs cmake + ninja + a
//! compiler, so it is gated on their availability and skips cleanly otherwise.
//! On Windows it is additionally opt-in: local shells and coding agents often
//! have the toolchain installed, but the native build can be slow and a stopped
//! test run can leave the just-built `ost.exe` locked.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};

use camino::Utf8PathBuf;

use ost_build::{LeaseMode, TargetLease, TARGET_LEASE_FILE};

/// The `ost` binary built for this test run.
fn ost_bin() -> &'static str {
    env!("CARGO_BIN_EXE_ost")
}

/// A throwaway store + project pair, cleaned up on drop.
struct Sandbox {
    home: PathBuf,
    work: PathBuf,
}

impl Sandbox {
    fn new(tag: &str) -> Sandbox {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let base =
            std::env::temp_dir().join(format!("ost-it-{tag}-{}-{n}-{nanos}", std::process::id()));
        let home = base.join("home");
        let work = base.join("work");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        Sandbox { home, work }
    }

    /// Run `ost <args>` in the project dir against the sandbox store.
    fn ost(&self, args: &[&str]) -> Output {
        self.ost_env(args, &[])
    }

    /// Like [`ost`], with extra environment variables on the spawned process.
    fn ost_env(&self, args: &[&str], envs: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new(ost_bin());
        cmd.args(args)
            .current_dir(&self.work)
            .env("OST_HOME", &self.home)
            // Don't let a developer's adopt/build env leak into the mock pull.
            .env_remove("OST_USD_ROOT")
            .env_remove("OST_USD_SRC")
            .env_remove("OST_USD_DEPS")
            // CI evidence is opt-in per test invocation.
            .env_remove("OST_CI_CELL")
            .env_remove("OST_CI_LANE")
            .env_remove("OST_CI_RUNNER_PROFILE")
            .env_remove("OST_CI_RUNS_ON")
            .env_remove("OST_CI_RUNTIME_ARTIFACT")
            .env_remove("OST_CI_PLUGIN_ARTIFACT")
            .env_remove("OST_CI_MINIMUM_TRUST");
        for (key, value) in envs {
            cmd.env(key, value);
        }
        cmd.output().expect("spawn ost")
    }

    fn work_file(&self, rel: &str) -> PathBuf {
        self.work.join(rel)
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        // Best-effort: the parent of home/work is the unique base dir.
        if let Some(base) = self.home.parent() {
            let _ = std::fs::remove_dir_all(base);
        }
    }
}

/// Combined stdout+stderr as a String, for assertions and failure messages.
fn out_text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

/// Snapshot every file under `dir` as `relpath -> bytes`, for no-side-effect
/// assertions.
fn snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut map = BTreeMap::new();
    walk(dir, dir, &mut map);
    map
}

fn walk(root: &Path, dir: &Path, map: &mut BTreeMap<String, Vec<u8>>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk(root, &path, map);
        } else if let Ok(bytes) = std::fs::read(&path) {
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            map.insert(rel, bytes);
        }
    }
}

fn managed_build_output(root: &Path, relative: &str) -> ost_build::BuildOutput {
    let bytes = std::fs::read(root.join(relative)).unwrap();
    ost_build::BuildOutput {
        path: relative.replace('\\', "/"),
        sha256: ost_core::digest::sha256_hex(&bytes),
        size: bytes.len() as u64,
    }
}

/// The single generated target directory under `.strata/targets/`.
fn single_target_dir(work: &Path) -> PathBuf {
    let targets = work.join(".strata").join("targets");
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(&targets)
        .unwrap_or_else(|e| panic!("read {}: {e}", targets.display()))
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    assert_eq!(dirs.len(), 1, "expected one target dir, found {dirs:?}");
    dirs.pop().unwrap()
}

/// Scaffold a project and pull its (mock) runtime. Panics on any step failing so
/// a setup break is obvious. `ost init` scaffolds a `usd`-profile project on
/// `cy2026`, so pull that to match what configure/build resolve.
fn init_and_pull(sb: &Sandbox) {
    let init = sb.ost(&["init", "--platform", "cy2026"]);
    assert!(init.status.success(), "init failed:\n{}", out_text(&init));
    let pull = sb.ost(&["runtime", "pull", "cy2026", "--profile", "usd"]);
    assert!(pull.status.success(), "pull failed:\n{}", out_text(&pull));
}

/// A representative hand-authored CMakePresets.json: every section plus a vendor
/// block and an unknown top-level field that must survive untouched.
const RICH_PRESETS: &str = r#"{
  "version": 6,
  "configurePresets": [
    { "name": "user-debug", "binaryDir": "${sourceDir}/out", "cacheVariables": { "CMAKE_BUILD_TYPE": "Debug" } }
  ],
  "buildPresets": [ { "name": "user-debug", "configurePreset": "user-debug" } ],
  "testPresets": [ { "name": "user-debug", "configurePreset": "user-debug" } ],
  "workflowPresets": [ { "name": "ci", "steps": [ { "type": "configure", "name": "user-debug" } ] } ],
  "vendor": { "acme.com/ide": { "favourite": true } },
  "x-unknown-extension": { "keep": "me" }
}
"#;

#[test]
fn configure_preserves_a_hand_authored_cmakepresets() {
    let sb = Sandbox::new("preserve-presets");
    init_and_pull(&sb);

    let presets = sb.work_file("CMakePresets.json");
    std::fs::write(&presets, RICH_PRESETS).unwrap();
    let before = std::fs::read(&presets).unwrap();

    let cfg = sb.ost(&["configure"]);
    assert!(
        cfg.status.success(),
        "configure failed:\n{}",
        out_text(&cfg)
    );

    // The user's committed presets file is byte-identical.
    assert_eq!(
        std::fs::read(&presets).unwrap(),
        before,
        "ost configure must not touch the user's CMakePresets.json"
    );

    // The target's generated files all landed under .strata/targets/<id>/.
    let target = single_target_dir(&sb.work);
    for f in [
        "toolchain.cmake",
        "env.json",
        "target.lock.json",
        "CMakePresets.json",
    ] {
        assert!(
            target.join(f).is_file(),
            "missing generated {f} in {target:?}"
        );
    }

    // The tool-owned user-presets file carries the per-target include.
    let user = sb.work_file("CMakeUserPresets.json");
    assert!(user.is_file(), "CMakeUserPresets.json should be generated");
    let body = std::fs::read_to_string(&user).unwrap();
    assert!(
        body.contains("include"),
        "user presets should include the target presets:\n{body}"
    );
}

/// hdMerlin report 10: `renderer view --profile usd` failed because the
/// generated `CMakeUserPresets.json` still included a *core* target that no
/// longer existed. CMake resolves every include before it evaluates any preset,
/// so the absent one fails the preset that is present and correct — the
/// generated includes must be self-contained for the selected profile.
#[test]
fn configure_drops_preset_includes_for_targets_that_no_longer_exist() {
    let sb = Sandbox::new("stale-preset-include");
    init_and_pull(&sb);

    let cfg = sb.ost(&["configure"]);
    assert!(
        cfg.status.success(),
        "configure failed:\n{}",
        out_text(&cfg)
    );
    let live = format!(
        ".strata/targets/{}/CMakePresets.json",
        single_target_dir(&sb.work)
            .file_name()
            .unwrap()
            .to_string_lossy()
    );

    // Leave behind exactly what a removed target leaves: an include with no file.
    let user = sb.work_file("CMakeUserPresets.json");
    let stale = ".strata/targets/cy2026-windows-x86_64-py313-core/CMakePresets.json";
    let mut doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&user).unwrap()).unwrap();
    doc["include"]
        .as_array_mut()
        .expect("generated include array")
        .push(serde_json::json!(stale));
    std::fs::write(&user, serde_json::to_string_pretty(&doc).unwrap()).unwrap();

    let again = sb.ost(&["configure", "--json"]);
    assert!(
        again.status.success(),
        "reconfigure failed:\n{}",
        out_text(&again)
    );

    let body = std::fs::read_to_string(&user).unwrap();
    assert!(
        !body.contains("core/CMakePresets.json"),
        "the include of a target that no longer exists must be dropped:\n{body}"
    );
    assert!(
        body.contains(&live),
        "the selected target's include must survive:\n{body}"
    );
    let text = out_text(&again);
    assert!(
        text.contains(stale),
        "the dropped include should be reported:\n{text}"
    );
}

/// The same dangling include in the user's *committed* file is theirs to fix:
/// warn (it breaks every preset), never rewrite it.
#[test]
fn configure_warns_about_a_dangling_managed_include_in_the_committed_presets() {
    let sb = Sandbox::new("stale-root-include");
    init_and_pull(&sb);

    let stale = ".strata/targets/cy2026-windows-x86_64-py313-core/CMakePresets.json";
    let presets = sb.work_file("CMakePresets.json");
    std::fs::write(
        &presets,
        serde_json::to_string_pretty(&serde_json::json!({
            "version": 6,
            "include": [stale],
        }))
        .unwrap(),
    )
    .unwrap();
    let before = std::fs::read(&presets).unwrap();

    let cfg = sb.ost(&["configure"]);
    assert!(
        cfg.status.success(),
        "configure failed:\n{}",
        out_text(&cfg)
    );

    let text = out_text(&cfg);
    assert!(
        text.contains(stale) && text.contains("does not exist"),
        "should name the dangling include in the committed file:\n{text}"
    );
    assert_eq!(
        std::fs::read(&presets).unwrap(),
        before,
        "the user's committed CMakePresets.json must not be rewritten"
    );
}

#[test]
fn configure_rejects_malformed_cmakepresets_without_clobbering() {
    let sb = Sandbox::new("malformed-presets");
    init_and_pull(&sb);

    let presets = sb.work_file("CMakePresets.json");
    let garbage = "{ this is : not json ]";
    std::fs::write(&presets, garbage).unwrap();

    let cfg = sb.ost(&["configure"]);
    assert!(
        !cfg.status.success(),
        "configure should fail on a malformed CMakePresets.json, not treat it as empty"
    );
    // The malformed file is left exactly as the user wrote it — never overwritten.
    assert_eq!(std::fs::read_to_string(&presets).unwrap(), garbage);
}

#[test]
fn build_check_writes_nothing() {
    let sb = Sandbox::new("check-no-writes");
    init_and_pull(&sb);

    let before = snapshot(&sb.work);
    // --check only reports; its exit status depends on tool availability, but the
    // work tree must be untouched either way.
    let _ = sb.ost(&["build", "--check"]);
    let after = snapshot(&sb.work);

    assert_eq!(before, after, "ost build --check must have no side effects");
}

#[test]
fn build_dry_run_writes_nothing_and_plans_commands() {
    let sb = Sandbox::new("dryrun-no-writes");
    init_and_pull(&sb);

    let before = snapshot(&sb.work);
    let out = sb.ost(&["build", "--dry-run"]);
    let after = snapshot(&sb.work);

    assert_eq!(
        before, after,
        "ost build --dry-run must have no side effects"
    );
    assert!(
        out.status.success(),
        "dry-run should succeed:\n{}",
        out_text(&out)
    );
    let text = out_text(&out);
    assert!(
        text.contains("--preset"),
        "should plan the configure command:\n{text}"
    );
    assert!(
        text.contains("--build"),
        "should plan the build command:\n{text}"
    );
    assert!(
        text.contains("would generate"),
        "should list planned files:\n{text}"
    );
    assert!(
        text.contains("CMakeUserPresets.json"),
        "should name the tool-owned root presets file:\n{text}"
    );
    assert!(
        !text
            .lines()
            .any(|line| line.trim_end() == "#   CMakePresets.json"),
        "must not claim the user's root CMakePresets.json is generated:\n{text}"
    );
}

#[test]
fn library_build_dry_run_writes_nothing() {
    let sb = Sandbox::new("library-dryrun-no-writes");
    init_and_pull(&sb);

    let before_work = snapshot(&sb.work);
    let before_home = snapshot(&sb.home);
    let out = sb.ost(&["library", "build", ".", "--dry-run"]);

    assert!(
        out.status.success(),
        "library dry-run should succeed:\n{}",
        out_text(&out)
    );
    assert_eq!(
        before_work,
        snapshot(&sb.work),
        "ost library build --dry-run must not modify the library tree"
    );
    assert_eq!(
        before_home,
        snapshot(&sb.home),
        "ost library build --dry-run must not modify the runtime store"
    );
}

#[test]
fn library_build_dry_run_consumes_the_validated_sibling_closure() {
    let sb = Sandbox::new("library-dependency-dryrun");
    init_and_pull(&sb);

    let project = sb.work_file("openstrata.toml");
    let mut project_source = std::fs::read_to_string(&project).unwrap();
    project_source.push_str("\n[workspace]\nmembers = ['.', 'libs/*']\n");
    std::fs::write(&project, project_source).unwrap();

    for (id, requirements) in [
        ("base", ""),
        (
            "adapter",
            "requires:\n  libraries:\n    - { id: base, version: '>=1.0,<2.0' }\n",
        ),
    ] {
        let root = sb.work_file(&format!("libs/{id}"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("openstrata.library.yaml"),
            format!(
                "schema: openstrata.library/v1alpha1\nlibrary: {{ id: {id}, version: 1.0.0 }}\ncmake: {{ package: {id}, target: '{id}::{id}' }}\n{requirements}"
            ),
        )
        .unwrap();
        std::fs::write(
            root.join("CMakeLists.txt"),
            "cmake_minimum_required(VERSION 3.23)\nproject(dry_run LANGUAGES CXX)\n",
        )
        .unwrap();
    }

    let before_work = snapshot(&sb.work);
    let before_home = snapshot(&sb.home);
    let out = sb.ost(&["library", "build", "libs/adapter", "--dry-run"]);
    assert!(
        out.status.success(),
        "dependency plan failed:\n{}",
        out_text(&out)
    );
    assert_eq!(
        before_work,
        snapshot(&sb.work),
        "dry-run modified workspace"
    );
    assert_eq!(
        before_home,
        snapshot(&sb.home),
        "dry-run modified runtime store"
    );

    let plan = out_text(&out);
    let base = plan.find("libs/base").expect("base configure plan");
    let adapter = plan.find("libs/adapter").expect("adapter configure plan");
    assert!(base < adapter, "prerequisite must configure first:\n{plan}");
    assert!(
        plan.contains("library-prefix"),
        "each member should use a managed isolated prefix:\n{plan}"
    );
}

#[test]
fn named_build_intent_dry_run_is_typed_isolated_and_side_effect_free() {
    let sb = Sandbox::new("named-intent-dryrun");
    init_and_pull(&sb);
    let manifest = sb.work_file("openstrata.toml");
    let mut source = std::fs::read_to_string(&manifest).unwrap();
    source.push_str(
        r#"
[build.intents.materialx.cache.MERLIN_ENABLE_MATERIALX]
type = "BOOL"
value = true

[build.intents.materialx.cache.MERLIN_MATERIALX_SOURCE_DIR]
type = "PATH"
value = "../MaterialX"
portability = "local-override"
"#,
    );
    std::fs::write(&manifest, source).unwrap();

    let before = snapshot(&sb.work);
    let out = sb.ost(&["build", "--dry-run", "--intent", "materialx", "--json"]);
    let after = snapshot(&sb.work);
    assert_eq!(before, after, "named intent dry-run must not write");
    assert!(out.status.success(), "dry-run failed:\n{}", out_text(&out));

    let document: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let data = &document["data"];
    assert_eq!(data["build_intent"]["name"], "materialx");
    assert_eq!(
        data["build_intent"]["cache"]["MERLIN_ENABLE_MATERIALX"]["type"],
        "BOOL"
    );
    assert_eq!(
        data["build_intent"]["cache"]["MERLIN_ENABLE_MATERIALX"]["value"],
        "ON"
    );
    assert_eq!(
        data["build_intent"]["cache"]["MERLIN_MATERIALX_SOURCE_DIR"]["portability"],
        "local-override"
    );
    let commands = data["commands"].to_string();
    assert!(commands.contains("--materialx"), "{commands}");
    assert!(
        commands.contains("MERLIN_ENABLE_MATERIALX:BOOL=ON"),
        "{commands}"
    );
}

#[test]
fn runtime_free_named_intent_dry_run_needs_no_pulled_runtime() {
    let sb = Sandbox::new("runtime-free-intent-dryrun");
    let init = sb.ost(&["init", "--platform", "cy2026"]);
    assert!(init.status.success(), "init failed:\n{}", out_text(&init));

    let manifest = sb.work_file("openstrata.toml");
    let mut source = std::fs::read_to_string(&manifest).unwrap();
    source.push_str(
        r#"
[build.intents.core-asan.cache.BUILD_PLUGIN]
type = "BOOL"
value = false

[build.intents.core-asan.cache.SANITIZER]
type = "STRING"
value = "address,undefined"
"#,
    );
    std::fs::write(&manifest, source).unwrap();

    let before_work = snapshot(&sb.work);
    let before_home = snapshot(&sb.home);
    let output = sb.ost(&[
        "build",
        "--without-runtime",
        "--intent",
        "core-asan",
        "--dry-run",
        "--json",
    ]);
    assert!(
        output.status.success(),
        "runtime-free dry-run failed:\n{}",
        out_text(&output)
    );
    assert_eq!(before_work, snapshot(&sb.work), "dry-run modified project");
    assert_eq!(before_home, snapshot(&sb.home), "dry-run modified store");

    let document: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let data = &document["data"];
    assert!(data["target"]
        .as_str()
        .is_some_and(|target| target.ends_with("-runtime-free")));
    assert_eq!(data["build_intent"]["name"], "core-asan");
    assert_eq!(data["runtime_env"], serde_json::json!([]));
    assert!(data["commands"].to_string().contains("SANITIZER:STRING"));
    assert!(data["would_generate"]
        .as_array()
        .unwrap()
        .iter()
        .all(|path| path != "strata.lock"));
}

#[test]
fn default_build_cache_flows_to_root_and_scoped_plugin_builds() {
    let sb = Sandbox::new("default-build-cache");
    init_and_pull(&sb);
    let manifest = sb.work_file("openstrata.toml");
    let mut source = std::fs::read_to_string(&manifest).unwrap();
    source.push_str(
        r#"
[build.cache.CMAKE_PREFIX_PATH]
type = "PATH"
value = "third_party/prefix"
portability = "portable"

[build.cache.CMAKE_TOOLCHAIN_FILE]
type = "FILEPATH"
value = "cmake/external.cmake"
portability = "portable"
"#,
    );
    std::fs::write(&manifest, source).unwrap();

    let root = sb.ost(&["--json", "build", "--dry-run"]);
    assert!(
        root.status.success(),
        "root dry-run failed:\n{}",
        out_text(&root)
    );
    let root_json: serde_json::Value = serde_json::from_slice(&root.stdout).unwrap();
    let prefix = sb
        .work_file("third_party/prefix")
        .display()
        .to_string()
        .replace('\\', "/");
    let external = sb
        .work_file("cmake/external.cmake")
        .display()
        .to_string()
        .replace('\\', "/");
    assert_eq!(root_json["data"]["external_toolchain"], external);
    assert!(
        root_json["data"]["commands"].to_string().contains(&prefix),
        "root configure must materialize the shared prefix: {root_json}"
    );

    let scaffold = sb.ost(&[
        "plugin",
        "new",
        "usd-fileformat",
        "toy",
        "--extension",
        "toy",
    ]);
    assert!(
        scaffold.status.success(),
        "plugin scaffold failed:\n{}",
        out_text(&scaffold)
    );
    let scoped = sb.ost(&["plugin", "build", "toy", "--dry-run"]);
    let scoped_text = out_text(&scoped);
    assert!(
        scoped.status.success(),
        "scoped dry-run failed:\n{scoped_text}"
    );
    assert!(scoped_text.contains(&prefix), "{scoped_text}");
    assert!(scoped_text.contains(&external), "{scoped_text}");
    let generated = find_first(&sb.work.join("toy/.strata/targets"), "toolchain.cmake")
        .expect("scoped dry-run generates its managed toolchain plan");
    let generated = std::fs::read_to_string(generated).unwrap();
    assert!(generated.contains(&format!("include(\"{external}\")")));
}

#[test]
fn public_build_dry_run_redacts_paths_and_managed_environment() {
    let sb = Sandbox::new("redacted-build-dryrun");
    init_and_pull(&sb);
    let out = sb.ost(&["build", "--dry-run", "--json", "--redact-paths"]);
    assert!(out.status.success(), "dry-run failed:\n{}", out_text(&out));
    let document: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(document["redacted"], true);
    assert_eq!(document["data"]["root"], "<project-root>");
    for pair in document["data"]["runtime_env"].as_array().unwrap() {
        assert_eq!(pair[1], "<managed-runtime-env>");
    }
    assert!(document["data"]["target"]
        .as_str()
        .unwrap()
        .contains("cy2026"));
    assert!(!String::from_utf8_lossy(&out.stdout).contains(&sb.work.display().to_string()));
}

#[test]
fn unknown_build_intent_fails_before_writing() {
    let sb = Sandbox::new("unknown-intent");
    init_and_pull(&sb);
    let before = snapshot(&sb.work);
    let out = sb.ost(&["build", "--dry-run", "--intent", "missing", "--json"]);
    assert!(!out.status.success(), "unknown intent must fail");
    assert_eq!(before, snapshot(&sb.work), "failure must not write");
    assert!(out_text(&out).contains("unknown build intent 'missing'"));
}

/// The target lease is cross-process exclusion, so the assertion that matters is
/// made against a *real* second process: this test holds the lease and the `ost`
/// child must be refused. Same-process locking would prove much less.
#[test]
fn a_second_writer_is_refused_while_the_target_is_leased() {
    let sb = Sandbox::new("lease-busy");
    init_and_pull(&sb);

    // Configure once so the target directory (and its id) exist.
    let first = sb.ost(&["configure"]);
    assert!(
        first.status.success(),
        "configure failed:\n{}",
        out_text(&first)
    );
    let target_dir = single_target_dir(&sb.work);
    let id = target_dir
        .file_name()
        .unwrap()
        .to_string_lossy()
        .to_string();
    // A clean run leaves no owner behind. The file itself persists by design —
    // the lock lives on the inode, so unlinking it would let a later writer
    // acquire a fresh file at the same path and exclude nobody.
    let lease_path = Utf8PathBuf::from_path_buf(target_dir.join(TARGET_LEASE_FILE)).unwrap();
    assert!(
        lease_is_unowned(lease_path.as_std_path()),
        "a completed configure must release its lease"
    );

    let held = TargetLease::acquire(&lease_path, &id, "ost build", LeaseMode::Fail)
        .expect("the freed lease can be taken");

    // `fail` is the default: a second writer stops rather than interleaving.
    let busy = sb.ost(&["configure", "--json"]);
    assert!(
        !busy.status.success(),
        "a leased target must refuse writers"
    );
    let text = out_text(&busy);
    assert!(
        text.contains("TARGET_BUSY"),
        "expected TARGET_BUSY:\n{text}"
    );
    // The refusal has to name the holder, or the user cannot act on it.
    let invocation = held.invocation().expect("an invocation");
    assert!(
        text.contains(invocation),
        "busy error must name the holding invocation:\n{text}"
    );

    // `read-only` is the documented way through: it never contends.
    let attached = sb.ost(&["configure", "--on-busy", "read-only"]);
    assert!(
        attached.status.success(),
        "read-only must proceed while the target is leased:\n{}",
        out_text(&attached)
    );

    // Releasing frees the target for the next writer.
    held.release();
    let after = sb.ost(&["configure"]);
    assert!(
        after.status.success(),
        "a released lease must free the target:\n{}",
        out_text(&after)
    );
}

/// A writer killed mid-build leaves its record behind. The next invocation must
/// inherit the target and say whose run it inherited — not wedge on a lock no
/// live process holds.
#[test]
fn a_stale_lease_record_is_taken_over_and_reported() {
    let sb = Sandbox::new("lease-stale");
    init_and_pull(&sb);
    assert!(sb.ost(&["configure"]).status.success());

    let target_dir = single_target_dir(&sb.work);
    let id = target_dir
        .file_name()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let lease_path = target_dir.join(TARGET_LEASE_FILE);

    // A record whose pid cannot be live: positive as a c_int (a negative value
    // would address a process group), far above any platform's pid_max, and not
    // a multiple of 4 as Windows pids always are.
    let stale = serde_json::json!({
        "schema": "openstrata.target-lease/v1",
        "invocation": "deadbeefdeadbeef",
        "command": "ost build",
        "target": id,
        "pid": 0x7FFF_FFFEu32,
        "host": hostname_of_this_process(),
        "acquired_unix": 1,
    });
    std::fs::write(&lease_path, serde_json::to_vec_pretty(&stale).unwrap()).unwrap();

    let out = sb.ost(&["configure"]);
    assert!(
        out.status.success(),
        "a dead owner must not wedge the target:\n{}",
        out_text(&out)
    );
    let text = out_text(&out);
    assert!(
        text.contains("took over the target lease") && text.contains("deadbeefdeadbeef"),
        "the takeover must name the run it inherited:\n{text}"
    );
    assert!(
        lease_is_unowned(&lease_path),
        "the completed run must release the lease it took over"
    );
}

/// Whether a lease file names no owner — either absent, or present and cleared.
///
/// A release clears the record in place rather than unlinking the file, so
/// "nobody holds this target" is an empty record, not a missing path.
fn lease_is_unowned(path: &Path) -> bool {
    match std::fs::read_to_string(path) {
        Ok(body) => body.trim().is_empty(),
        Err(_) => true,
    }
}

/// An external tree gets `runtime-compatible` only after an explicit import, and
/// only while it still matches. `configured` and `built` stay skipped either
/// way — those claim OpenStrata did the work.
#[test]
fn external_provenance_upgrades_only_runtime_compatibility() {
    let sb = Sandbox::new("external-import");
    init_and_pull(&sb);
    assert!(sb.ost(&["configure"]).status.success());

    let id = single_target_dir(&sb.work)
        .file_name()
        .unwrap()
        .to_string_lossy()
        .to_string();
    // The mock runtime's prefix, which a real external tree would have resolved
    // `pxr` from.
    let runtime_root = sb
        .home
        .join("runtimes")
        .join(format!("openstrata-{id}"))
        .to_string_lossy()
        .replace('\\', "/");

    // Stand in for a tree configured outside OpenStrata: only its CMake cache
    // exists, which is exactly what the import is required to work from.
    let external = sb.work.join("external-build");
    std::fs::create_dir_all(&external).unwrap();
    let cache = format!(
        "CMAKE_HOME_DIRECTORY:INTERNAL={source}\n\
         CMAKE_CACHEFILE_DIR:INTERNAL={build}\n\
         CMAKE_GENERATOR:INTERNAL=Ninja\n\
         CMAKE_BUILD_TYPE:STRING=Release\n\
         CMAKE_CXX_COMPILER:FILEPATH=/usr/bin/c++\n\
         pxr_DIR:PATH={runtime_root}\n",
        source = sb.work.to_string_lossy().replace('\\', "/"),
        build = external.to_string_lossy().replace('\\', "/"),
    );
    let cache_path = external.join("CMakeCache.txt");
    std::fs::write(&cache_path, &cache).unwrap();

    // Before any import, the tree makes no claim about any runtime.
    let before = sb.ost(&["validate", "--build-dir", "external-build"]);
    let text = out_text(&before);
    assert!(
        text.contains("no imported provenance"),
        "an un-imported tree must not claim compatibility:\n{text}"
    );

    let import = sb.ost(&["external", "import", "--build-dir", "external-build"]);
    assert!(
        import.status.success(),
        "import failed:\n{}",
        out_text(&import)
    );

    let after = sb.ost(&["validate", "--build-dir", "external-build"]);
    let text = out_text(&after);
    assert!(
        text.contains("[ok  ] runtime-compatible"),
        "a full identity match upgrades runtime compatibility:\n{text}"
    );
    // …but never these two, whatever the import said.
    assert!(
        text.contains("[skip] configured") && text.contains("[skip] built"),
        "an import must not claim `ost build` configured or built the tree:\n{text}"
    );

    // Reconfiguring the tree invalidates the record rather than silently
    // continuing to vouch for it.
    std::fs::write(&cache_path, cache.replace("Release", "Debug")).unwrap();
    let stale = sb.ost(&["validate", "--build-dir", "external-build"]);
    let text = out_text(&stale);
    assert!(
        text.contains("[FAIL] runtime-compatible") && text.contains("reconfigured"),
        "a reconfigured tree must stop verifying:\n{text}"
    );
}

/// Visual Studio records compiler identity below CMakeFiles instead of in the
/// top-level cache. A core-only import must consume that real generator shape
/// without inventing an OpenUSD requirement; an explicit USD capability turns
/// that requirement back on.
#[test]
fn external_import_is_generator_and_capability_aware() {
    let sb = Sandbox::new("external-vs-core");
    init_and_pull(&sb);
    let pull = sb.ost(&["runtime", "pull", "cy2026", "--profile", "core"]);
    assert!(
        pull.status.success(),
        "core pull failed:\n{}",
        out_text(&pull)
    );

    let external = sb.work.join("vs-core-build");
    let compiler_dir = external.join("CMakeFiles").join("3.31.0");
    std::fs::create_dir_all(&compiler_dir).unwrap();
    let portable_build = external.to_string_lossy().replace('\\', "/");
    std::fs::write(
        external.join("CMakeCache.txt"),
        format!(
            "CMAKE_HOME_DIRECTORY:INTERNAL={source}\n\
             CMAKE_CACHEFILE_DIR:INTERNAL={portable_build}\n\
             CMAKE_GENERATOR:INTERNAL=Visual Studio 17 2022\n\
             CMAKE_GENERATOR_PLATFORM:INTERNAL=x64\n\
             CMAKE_GENERATOR_TOOLSET:INTERNAL=v143\n\
             CMAKE_CONFIGURATION_TYPES:STRING=Debug;Release\n",
            source = sb.work.to_string_lossy().replace('\\', "/"),
        ),
    )
    .unwrap();
    std::fs::write(
        compiler_dir.join("CMakeCXXCompiler.cmake"),
        "set(CMAKE_CXX_COMPILER \"C:/MSVC/bin/cl.exe\")\n\
         set(CMAKE_CXX_COMPILER_ID \"MSVC\")\n\
         set(CMAKE_CXX_COMPILER_VERSION \"19.43\")\n",
    )
    .unwrap();

    let imported = sb.ost(&[
        "--json",
        "external",
        "import",
        "--build-dir",
        "vs-core-build",
        "--profile",
        "core",
        "--config",
        "Release",
        "--capability",
        "build-cxx",
    ]);
    assert!(imported.status.success(), "{}", out_text(&imported));
    let imported: serde_json::Value = serde_json::from_slice(&imported.stdout).unwrap();
    let provenance = &imported["data"]["provenance"];
    assert_eq!(provenance["schema"], "openstrata.external-build/v2");
    assert_eq!(provenance["toolchain"]["generator_flavor"], "visual-studio");
    assert_eq!(provenance["toolchain"]["multi_config"], true);
    assert_eq!(provenance["toolchain"]["configuration"], "Release");
    assert_eq!(
        provenance["toolchain"]["cxx_compiler_source"],
        "CMakeFiles/3.31.0/CMakeCXXCompiler.cmake:CMAKE_CXX_COMPILER"
    );
    let requirements = provenance["requirements"].as_array().unwrap();
    assert!(requirements.iter().any(|requirement| {
        requirement["name"] == "openusd.runtime" && requirement["status"] == "not-applicable"
    }));

    let validated = sb.ost(&[
        "validate",
        "--build-dir",
        "vs-core-build",
        "--profile",
        "core",
    ]);
    let text = out_text(&validated);
    assert!(validated.status.success(), "{text}");
    assert!(text.contains("OpenUSD binding not applicable"), "{text}");

    let usd_requested = sb.ost(&[
        "external",
        "import",
        "--build-dir",
        "vs-core-build",
        "--profile",
        "core",
        "--config",
        "Release",
        "--capability",
        "usd-stage-read",
    ]);
    let text = out_text(&usd_requested);
    assert!(!usd_requested.status.success(), "{text}");
    assert!(text.contains("OpenUSD runtime binding"), "{text}");
    assert!(text.contains("pxr_ROOT"), "{text}");
}

#[test]
fn external_import_compiler_failure_has_applicable_remediation() {
    let sb = Sandbox::new("external-compiler-remediation");
    init_and_pull(&sb);
    let pull = sb.ost(&["runtime", "pull", "cy2026", "--profile", "core"]);
    assert!(pull.status.success(), "{}", out_text(&pull));
    let external = sb.work.join("incomplete-vs-build");
    std::fs::create_dir_all(&external).unwrap();
    std::fs::write(
        external.join("CMakeCache.txt"),
        format!(
            "CMAKE_HOME_DIRECTORY:INTERNAL={source}\n\
             CMAKE_CACHEFILE_DIR:INTERNAL={build}\n\
             CMAKE_GENERATOR:INTERNAL=Visual Studio 17 2022\n",
            source = sb.work.to_string_lossy().replace('\\', "/"),
            build = external.to_string_lossy().replace('\\', "/"),
        ),
    )
    .unwrap();

    let imported = sb.ost(&[
        "external",
        "import",
        "--build-dir",
        "incomplete-vs-build",
        "--profile",
        "core",
    ]);
    let text = out_text(&imported);
    assert!(!imported.status.success(), "{text}");
    assert!(text.contains("visual-studio"), "{text}");
    assert!(
        text.contains("CMakeFiles/<version>/CMakeCXXCompiler.cmake"),
        "{text}"
    );
    assert!(text.contains("finish configuring the tree"), "{text}");
    assert!(!text.contains("pxr_ROOT"), "{text}");
}

#[test]
fn validate_only_recommends_external_import_for_a_cmake_tree() {
    let sb = Sandbox::new("external-validate-remediation");
    init_and_pull(&sb);
    std::fs::create_dir_all(sb.work.join("not-configured")).unwrap();

    let validated = sb.ost(&["validate", "--build-dir", "not-configured"]);
    let text = out_text(&validated);
    assert!(validated.status.success(), "{text}");
    assert!(text.contains("[skip] runtime-compatible"), "{text}");
    assert!(text.contains("CMakeCache.txt not found"), "{text}");
    assert!(
        text.contains("point --build-dir at a configured CMake build tree"),
        "{text}"
    );
    assert!(!text.contains("ost external import"), "{text}");
}

/// A tree that resolved OpenUSD from somewhere else is not evidence about this
/// runtime, and must be refused at import rather than recorded and trusted.
#[test]
fn importing_a_tree_built_against_another_runtime_is_refused() {
    let sb = Sandbox::new("external-foreign");
    init_and_pull(&sb);
    assert!(sb.ost(&["configure"]).status.success());

    let external = sb.work.join("foreign-build");
    std::fs::create_dir_all(&external).unwrap();
    std::fs::write(
        external.join("CMakeCache.txt"),
        format!(
            "CMAKE_HOME_DIRECTORY:INTERNAL={source}\n\
             CMAKE_CACHEFILE_DIR:INTERNAL={build}\n\
             CMAKE_GENERATOR:INTERNAL=Ninja\n\
             CMAKE_CXX_COMPILER:FILEPATH=/usr/bin/c++\n\
             pxr_DIR:PATH=/somewhere/else/usd\n",
            source = sb.work.to_string_lossy().replace('\\', "/"),
            build = external.to_string_lossy().replace('\\', "/"),
        ),
    )
    .unwrap();

    let import = sb.ost(&["external", "import", "--build-dir", "foreign-build"]);
    assert!(
        !import.status.success(),
        "a foreign pxr root must be refused"
    );
    let text = out_text(&import);
    assert!(
        text.contains("not from the selected runtime"),
        "the refusal must name the mismatch:\n{text}"
    );
}

/// The lease record's `host` is compared against this machine's name, so the
/// test has to produce it the same way the implementation does.
fn hostname_of_this_process() -> String {
    // Round-tripping through an acquired lease avoids duplicating the platform
    // specific lookup, and asserts the two agree by construction.
    let dir = std::env::temp_dir().join(format!("ost-host-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = Utf8PathBuf::from_path_buf(dir.join("probe.json")).unwrap();
    let lease = TargetLease::acquire(&path, "probe", "probe", LeaseMode::Fail).unwrap();
    let host = lease.owner().unwrap().host.clone();
    lease.release();
    std::fs::remove_dir_all(&dir).ok();
    host
}

#[test]
fn distinct_profiles_get_separate_target_trees() {
    let sb = Sandbox::new("separate-targets");
    init_and_pull(&sb); // usd

    // Configure the project's default (usd) target.
    let c1 = sb.ost(&["configure", "--profile", "usd"]);
    assert!(
        c1.status.success(),
        "configure usd failed:\n{}",
        out_text(&c1)
    );

    // Pull and configure a second, different profile (core) on the same project.
    let p2 = sb.ost(&["runtime", "pull", "cy2026", "--profile", "core"]);
    assert!(p2.status.success(), "pull core failed:\n{}", out_text(&p2));
    let c2 = sb.ost(&["configure", "--profile", "core"]);
    assert!(
        c2.status.success(),
        "configure core failed:\n{}",
        out_text(&c2)
    );

    // Secondary selections cannot replace the workspace's default pin.
    let lock_path = sb.work_file("strata.lock");
    let lock: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&lock_path).unwrap()).unwrap();
    assert_eq!(lock["runtime"]["profile"], "usd");
    assert!(sb
        .ost(&["lock", "--check", "--profile", "core"])
        .status
        .success());
    assert!(sb.ost(&["lock", "--check"]).status.success());
    assert!(sb.ost(&["lock"]).status.success());
    assert!(sb.ost(&["lock", "--check"]).status.success());
    let lock: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&lock_path).unwrap()).unwrap();
    assert_eq!(lock["runtime"]["profile"], "usd");

    // Two distinct target dirs exist — neither can reuse the other's build tree.
    let targets = sb.work.join(".strata").join("targets");
    let ids: Vec<String> = std::fs::read_dir(&targets)
        .unwrap()
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(ids.len(), 2, "expected two target dirs, got {ids:?}");
    assert_ne!(
        ids[0], ids[1],
        "core and usd targets must have different ids"
    );
    // The build trees CMake would use are keyed by the same id (build/<id>).
    for id in &ids {
        assert!(
            id.contains("cy2026"),
            "target id should carry the platform: {id}"
        );
    }
}

const NATIVE_LIFECYCLE_ENV: &str = "OST_RUN_NATIVE_LIFECYCLE";

/// Whether a full build can run here: cmake + ninja, and a usable compiler. On
/// Windows the compiler is MSVC, which `ost build` bootstraps via vcvars — so
/// defer to the *same* detection (`ost_build::msvc::bootstrap`) instead of
/// assuming Visual Studio is installed. A missing toolchain skips, never fails.
fn native_lifecycle_ready() -> Result<(), String> {
    if cfg!(windows) && std::env::var_os(NATIVE_LIFECYCLE_ENV).is_none() {
        return Err(format!(
            "native build lifecycle tests are opt-in on Windows; set {NATIVE_LIFECYCLE_ENV}=1"
        ));
    }

    fn on_path(exe: &str) -> bool {
        let probe = if cfg!(windows) { "where" } else { "which" };
        Command::new(probe)
            .arg(exe)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
    if !on_path("cmake") {
        return Err("cmake not found on PATH".to_string());
    }
    if !on_path("ninja") {
        return Err("ninja not found on PATH".to_string());
    }
    if cfg!(windows) {
        // Same MSVC bootstrap the build uses; `Ok(None)` means no VS → skip.
        return match ost_build::msvc::bootstrap() {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err("MSVC developer environment not found".to_string()),
            Err(e) => Err(format!("MSVC bootstrap failed: {e}")),
        };
    }
    if ["cc", "clang", "gcc"].iter().any(|c| on_path(c)) {
        Ok(())
    } else {
        Err("no C/C++ compiler found on PATH".to_string())
    }
}

fn disable_sample_renderer_vulkan(source: String) -> String {
    let enabled =
        "option(SAMPLERENDERER_ENABLE_VULKAN \"Probe and link the Vulkan backend capability\" ON)";
    let disabled =
        "option(SAMPLERENDERER_ENABLE_VULKAN \"Probe and link the Vulkan backend capability\" OFF)";
    assert!(
        source.contains(enabled),
        "renderer template Vulkan option changed"
    );
    source.replace(enabled, disabled)
}

#[test]
fn full_lifecycle_init_build_package() {
    if let Err(reason) = native_lifecycle_ready() {
        eprintln!("skipping full_lifecycle: {reason}");
        return;
    }
    let sb = Sandbox::new("full-lifecycle");
    init_and_pull(&sb);

    // Build, in plain mode so the assertions don't depend on a TTY.
    let build = sb.ost(&["build", "--progress", "plain"]);
    assert!(
        build.status.success(),
        "build failed:\n{}",
        out_text(&build)
    );

    let target = single_target_dir(&sb.work);
    assert!(
        target.join("build.log").is_file(),
        "build should write a build.log"
    );
    let build_dir_id = target.file_name().unwrap().to_string_lossy().into_owned();
    let build_dir = sb.work.join("build").join(&build_dir_id);
    assert!(
        std::fs::read_dir(&build_dir)
            .map(|mut d| d.next().is_some())
            .unwrap_or(false),
        "build/{build_dir_id} should be non-empty"
    );

    // Package: the cpp-library template carries install() rules, so the tree is
    // non-empty and packaging succeeds with a real artifact + manifest.
    let pkg = sb.ost(&["package"]);
    assert!(pkg.status.success(), "package failed:\n{}", out_text(&pkg));
    let dist = sb.work.join("dist");
    let archive = find_first(&dist, "tar.zst");
    assert!(
        archive.is_some(),
        "an archive should be produced under {dist:?}"
    );
    let manifest = find_first(&dist, "manifest.json");
    assert!(
        manifest.is_some(),
        "a manifest.json should accompany the archive"
    );
}

#[test]
fn runtime_free_build_and_test_complete_without_materializing_a_runtime() {
    if let Err(reason) = native_lifecycle_ready() {
        eprintln!("skipping runtime_free_lifecycle: {reason}");
        return;
    }
    let sb = Sandbox::new("runtime-free-lifecycle");
    let init = sb.ost(&["init", "--platform", "cy2026"]);
    assert!(init.status.success(), "init failed:\n{}", out_text(&init));
    let cmake_path = sb.work_file("CMakeLists.txt");
    let mut cmake = std::fs::read_to_string(&cmake_path).unwrap();
    cmake.push_str(
        "\nenable_testing()\nadd_test(NAME runtime-free-smoke COMMAND ${CMAKE_COMMAND} -E true)\n",
    );
    std::fs::write(&cmake_path, cmake).unwrap();

    let build = sb.ost(&["build", "--without-runtime", "--progress", "plain"]);
    assert!(
        build.status.success(),
        "build failed:\n{}",
        out_text(&build)
    );
    let target = single_target_dir(&sb.work);
    assert!(target
        .file_name()
        .unwrap()
        .to_string_lossy()
        .ends_with("-runtime-free"));
    let lock: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(target.join("target.lock.json")).unwrap())
            .unwrap();
    assert_eq!(lock["runtime"]["id"], "none");
    assert_eq!(lock["runtime"]["digest"], "");
    let toolchain = std::fs::read_to_string(target.join("toolchain.cmake")).unwrap();
    assert!(toolchain.contains("Runtime: intentionally omitted"));
    assert!(!toolchain.contains("CMAKE_PREFIX_PATH"));
    assert!(!sb.work_file("strata.lock").exists());
    assert!(
        !sb.home.join("runtimes").exists(),
        "runtime-free build materialized a runtime"
    );

    let test = sb.ost(&["test", "--without-runtime", "--progress", "plain"]);
    assert!(test.status.success(), "test failed:\n{}", out_text(&test));
    let target_id = target.file_name().unwrap();
    assert!(sb
        .work
        .join("build")
        .join(target_id)
        .join(ost_build::TEST_COMPLETION_FILE)
        .is_file());
}

#[test]
fn workspace_test_json_attributes_cases_and_warns_on_an_empty_member() {
    if let Err(reason) = native_lifecycle_ready() {
        eprintln!("skipping workspace_test_attribution: {reason}");
        return;
    }
    let sb = Sandbox::new("workspace-test-attribution");
    let init = sb.ost(&["init", "--platform", "cy2026"]);
    assert!(init.status.success(), "init failed:\n{}", out_text(&init));

    let manifest = sb.work_file("openstrata.toml");
    let mut project = std::fs::read_to_string(&manifest).unwrap();
    project.push_str("\n[workspace]\nmembers = ['.', 'libs/*']\n");
    std::fs::write(&manifest, project).unwrap();

    let root_cmake = sb.work_file("CMakeLists.txt");
    let mut root_source = std::fs::read_to_string(&root_cmake).unwrap();
    root_source.push_str(
        "\nenable_testing()\nadd_test(NAME root-smoke COMMAND ${CMAKE_COMMAND} -E true)\nadd_subdirectory(libs/tested)\nadd_subdirectory(libs/empty)\n",
    );
    std::fs::write(&root_cmake, root_source).unwrap();

    for id in ["tested", "empty"] {
        let member = sb.work_file(&format!("libs/{id}"));
        std::fs::create_dir_all(&member).unwrap();
        std::fs::write(
            member.join("openstrata.library.yaml"),
            format!(
                "schema: openstrata.library/v1alpha1\nlibrary: {{ id: {id}, version: 1.0.0 }}\ncmake: {{ package: {id}, target: '{id}::{id}' }}\n"
            ),
        )
        .unwrap();
        let test = if id == "tested" {
            "add_test(NAME member-smoke COMMAND ${CMAKE_COMMAND} -E true)\n"
        } else {
            ""
        };
        std::fs::write(
            member.join("CMakeLists.txt"),
            format!("cmake_minimum_required(VERSION 3.23)\nproject({id} NONE)\n{test}"),
        )
        .unwrap();
    }

    let build = sb.ost(&["build", "--without-runtime", "--progress", "plain"]);
    assert!(
        build.status.success(),
        "build failed:\n{}",
        out_text(&build)
    );
    let test = sb.ost(&["--json", "test", "--without-runtime"]);
    assert!(test.status.success(), "test failed:\n{}", out_text(&test));
    let value: serde_json::Value = serde_json::from_slice(&test.stdout).unwrap();
    assert_eq!(value["data"]["totals"]["total"], 2);
    assert_eq!(value["data"]["members"]["."], 1);
    assert_eq!(value["data"]["members"]["libs/tested"], 1);
    assert_eq!(value["data"]["members"]["libs/empty"], 0);
    assert_eq!(value["warnings"].as_array().unwrap().len(), 1);
    assert_eq!(value["warnings"][0]["code"], "WORKSPACE_MEMBER_NO_TESTS");

    let target = single_target_dir(&sb.work);
    let target_id = target.file_name().unwrap();
    let completion: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            sb.work
                .join("build")
                .join(target_id)
                .join(ost_build::TEST_COMPLETION_FILE),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(completion["members"], value["data"]["members"]);

    let tested_cmake = sb.work_file("libs/tested/CMakeLists.txt");
    let failing_source = std::fs::read_to_string(&tested_cmake)
        .unwrap()
        .replace("${CMAKE_COMMAND} -E true", "${CMAKE_COMMAND} -E false");
    std::fs::write(&tested_cmake, failing_source).unwrap();
    let rebuild = sb.ost(&["build", "--without-runtime", "--progress", "plain"]);
    assert!(
        rebuild.status.success(),
        "rebuild failed:\n{}",
        out_text(&rebuild)
    );
    let failed = sb.ost(&["--json", "test", "--without-runtime"]);
    assert!(!failed.status.success(), "failing test unexpectedly passed");
    let failed_value: serde_json::Value = serde_json::from_slice(&failed.stdout).unwrap();
    assert_eq!(failed_value["error"]["category"], "external_tool");
    assert_eq!(failed_value["data"]["members"]["libs/empty"], 0);
    assert_eq!(
        failed_value["warnings"][0]["code"],
        "WORKSPACE_MEMBER_NO_TESTS"
    );
}

#[test]
fn library_consumer_allows_runtime_python_without_opening_its_install_prefix() {
    if let Err(reason) = native_lifecycle_ready() {
        assert!(
            std::env::var_os("OST_TEST_REQUIRE_SDK_TOOLS").is_none(),
            "runtime Python consumer CI requires native tools: {reason}"
        );
        eprintln!("skipping library_consumer_python: {reason}");
        return;
    }
    let sb = Sandbox::new("library-consumer-python");
    let Some(python) = ost_build::resolve_python_hints(
        &Utf8PathBuf::from_path_buf(sb.home.clone()).unwrap(),
        None,
    ) else {
        assert!(
            std::env::var_os("OST_TEST_REQUIRE_SDK_TOOLS").is_none(),
            "runtime Python consumer CI requires Python development artifacts"
        );
        eprintln!("skipping library_consumer_python: no Python development artifacts");
        return;
    };
    let init = sb.ost(&["init", "--platform", "cy2026"]);
    assert!(init.status.success(), "{}", out_text(&init));
    let pull = sb.ost(&["--json", "runtime", "pull", "cy2026", "--profile", "usd"]);
    assert!(pull.status.success(), "{}", out_text(&pull));
    let pulled: serde_json::Value = serde_json::from_slice(&pull.stdout).unwrap();
    let runtime = PathBuf::from(pulled["data"]["prefix"].as_str().unwrap());
    // Use the host's available minor so this fixture runs on Linux/macOS as
    // well as Windows. Real runtimes provide this requirement in pxrConfig.
    let pxr = format!(
        "include(CMakeFindDependencyMacro)\nfind_dependency(Python3 \"{}\" EXACT COMPONENTS Development)\nadd_library(gf INTERFACE IMPORTED)\ncmake_path(GET Python3_LIBRARY PARENT_PATH _python_library_dir)\nset_target_properties(gf PROPERTIES INTERFACE_INCLUDE_DIRECTORIES \"${{Python3_INCLUDE_DIRS}}\" INTERFACE_LINK_LIBRARIES Python3::Python INTERFACE_LINK_DIRECTORIES \"${{_python_library_dir}}\")\n",
        python.version,
    );
    std::fs::write(runtime.join("pxrConfig.cmake"), &pxr).unwrap();
    let config_path = sb.work_file("cmake/WorkConfig.cmake.in");
    let config = std::fs::read_to_string(&config_path).unwrap();
    std::fs::write(
        &config_path,
        format!("{config}\ninclude(CMakeFindDependencyMacro)\nfind_dependency(pxr CONFIG)\nset_property(TARGET Work::work APPEND PROPERTY INTERFACE_LINK_LIBRARIES gf)\n"),
    ).unwrap();
    let consumer = sb.ost(&["--json", "library", "verify-consumer", "."]);
    assert!(consumer.status.success(), "{}", out_text(&consumer));
    let value: serde_json::Value = serde_json::from_slice(&consumer.stdout).unwrap();
    assert_eq!(
        value["data"]["runtime_python"]["include_dir"],
        python.include_dir
    );
    assert_eq!(value["data"]["runtime_python"]["library"], python.library);
    assert_eq!(value["data"]["runtime_python"]["version"], python.version);
    assert_eq!(value["data"]["runtime_python"]["source"], "host");
    assert_eq!(value["data"]["closure"].as_array().unwrap().len(), 1);
    assert_eq!(value["data"]["checks"]["link"]["status"], "pass");

    // A sibling of Python's library is not part of its development contract.
    // In particular, resolving /usr/lib/libpython must not allow all /usr/lib.
    let unrelated = Path::new(&python.library)
        .parent()
        .unwrap()
        .join("ost-unrelated-library");
    for (property, path) in [
        ("INTERFACE_LINK_LIBRARIES", unrelated),
        (
            "INTERFACE_INCLUDE_DIRECTORIES",
            Path::new(&python.include_dir)
                .parent()
                .unwrap()
                .to_path_buf(),
        ),
    ] {
        let escaped = format!(
            "{pxr}\nset_property(TARGET gf APPEND PROPERTY {property} \"{}\")\n",
            path.to_string_lossy().replace('\\', "/"),
        );
        std::fs::write(runtime.join("pxrConfig.cmake"), escaped).unwrap();
        let refused = sb.ost(&["--json", "library", "verify-consumer", "."]);
        assert!(
            !refused.status.success(),
            "unrelated Python path passed: {property}"
        );
        let value: serde_json::Value = serde_json::from_slice(&refused.stdout).unwrap();
        assert_eq!(value["error"]["code"], "LIBRARY_CONSUMER_CONFIGURE_FAILED");
        assert!(out_text(&refused).contains("outside the declared closure"));
        assert_eq!(value["data"]["runtime_python"]["library"], python.library);
        assert_eq!(value["data"]["checks"]["link"]["status"], "not-run");
    }
}

#[test]
fn library_consumer_rejects_invalid_host_packages_before_building() {
    let sb = Sandbox::new("library-consumer-host-packages");
    for declaration in ["libx11-dev", "apt:-y", "apt:libxt-dev;id", "unknown:pkg"] {
        let refused = sb.ost(&[
            "library",
            "verify-consumer",
            ".",
            "--host-package",
            declaration,
        ]);
        assert!(!refused.status.success(), "accepted {declaration}");
        assert!(
            out_text(&refused).contains("invalid value"),
            "{}",
            out_text(&refused)
        );
    }
    assert!(sb.ost(&["init", "--platform", "cy2026"]).status.success());
    assert!(sb
        .ost(&["runtime", "pull", "cy2026", "--profile", "usd"])
        .status
        .success());
    let before = snapshot(&sb.work);
    let wrong_manager = if cfg!(target_os = "linux") {
        "brew:libx11"
    } else {
        "apt:libx11-dev"
    };
    let refused = sb.ost(&[
        "library",
        "verify-consumer",
        ".",
        "--host-package",
        wrong_manager,
    ]);
    assert!(!refused.status.success());
    assert!(
        out_text(&refused).contains("does not apply to the runtime target"),
        "{}",
        out_text(&refused)
    );
    assert_eq!(
        snapshot(&sb.work),
        before,
        "invalid declaration started a build"
    );
}

#[test]
#[cfg(target_os = "linux")]
fn library_consumer_allows_declared_host_x11_without_opening_system_prefixes() {
    library_consumer_host_x11(true);
}

#[test]
#[cfg(target_os = "linux")]
fn library_consumer_allows_explicit_host_x11_without_changing_runtime_identity() {
    library_consumer_host_x11(false);
}

#[cfg(target_os = "linux")]
fn library_consumer_host_x11(runtime_declares: bool) {
    if let Err(reason) = native_lifecycle_ready() {
        eprintln!("skipping library_consumer_x11: {reason}");
        return;
    }
    let sb = Sandbox::new("library-consumer-x11");
    let init = sb.ost(&["init", "--platform", "cy2026"]);
    assert!(init.status.success(), "{}", out_text(&init));
    let mut pull_args = vec!["--json", "runtime", "pull", "cy2026", "--profile", "usd"];
    let host_args = [
        "--host-package",
        "apt:libx11-dev",
        "--host-package",
        "apt:libxt-dev",
    ];
    if runtime_declares {
        pull_args.extend(host_args);
    }
    let pull = sb.ost(&pull_args);
    assert!(pull.status.success(), "{}", out_text(&pull));
    let pulled: serde_json::Value = serde_json::from_slice(&pull.stdout).unwrap();
    let runtime = PathBuf::from(pulled["data"]["prefix"].as_str().unwrap());
    let manifest_before = std::fs::read(runtime.join("runtime.json")).unwrap();
    // Model Work -> pxr -> MaterialX -> host X11/Xt using real CMake FindX11,
    // headers and libraries, including Xt's transitive ICE/SM targets.
    let materialx = runtime.join("lib/cmake/MaterialX");
    std::fs::create_dir_all(&materialx).unwrap();
    std::fs::write(materialx.join("MaterialXConfig.cmake"),
        "include(CMakeFindDependencyMacro)\nfind_dependency(X11 REQUIRED COMPONENTS Xt)\nadd_library(MaterialXRenderHw INTERFACE IMPORTED)\nset_property(TARGET MaterialXRenderHw PROPERTY INTERFACE_LINK_LIBRARIES X11::X11 X11::Xt)\n"
    ).unwrap();
    let pxr = "include(CMakeFindDependencyMacro)\nfind_dependency(MaterialX CONFIG)\nadd_library(gf INTERFACE IMPORTED)\nset_property(TARGET gf PROPERTY INTERFACE_LINK_LIBRARIES MaterialXRenderHw)\n";
    std::fs::write(runtime.join("pxrConfig.cmake"), pxr).unwrap();
    let config_path = sb.work_file("cmake/WorkConfig.cmake.in");
    let config = format!("{}\ninclude(CMakeFindDependencyMacro)\nfind_dependency(pxr CONFIG)\nset_property(TARGET Work::work APPEND PROPERTY INTERFACE_LINK_LIBRARIES gf)\n",
        std::fs::read_to_string(&config_path).unwrap());
    std::fs::write(&config_path, &config).unwrap();
    let mut consumer_args = vec!["--json", "library", "verify-consumer", "."];
    if !runtime_declares {
        // A legacy runtime's empty declaration must not enable any host search.
        // One package is insufficient; the pair is the bounded X11 contract.
        for extra in [&[][..], &host_args[..2]] {
            let refused = sb.ost(&[consumer_args.as_slice(), extra].concat());
            assert!(!refused.status.success(), "undeclared X11 passed");
            let failed: serde_json::Value = serde_json::from_slice(&refused.stdout).unwrap();
            assert_eq!(failed["error"]["code"], "LIBRARY_CONSUMER_CONFIGURE_FAILED");
            assert!(failed["data"]["runtime_host_paths"]
                .as_array()
                .unwrap()
                .is_empty());
        }
        consumer_args.extend(host_args);
        // Duplicate declarations normalize without affecting the runtime.
        consumer_args.extend(&host_args[..2]);
    }
    let consumer = sb.ost(&consumer_args);
    assert!(consumer.status.success(), "{}", out_text(&consumer));
    let value: serde_json::Value = serde_json::from_slice(&consumer.stdout).unwrap();
    assert_eq!(
        value["data"]["runtime_host_requirements"]
            .as_array()
            .unwrap()
            .len(),
        if runtime_declares { 2 } else { 0 }
    );
    assert_eq!(
        value["data"]["consumer_host_requirements"]
            .as_array()
            .unwrap()
            .len(),
        if runtime_declares { 0 } else { 2 }
    );
    let paths = value["data"]["runtime_host_paths"].as_array().unwrap();
    assert!(paths
        .iter()
        .any(|path| path["owner"] == "X11::Xt.IMPORTED_LOCATION"));
    let include = paths
        .iter()
        .find(|path| path["owner"] == "X11::X11.INTERFACE_INCLUDE_DIRECTORIES")
        .unwrap()["path"]
        .as_str()
        .unwrap();
    assert_eq!(value["data"]["checks"]["link"]["status"], "pass");

    for extra in [
        // The same system header root is not allowed on a library target.
        format!("set_property(TARGET gf APPEND PROPERTY INTERFACE_INCLUDE_DIRECTORIES \"{include}\")"),
        // Neither siblings of X11's library nor new X11 target paths qualify.
        "set_property(TARGET X11::X11 APPEND PROPERTY INTERFACE_LINK_LIBRARIES /usr/lib/ost-unrelated-library)".into(),
        "set_property(TARGET X11::X11 APPEND PROPERTY INTERFACE_INCLUDE_DIRECTORIES /usr)".into(),
    ] {
        std::fs::write(runtime.join("pxrConfig.cmake"), format!("{pxr}\n{extra}\n")).unwrap();
        let refused = sb.ost(&consumer_args);
        assert!(!refused.status.success(), "escaped host path passed: {extra}");
        let failed: serde_json::Value = serde_json::from_slice(&refused.stdout).unwrap();
        assert_eq!(failed["error"]["code"], "LIBRARY_CONSUMER_CONFIGURE_FAILED");
        let diagnostic = failed["data"]["checks"]["configure"]["stderr"]
            .as_str().unwrap().split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(diagnostic.contains("outside the declared closure"), "{diagnostic}");
        assert!(!failed["data"]["runtime_host_paths"].as_array().unwrap().is_empty());
    }
    std::fs::write(runtime.join("pxrConfig.cmake"), pxr).unwrap();
    let ambient = sb.work_file("ambient");
    std::fs::create_dir_all(ambient.join("lib/cmake/Undeclared")).unwrap();
    std::fs::write(
        ambient.join("lib/cmake/Undeclared/UndeclaredConfig.cmake"),
        "# must not be loaded\n",
    )
    .unwrap();
    std::fs::write(
        &config_path,
        format!(
            "{config}\nset(CMAKE_SYSTEM_PREFIX_PATH \"{}\")\nfind_dependency(Undeclared CONFIG)\n",
            ambient.display()
        ),
    )
    .unwrap();
    let refused = sb.ost(&consumer_args);
    assert!(!refused.status.success(), "ambient system package passed");
    assert!(
        out_text(&refused).contains("Undeclared"),
        "{}",
        out_text(&refused)
    );
    assert_eq!(
        std::fs::read(runtime.join("runtime.json")).unwrap(),
        manifest_before
    );
}

#[test]
fn library_consumer_allows_selected_runtime_and_rejects_ambient_packages() {
    if let Err(reason) = native_lifecycle_ready() {
        eprintln!("skipping library_consumer_runtime: {reason}");
        return;
    }
    let sb = Sandbox::new("library-consumer-runtime");
    let init = sb.ost(&["init", "--platform", "cy2026"]);
    assert!(init.status.success(), "{}", out_text(&init));
    let pull = sb.ost(&["--json", "runtime", "pull", "cy2026", "--profile", "usd"]);
    assert!(pull.status.success(), "{}", out_text(&pull));
    let pulled: serde_json::Value = serde_json::from_slice(&pull.stdout).unwrap();
    let runtime = PathBuf::from(pulled["data"]["prefix"].as_str().unwrap());
    let runtime_path = runtime.to_string_lossy().replace('\\', "/");
    std::fs::create_dir_all(runtime.join("include/pxr")).unwrap();
    std::fs::write(runtime.join("include/pxr/probe.h"), "#pragma once\n").unwrap();
    let pxr_dir = runtime.join("lib/cmake/pxr");
    std::fs::create_dir_all(&pxr_dir).unwrap();
    let pxr_config = pxr_dir.join("pxrConfig.cmake");
    let loader_variable = match std::env::consts::OS {
        "windows" => "PATH",
        "macos" => "DYLD_LIBRARY_PATH",
        _ => "LD_LIBRARY_PATH",
    };
    std::fs::write(
        &pxr_config,
        format!(
            "string(FIND \"$ENV{{{loader_variable}}}\" \"{runtime_path}/lib\" _runtime_loader_path)\nif(_runtime_loader_path EQUAL -1)\n  message(FATAL_ERROR \"selected runtime loader path is missing\")\nendif()\nadd_library(gf INTERFACE IMPORTED)\nset_target_properties(gf PROPERTIES INTERFACE_INCLUDE_DIRECTORIES \"{runtime_path}/include\")\n"
        ),
    )
    .unwrap();
    let config_path = sb.work_file("cmake/WorkConfig.cmake.in");
    let config = std::fs::read_to_string(&config_path).unwrap();
    let config = format!(
        "{config}\ninclude(CMakeFindDependencyMacro)\nfind_dependency(pxr CONFIG)\nset_property(TARGET Work::work APPEND PROPERTY INTERFACE_LINK_LIBRARIES gf)\n"
    );
    std::fs::write(&config_path, &config).unwrap();

    let consumer = sb.ost(&["--json", "library", "verify-consumer", "."]);
    assert!(consumer.status.success(), "{}", out_text(&consumer));
    let value: serde_json::Value = serde_json::from_slice(&consumer.stdout).unwrap();
    assert_eq!(value["data"]["runtime_prefix"], runtime.to_str().unwrap());
    assert_eq!(value["data"]["closure"].as_array().unwrap().len(), 1);

    // A runtime config must not expose a path outside the allowed prefixes.
    let ambient = sb.work_file("ambient");
    std::fs::create_dir_all(ambient.join("include")).unwrap();
    let ambient_path = ambient.to_string_lossy().replace('\\', "/");
    let valid_pxr = std::fs::read_to_string(&pxr_config).unwrap();
    std::fs::write(
        &pxr_config,
        valid_pxr.replace(
            &format!("{runtime_path}/include"),
            &format!("{ambient_path}/include"),
        ),
    )
    .unwrap();
    let escaped = sb.ost(&["--json", "library", "verify-consumer", "."]);
    assert!(!escaped.status.success(), "escaped runtime target passed");
    assert!(
        out_text(&escaped).contains("outside the declared closure"),
        "{}",
        out_text(&escaped)
    );

    // Ambient package hints still cannot satisfy a missing runtime dependency.
    let ambient_pxr = ambient.join("lib/cmake/pxr");
    std::fs::create_dir_all(&ambient_pxr).unwrap();
    std::fs::write(ambient_pxr.join("pxrConfig.cmake"), valid_pxr).unwrap();
    std::fs::remove_file(&pxr_config).unwrap();
    let refused = sb.ost_env(
        &["--json", "library", "verify-consumer", "."],
        &[
            ("CMAKE_PREFIX_PATH", ambient.to_str().unwrap()),
            ("pxr_DIR", ambient_pxr.to_str().unwrap()),
        ],
    );
    assert!(!refused.status.success(), "ambient pxr package passed");
    let value: serde_json::Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert_eq!(value["error"]["code"], "LIBRARY_CONSUMER_CONFIGURE_FAILED");
}

#[test]
fn library_scoped_build_test_package_uses_only_its_install_tree() {
    if let Err(reason) = native_lifecycle_ready() {
        eprintln!("skipping library_scoped_lifecycle: {reason}");
        return;
    }
    let sb = Sandbox::new("library-scoped-lifecycle");
    init_and_pull(&sb);

    let cmake_path = sb.work_file("CMakeLists.txt");
    let mut cmake = std::fs::read_to_string(&cmake_path).unwrap();
    cmake.push_str(
        "\nenable_testing()\nadd_test(NAME library-managed-smoke COMMAND ${CMAKE_COMMAND} -E true)\n",
    );
    std::fs::write(&cmake_path, cmake).unwrap();

    let descriptor_path = sb.work_file("openstrata.library.yaml");
    let descriptor = std::fs::read_to_string(&descriptor_path).unwrap();
    let missing_runtime = descriptor.replace(
        "  directories: [bin, lib]",
        &format!(
            "  directories: [bin, lib]\n  required_files:\n    {}: [bin/missing-runtime{}]",
            std::env::consts::OS,
            std::env::consts::DLL_SUFFIX
        ),
    );
    assert_ne!(missing_runtime, descriptor);
    std::fs::write(&descriptor_path, missing_runtime).unwrap();
    let missing_build = sb.ost(&["--json", "library", "build", "."]);
    assert!(
        !missing_build.status.success(),
        "{}",
        out_text(&missing_build)
    );
    let missing: serde_json::Value =
        serde_json::from_slice(&missing_build.stdout).unwrap_or_else(|error| {
            panic!(
                "library build JSON is invalid: {error}\n{}",
                out_text(&missing_build)
            )
        });
    assert_eq!(missing["error"]["code"], "LIBRARY_RUNTIME_FILE_MISSING");
    std::fs::write(&descriptor_path, &descriptor).unwrap();

    let build = sb.ost(&["library", "build", "."]);
    assert!(
        build.status.success(),
        "library build failed:\n{}",
        out_text(&build)
    );
    let target = single_target_dir(&sb.work);
    let record_path = target.join("library-build.json");
    let record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&record_path).unwrap()).unwrap();
    assert_eq!(record["schema"], "openstrata.library-build/v1");
    assert_eq!(record["library"]["id"], "work");
    let prefix = PathBuf::from(record["install_prefix"].as_str().unwrap());
    assert!(prefix.is_dir(), "isolated install prefix is missing");

    let no_match = sb.ost(&[
        "library",
        "test",
        ".",
        "--filter",
        "definitely-no-such-test",
    ]);
    assert!(
        !no_match.status.success(),
        "an empty filtered run must fail:\n{}",
        out_text(&no_match)
    );
    assert!(
        out_text(&no_match).contains("no tests ran"),
        "empty test diagnostic should be actionable:\n{}",
        out_text(&no_match)
    );
    assert!(
        !target.join("library-test.json").exists(),
        "an empty test run must not publish success evidence"
    );

    let test = sb.ost(&["library", "test", "."]);
    assert!(
        test.status.success(),
        "library test failed:\n{}",
        out_text(&test)
    );
    assert!(target.join("library-test.json").is_file());

    let consumer = sb.ost(&["--json", "library", "verify-consumer", "."]);
    assert!(
        consumer.status.success(),
        "installed consumer verification failed:\n{}",
        out_text(&consumer)
    );
    let consumer_value: serde_json::Value = serde_json::from_slice(&consumer.stdout)
        .unwrap_or_else(|error| {
            panic!("consumer JSON is invalid: {error}\n{}", out_text(&consumer))
        });
    assert_eq!(
        consumer_value["data"]["schema"],
        "openstrata.library-consumer-verification/v1alpha1"
    );
    assert_eq!(
        consumer_value["data"]["checks"]["configure"]["status"],
        "pass"
    );
    assert_eq!(consumer_value["data"]["checks"]["link"]["status"], "pass");
    assert!(target.join("consumer/library-consumer.json").is_file());

    let descriptor = std::fs::read_to_string(&descriptor_path).unwrap();
    let missing_target = descriptor.replace(
        "exported_targets: [Work::work]",
        "exported_targets: [Work::work, Missing::target]",
    );
    assert_ne!(
        missing_target, descriptor,
        "template package contract changed"
    );
    std::fs::write(&descriptor_path, missing_target).unwrap();
    let refused_consumer = sb.ost(&["--json", "library", "verify-consumer", "."]);
    assert!(
        !refused_consumer.status.success(),
        "missing exported target must fail consumer verification"
    );
    let refused_value: serde_json::Value = serde_json::from_slice(&refused_consumer.stdout)
        .unwrap_or_else(|error| {
            panic!(
                "consumer error JSON is invalid: {error}\n{}",
                out_text(&refused_consumer)
            )
        });
    assert_eq!(
        refused_value["error"]["code"],
        "LIBRARY_CONSUMER_CONFIGURE_FAILED"
    );
    assert_eq!(refused_value["data"]["checks"]["link"]["status"], "not-run");
    std::fs::write(&descriptor_path, &descriptor).unwrap();

    let mut relocated = record.clone();
    relocated["build_dir"] = serde_json::Value::String(
        sb.work_file("foreign-build-tree")
            .to_string_lossy()
            .into_owned(),
    );
    std::fs::write(&record_path, serde_json::to_vec_pretty(&relocated).unwrap()).unwrap();
    let refused = sb.ost(&["library", "package", "."]);
    assert!(
        !refused.status.success(),
        "a relocated build record must not package:\n{}",
        out_text(&refused)
    );
    assert!(
        out_text(&refused).contains("no longer matches"),
        "relocated evidence diagnostic should be actionable:\n{}",
        out_text(&refused)
    );
    std::fs::write(&record_path, serde_json::to_vec_pretty(&record).unwrap()).unwrap();

    let package = sb.ost(&["--json", "library", "package", "."]);
    assert!(
        package.status.success(),
        "library package failed:\n{}",
        out_text(&package)
    );
    let value: serde_json::Value = serde_json::from_slice(&package.stdout).unwrap();
    let archive = PathBuf::from(value["data"]["archive"].as_str().unwrap());
    assert!(archive.is_file());
    assert!(
        archive
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("work-0.1.0-"),
        "archive should be descriptor-named: {}",
        archive.display()
    );
    let manifest = find_first(&sb.work.join("dist/work"), "manifest.json").unwrap();
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(manifest).unwrap()).unwrap();
    assert_eq!(manifest["component"]["kind"], "library");
    assert_eq!(
        manifest["component"]["descriptor"],
        "openstrata.library.yaml"
    );

    let installed = prefix.join(
        snapshot(&prefix)
            .into_keys()
            .next()
            .expect("library install contains at least one file"),
    );
    std::fs::write(&installed, b"changed after managed build").unwrap();
    let refused = sb.ost(&["library", "package", "."]);
    assert!(
        !refused.status.success(),
        "modified install tree must not package:\n{}",
        out_text(&refused)
    );
    assert!(
        out_text(&refused).contains("no longer matches"),
        "drift diagnostic should be actionable:\n{}",
        out_text(&refused)
    );
}

#[test]
fn library_scopes_separate_build_test_and_installed_consumer_closures() {
    if let Err(reason) = native_lifecycle_ready() {
        eprintln!("skipping library_scopes: {reason}");
        return;
    }
    fn write_library(sb: &Sandbox, directory: &str, id: &str, requires: &str, configure: &str) {
        let root = sb.work_file(directory);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("openstrata.library.yaml"), format!(
            "schema: openstrata.library/v1alpha1\nlibrary: {{ id: {id}, version: 1.0.0 }}\ncmake: {{ package: {id}, target: '{id}::{id}' }}\npackage: {{ standalone: true, aggregate_member: false }}\npackage_contract:\n  package_name: {id}\n  exported_targets: ['{id}::{id}']\n{requires}"
        )).unwrap();
        std::fs::write(
            root.join(format!("{id}Config.cmake")),
            format!("add_library({id}::{id} INTERFACE IMPORTED)\n"),
        )
        .unwrap();
        std::fs::write(root.join("CMakeLists.txt"), format!(
            "cmake_minimum_required(VERSION 3.23)\nproject({id} NONE)\n{configure}\ninstall(FILES {id}Config.cmake DESTINATION lib/cmake/{id})\n"
        )).unwrap();
    }
    let sb = Sandbox::new("library-scopes");
    init_and_pull(&sb);
    // Publish an independent external test dependency before declaring the
    // workspace members, so it is resolved solely through its artifact pin.
    write_library(&sb, "producer", "externalTest", "", "");
    let built = sb.ost(&["library", "build", "producer"]);
    assert!(built.status.success(), "{}", out_text(&built));
    let packaged = sb.ost(&["--json", "library", "package", "producer"]);
    assert!(packaged.status.success(), "{}", out_text(&packaged));
    let value: serde_json::Value = serde_json::from_slice(&packaged.stdout).unwrap();
    let archive = PathBuf::from(value["data"]["archive"].as_str().unwrap());
    let imported = sb.ost(&[
        "artifact",
        "import",
        archive.parent().unwrap().to_str().unwrap(),
    ]);
    assert!(imported.status.success(), "{}", out_text(&imported));
    let pin = value["data"]["archive_digest"].as_str().unwrap();
    std::fs::remove_file(sb.work_file("producer/openstrata.library.yaml")).unwrap();
    let project = sb.work_file("openstrata.toml");
    let source = std::fs::read_to_string(&project).unwrap();
    std::fs::write(
        &project,
        format!("{source}\n[workspace]\nmembers = ['.', 'libs/*']\n"),
    )
    .unwrap();
    write_library(&sb, "libs/runtime", "runtime", "", "");
    write_library(&sb, "libs/builddep", "builddep", "", "");
    // A prerequisite's test-only artifact is deliberately unavailable. It must
    // never be materialized while building that prerequisite for another root.
    write_library(&sb, "libs/test", "test", &format!(
        "requires:\n  test_libraries:\n    - id: unavailable\n      version: '1.0.0'\n      artifact: {{ digest: 'sha256:{}' }}\n", "cd".repeat(32)
    ), "if(BUILD_TESTING)\n  message(FATAL_ERROR \"prerequisite testing must be disabled\")\nendif()");
    write_library(&sb, "libs/adapter", "adapter", &format!(
        "requires:\n  libraries: [{{ id: runtime, version: '1.0.0' }}]\n  build_libraries: [{{ id: builddep, version: '1.0.0' }}]\n  test_libraries:\n    - {{ id: test, version: '1.0.0' }}\n    - id: externalTest\n      version: '1.0.0'\n      artifact: {{ digest: '{pin}' }}\n"
    ), "find_package(runtime CONFIG REQUIRED)\nfind_package(builddep CONFIG REQUIRED)\nif(BUILD_TESTING)\n  find_package(test CONFIG REQUIRED)\n  find_package(externalTest CONFIG REQUIRED)\n  enable_testing()\n  add_test(NAME scoped-test COMMAND ${CMAKE_COMMAND} -P ${CMAKE_CURRENT_SOURCE_DIR}/test-env.cmake)\nendif()");
    std::fs::write(sb.work_file("libs/adapter/test-env.cmake"),
        "find_file(EXTERNAL_TEST_CONFIG externalTestConfig.cmake PATH_SUFFIXES lib/cmake/externalTest REQUIRED)\nfind_file(LOCAL_TEST_CONFIG testConfig.cmake PATH_SUFFIXES lib/cmake/test REQUIRED)\n"
    ).unwrap();
    write_library(
        &sb,
        "libs/app",
        "app",
        "requires:\n  libraries: [{ id: adapter, version: '1.0.0' }]\n",
        "find_package(adapter CONFIG REQUIRED)",
    );

    let build = sb.ost(&["library", "build", "libs/adapter"]);
    assert!(build.status.success(), "{}", out_text(&build));
    let test = sb.ost(&["library", "test", "libs/adapter"]);
    assert!(test.status.success(), "{}", out_text(&test));
    let adapter_target = single_target_dir(&sb.work_file("libs/adapter"));
    let record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(adapter_target.join("library-build.json")).unwrap())
            .unwrap();
    assert_eq!(record["test_dependencies"][0]["id"], "test");
    assert_eq!(
        record["test_external_dependencies"][0]["archive_digest"],
        pin
    );
    let package = sb.ost(&["--json", "library", "package", "libs/adapter"]);
    assert!(package.status.success(), "{}", out_text(&package));
    let value: serde_json::Value = serde_json::from_slice(&package.stdout).unwrap();
    assert_eq!(value["data"]["dependencies"].as_array().unwrap().len(), 1);
    assert_eq!(value["data"]["dependencies"][0]["id"], "runtime");
    assert_eq!(
        value["data"]["external_dependencies"],
        serde_json::json!([])
    );
    let archive = PathBuf::from(value["data"]["archive"].as_str().unwrap());
    let manifest: serde_json::Value = serde_json::from_slice(
        &std::fs::read(archive.parent().unwrap().join("manifest.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        manifest["component"]["requires"].as_array().unwrap().len(),
        1
    );
    assert_eq!(
        manifest["provenance"]["build_dependencies"]["libraries"][0]["id"],
        "builddep"
    );
    assert!(!manifest.to_string().contains("externalTest"));

    // Test dependency drift invalidates a test run but not distribution.
    let test_target = single_target_dir(&sb.work_file("libs/test"));
    let test_prefix = test_target.join("library-prefix/lib/cmake/test/testConfig.cmake");
    std::fs::write(&test_prefix, "# drift\n").unwrap();
    let stale_test = sb.ost(&["library", "test", "libs/adapter"]);
    assert!(!stale_test.status.success(), "stale test dependency passed");
    let package = sb.ost(&["library", "package", "libs/adapter"]);
    assert!(package.status.success(), "{}", out_text(&package));

    let app = sb.ost(&["library", "build", "libs/app"]);
    assert!(app.status.success(), "{}", out_text(&app));
    let record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(adapter_target.join("library-build.json")).unwrap())
            .unwrap();
    assert_eq!(record["tests_enabled"], false);
    assert!(record["test_dependencies"].is_null());
    let consumer = sb.ost(&["--json", "library", "verify-consumer", "libs/adapter"]);
    assert!(consumer.status.success(), "{}", out_text(&consumer));
    let value: serde_json::Value = serde_json::from_slice(&consumer.stdout).unwrap();
    let closure = value["data"]["closure"].as_array().unwrap();
    assert_eq!(closure.len(), 2);
    assert!(closure.iter().any(|entry| entry["id"] == "runtime"));
    assert!(closure.iter().all(|entry| entry["id"] != "builddep"
        && entry["id"] != "test"
        && entry["id"] != "externalTest"));
}

#[test]
fn non_leaf_library_build_resolves_cmake_package_and_packages_only_primary() {
    if let Err(reason) = native_lifecycle_ready() {
        eprintln!("skipping non_leaf_library_lifecycle: {reason}");
        return;
    }
    let sb = Sandbox::new("non-leaf-library-lifecycle");
    init_and_pull(&sb);
    let project = sb.work_file("openstrata.toml");
    let mut project_source = std::fs::read_to_string(&project).unwrap();
    project_source.push_str("\n[workspace]\nmembers = ['.', 'libs/*']\n");
    std::fs::write(&project, project_source).unwrap();

    let base = sb.work_file("libs/base");
    std::fs::create_dir_all(&base).unwrap();
    std::fs::write(
        base.join("openstrata.library.yaml"),
        "schema: openstrata.library/v1alpha1\nlibrary: { id: base, version: 1.0.0 }\ncmake: { package: base, target: 'base::base' }\n",
    )
    .unwrap();
    std::fs::write(base.join("base.cpp"), "int base_value() { return 41; }\n").unwrap();
    std::fs::write(
        base.join("baseConfig.cmake"),
        "include(\"${CMAKE_CURRENT_LIST_DIR}/baseTargets.cmake\")\n",
    )
    .unwrap();
    std::fs::write(
        base.join("CMakeLists.txt"),
        "cmake_minimum_required(VERSION 3.23)\nproject(base LANGUAGES CXX)\nset(CMAKE_WINDOWS_EXPORT_ALL_SYMBOLS ON)\nadd_library(base SHARED base.cpp)\ninstall(TARGETS base EXPORT baseTargets RUNTIME DESTINATION bin LIBRARY DESTINATION lib ARCHIVE DESTINATION lib)\ninstall(EXPORT baseTargets NAMESPACE base:: DESTINATION lib/cmake/base)\ninstall(FILES baseConfig.cmake DESTINATION lib/cmake/base)\n",
    )
    .unwrap();

    let adapter = sb.work_file("libs/adapter");
    std::fs::create_dir_all(&adapter).unwrap();
    std::fs::write(
        adapter.join("openstrata.library.yaml"),
        "schema: openstrata.library/v1alpha1\nlibrary: { id: adapter, version: 1.0.0 }\ncmake: { package: adapter, target: 'adapter::adapter' }\nrequires:\n  libraries:\n    - { id: base, version: '>=1.0,<2.0' }\n",
    )
    .unwrap();
    std::fs::write(
        adapter.join("adapter.cpp"),
        "extern int base_value(); int adapter_value() { return base_value() + 1; }\n",
    )
    .unwrap();
    std::fs::write(
        adapter.join("smoke.cpp"),
        "extern int adapter_value(); int main() { return adapter_value() == 42 ? 0 : 1; }\n",
    )
    .unwrap();
    std::fs::write(
        adapter.join("adapterConfig.cmake"),
        "include(CMakeFindDependencyMacro)\nfind_dependency(base CONFIG)\ninclude(\"${CMAKE_CURRENT_LIST_DIR}/adapterTargets.cmake\")\n",
    )
    .unwrap();
    std::fs::write(
        adapter.join("CMakeLists.txt"),
        "cmake_minimum_required(VERSION 3.23)\nproject(adapter LANGUAGES CXX)\nset(CMAKE_WINDOWS_EXPORT_ALL_SYMBOLS ON)\nfind_package(base CONFIG REQUIRED)\nadd_library(adapter SHARED adapter.cpp)\ntarget_link_libraries(adapter PRIVATE base::base)\nadd_executable(adapter_smoke smoke.cpp)\ntarget_link_libraries(adapter_smoke PRIVATE adapter)\nenable_testing()\nadd_test(NAME adapter-runtime-closure COMMAND adapter_smoke)\ninstall(TARGETS adapter EXPORT adapterTargets RUNTIME DESTINATION bin LIBRARY DESTINATION lib ARCHIVE DESTINATION lib)\ninstall(EXPORT adapterTargets NAMESPACE adapter:: DESTINATION lib/cmake/adapter)\ninstall(FILES adapterConfig.cmake DESTINATION lib/cmake/adapter)\n",
    )
    .unwrap();

    let build = sb.ost(&["library", "build", "libs/adapter"]);
    assert!(
        build.status.success(),
        "non-leaf build failed:\n{}",
        out_text(&build)
    );
    let adapter_target = single_target_dir(&adapter);
    let adapter_record: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(adapter_target.join("library-build.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(adapter_record["dependencies"][0]["id"], "base");
    assert_eq!(adapter_record["dependencies"][0]["version"], "1.0.0");
    assert!(adapter_record["dependencies"][0]["build_record_sha256"]
        .as_str()
        .map(|digest| digest.strip_prefix("sha256:").unwrap_or(digest))
        .is_some_and(|digest| digest.len() == 64 && digest.chars().all(|c| c.is_ascii_hexdigit())));

    let test = sb.ost(&["library", "test", "libs/adapter"]);
    assert!(
        test.status.success(),
        "non-leaf test failed:\n{}",
        out_text(&test)
    );
    assert!(adapter_target.join("library-test.json").is_file());

    let package = sb.ost(&["library", "package", "libs/adapter"]);
    assert!(
        package.status.success(),
        "non-leaf package failed:\n{}",
        out_text(&package)
    );
    let manifest = find_first(&adapter.join("dist"), "manifest.json").unwrap();
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(manifest).unwrap()).unwrap();
    assert_eq!(
        manifest["component"]["dependencies"]["libraries"][0]["id"],
        "base"
    );
    let packaged_paths = manifest["files"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|file| file["path"].as_str())
        .collect::<Vec<_>>();
    assert!(
        packaged_paths.iter().any(|path| path.contains("adapter")),
        "adapter payload missing: {packaged_paths:?}"
    );
    assert!(
        packaged_paths.iter().all(|path| {
            Utf8PathBuf::from(*path)
                .file_name()
                .is_none_or(|name| !name.to_ascii_lowercase().contains("base"))
        }),
        "dependency payload leaked into adapter artifact: {packaged_paths:?}"
    );
}

#[test]
fn multi_config_package_uses_the_completed_configuration_and_generator() {
    if let Err(reason) = native_lifecycle_ready() {
        eprintln!("skipping multi_config_package: {reason}");
        return;
    }
    let sb = Sandbox::new("multi-config-package");
    init_and_pull(&sb);

    let build = sb.ost(&[
        "build",
        "--generator",
        "Ninja Multi-Config",
        "--config",
        "Debug",
        "--progress",
        "plain",
    ]);
    assert!(
        build.status.success(),
        "multi-config build failed:\n{}",
        out_text(&build)
    );

    let package = sb.ost(&["package"]);
    assert!(
        package.status.success(),
        "multi-config package failed:\n{}",
        out_text(&package)
    );
    let manifest_path =
        find_first(&sb.work.join("dist"), "manifest.json").expect("package manifest");
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(manifest_path).unwrap()).unwrap();
    assert_eq!(manifest["provenance"]["generator"], "Ninja Multi-Config");
}

#[test]
fn renderer_template_scaffolds_one_project_and_a_strict_manifest() {
    let sb = Sandbox::new("renderer-template");
    let init = sb.ost(&[
        "--json",
        "init",
        "--platform",
        "cy2026",
        "--template",
        "renderer",
        "--name",
        "sample-renderer",
    ]);
    assert!(init.status.success(), "init failed:\n{}", out_text(&init));
    let output: serde_json::Value = serde_json::from_slice(&init.stdout).unwrap();
    assert_eq!(output["data"]["template"], "renderer");

    for path in [
        "openstrata.renderer.yaml",
        "core/render-world/CMakeLists.txt",
        "core/render-extraction/CMakeLists.txt",
        "backend/vulkan/CMakeLists.txt",
        "adapters/headless/CMakeLists.txt",
        "validation/CMakeLists.txt",
    ] {
        assert!(
            sb.work_file(path).is_file(),
            "missing renderer output {path}"
        );
    }

    let source = std::fs::read_to_string(sb.work_file("openstrata.renderer.yaml")).unwrap();
    let manifest = ost_manifest::RendererManifest::parse(&source).unwrap();
    assert_eq!(manifest.renderer.name, "sample-renderer");
    assert_eq!(
        manifest.composition.units["core"],
        "sample-renderer-render-core"
    );
    assert!(manifest
        .validation
        .assertions
        .iter()
        .any(|id| id == "renderer.render_product.color"));

    // Internal packs are target boundaries in one project, not generated
    // workspace package descriptors.
    assert!(!sb.work_file("openstrata.library.yaml").exists());
    assert!(!sb.work_file("openstrata.plugin.yaml").exists());
}

#[test]
fn renderer_attach_session_records_external_unverified_origin() {
    let sb = Sandbox::new("renderer-attach-session");
    let init = sb.ost(&[
        "init",
        "--platform",
        "cy2026",
        "--template",
        "renderer",
        "--name",
        "sample-renderer",
    ]);
    assert!(init.status.success(), "init failed:\n{}", out_text(&init));

    let root = camino::Utf8Path::from_path(sb.work.as_path()).unwrap();
    let manifest = ost_manifest::RendererManifest::load(root).unwrap();
    let report_path = sb.work_file("build/external/renderer-report.json");
    std::fs::create_dir_all(report_path.parent().unwrap()).unwrap();
    let checks = manifest
        .validation
        .assertions
        .iter()
        .take(1)
        .map(|id| serde_json::json!({ "id": id, "status": "pass" }))
        .collect::<Vec<_>>();
    std::fs::write(
        &report_path,
        serde_json::to_string_pretty(&serde_json::json!({
            "schema": "openstrata.renderer-report/v1alpha1",
            "renderer": { "name": "sample-renderer" },
            "checks": checks,
        }))
        .unwrap(),
    )
    .unwrap();

    let attach = sb.ost(&[
        "--json",
        "renderer",
        "attach-session",
        "build/external/renderer-report.json",
        "--target",
        "external-release",
        "--started-unix",
        "100",
        "--completed-unix",
        "120",
        "--outcome",
        "success",
        "--session-id",
        "external-run-1",
    ]);
    assert!(
        attach.status.success(),
        "attach failed:\n{}",
        out_text(&attach)
    );
    let output: serde_json::Value = serde_json::from_slice(&attach.stdout).unwrap();
    assert_eq!(output["data"]["verification"], "external-unverified");

    let report = ost_manifest::RendererReport::load(
        camino::Utf8Path::from_path(report_path.as_path()).unwrap(),
    )
    .unwrap();
    report.validate_overlay_against(&manifest).unwrap();
    let producer = report.producer.as_ref().unwrap();
    assert_eq!(producer.id, "external-run-1");
    assert_eq!(producer.kind, "external-unverified");
    assert!(report
        .checks
        .iter()
        .all(|check| check.producer.as_deref() == Some("external-run-1")));

    let reattach = sb.ost(&[
        "renderer",
        "attach-session",
        "build/external/renderer-report.json",
        "--target",
        "external-release",
        "--started-unix",
        "200",
        "--completed-unix",
        "220",
        "--outcome",
        "success",
    ]);
    assert!(!reattach.status.success());
    assert!(out_text(&reattach).contains("already carries producer provenance"));

    // A failed/incomplete producer may have stranded a PASS before it died.
    // Attaching that outcome must persist the truth, then normal evidence
    // validation refuses the PASS because its owner never completed.
    let incomplete_path = sb.work_file("build/external/renderer-incomplete-report.json");
    std::fs::write(
        &incomplete_path,
        serde_json::to_string_pretty(&serde_json::json!({
            "schema": "openstrata.renderer-report/v1alpha1",
            "renderer": { "name": "sample-renderer" },
            "checks": [{
                "id": manifest.validation.assertions[0].clone(),
                "status": "pass",
            }],
        }))
        .unwrap(),
    )
    .unwrap();
    let incomplete = sb.ost(&[
        "renderer",
        "attach-session",
        "build/external/renderer-incomplete-report.json",
        "--target",
        "external-release",
        "--started-unix",
        "300",
        "--outcome",
        "incomplete",
    ]);
    assert!(
        incomplete.status.success(),
        "incomplete attach failed:\n{}",
        out_text(&incomplete)
    );
    let report = ost_manifest::RendererReport::load(
        camino::Utf8Path::from_path(incomplete_path.as_path()).unwrap(),
    )
    .unwrap();
    report
        .validate_overlay_structure_against(&manifest)
        .unwrap();
    assert!(report
        .validate_overlay_against(&manifest)
        .unwrap_err()
        .to_string()
        .contains("never completed"));
}

#[test]
fn renderer_managed_build_and_test_stamp_the_owning_sessions() {
    if let Err(reason) = native_lifecycle_ready() {
        eprintln!("skipping renderer managed session lifecycle: {reason}");
        return;
    }
    let sb = Sandbox::new("renderer-managed-session");
    let init = sb.ost(&[
        "init",
        "--platform",
        "cy2026",
        "--template",
        "renderer",
        "--name",
        "sample-renderer",
    ]);
    assert!(init.status.success(), "init failed:\n{}", out_text(&init));
    let pull = sb.ost(&["runtime", "pull", "cy2026", "--profile", "core"]);
    assert!(pull.status.success(), "pull failed:\n{}", out_text(&pull));

    let build = sb.ost(&["build", "--progress", "plain"]);
    assert!(
        build.status.success(),
        "renderer build failed:\n{}",
        out_text(&build)
    );
    let target = single_target_dir(&sb.work);
    let id = target.file_name().unwrap().to_string_lossy().into_owned();
    let report_path = sb.work.join("build").join(&id).join("renderer-report.json");
    let report = ost_manifest::RendererReport::load(
        camino::Utf8Path::from_path(report_path.as_path()).unwrap(),
    )
    .unwrap();
    let build_producer = report.producer.as_ref().expect("managed build producer");
    assert_eq!(build_producer.kind, "ost-build");
    assert_eq!(build_producer.target, id);
    assert!(build_producer.can_assert_pass());
    let completion: ost_build::BuildCompletion = serde_json::from_str(
        &std::fs::read_to_string(
            sb.work
                .join("build")
                .join(&id)
                .join(ost_build::BUILD_COMPLETION_FILE),
        )
        .unwrap(),
    )
    .unwrap();
    let binding = completion
        .renderer_reports
        .iter()
        .find(|binding| binding.path == "renderer-report.json")
        .expect("managed build completion binds the primary renderer report");
    assert_eq!(binding.session, build_producer.id);
    assert_eq!(
        binding.sha256,
        ost_core::digest::sha256_hex(&std::fs::read(&report_path).unwrap())
    );

    let pristine_report = std::fs::read(&report_path).unwrap();
    for _ in 0..2 {
        let incremental = sb.ost(&["build", "--progress", "plain"]);
        assert!(incremental.status.success(), "{}", out_text(&incremental));
        assert_eq!(std::fs::read(&report_path).unwrap(), pristine_report);
        let validate = sb.ost(&["--json", "validate"]);
        assert!(validate.status.success(), "{}", out_text(&validate));
    }
    let validate = sb.ost(&["--json", "validate"]);
    assert!(
        validate.status.success(),
        "bound renderer evidence should validate:\n{}",
        out_text(&validate)
    );
    let mut copied_or_stale = pristine_report.clone();
    copied_or_stale.extend_from_slice(b"\n");
    std::fs::write(&report_path, copied_or_stale).unwrap();
    let stale = sb.ost(&["--json", "validate"]);
    assert!(
        !stale.status.success(),
        "renderer report bytes not bound by completion must fail validation"
    );
    assert!(
        out_text(&stale).contains("does not match managed producer"),
        "{}",
        out_text(&stale)
    );
    std::fs::write(&report_path, &pristine_report).unwrap();

    // A prior completion from another configuration cannot carry evidence
    // forward even when the report itself has not changed.
    let completion_path = report_path
        .parent()
        .unwrap()
        .join(ost_build::BUILD_COMPLETION_FILE);
    let completion_bytes = std::fs::read(&completion_path).unwrap();
    let mut incompatible: ost_build::BuildCompletion =
        serde_json::from_slice(&completion_bytes).unwrap();
    incompatible.intent.cache.insert(
        "CMAKE_BUILD_TYPE".into(),
        ost_build::CMakeCacheEntry::string("Debug"),
    );
    std::fs::write(&completion_path, incompatible.to_json().unwrap()).unwrap();
    let incremental = sb.ost(&["build", "--progress", "plain"]);
    assert!(incremental.status.success(), "{}", out_text(&incremental));
    let validate = sb.ost(&["--json", "validate"]);
    assert!(!validate.status.success());
    assert!(out_text(&validate).contains("does not bind renderer report"));
    std::fs::write(&completion_path, &completion_bytes).unwrap();

    // Bytes modified before the incremental build must not be adopted as its
    // evidence, even when the build itself succeeds without rewriting them.
    let mut tampered = std::fs::read(&report_path).unwrap();
    tampered.extend_from_slice(b"\n");
    std::fs::write(&report_path, tampered).unwrap();
    let incremental = sb.ost(&["build", "--progress", "plain"]);
    assert!(incremental.status.success(), "{}", out_text(&incremental));
    let validate = sb.ost(&["--json", "validate"]);
    assert!(!validate.status.success());
    assert!(out_text(&validate).contains("does not bind renderer report"));

    std::fs::write(&report_path, &pristine_report).unwrap();
    std::fs::write(&completion_path, &completion_bytes).unwrap();

    let test = sb.ost(&["test", "--progress", "plain"]);
    assert!(
        test.status.success(),
        "renderer test failed:\n{}",
        out_text(&test)
    );
    let test_report_path = sb
        .work
        .join("build")
        .join(&id)
        .join("renderer-ctest-report.json");
    let report = ost_manifest::RendererReport::load(
        camino::Utf8Path::from_path(test_report_path.as_path()).unwrap(),
    )
    .unwrap();
    let test_producer = report.producer.as_ref().expect("managed test producer");
    assert_eq!(test_producer.kind, "ost-test");
    assert_eq!(test_producer.target, id);
    assert!(test_producer.can_assert_pass());
    assert_ne!(build_producer.id, test_producer.id);
    let test_completion: ost_build::TestCompletion = serde_json::from_str(
        &std::fs::read_to_string(
            sb.work
                .join("build")
                .join(&id)
                .join(ost_build::TEST_COMPLETION_FILE),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(test_completion.renderer_reports.iter().any(|binding| {
        binding.path == "renderer-ctest-report.json" && binding.session == test_producer.id
    }));
    let primary = ost_manifest::RendererReport::load(
        camino::Utf8Path::from_path(report_path.as_path()).unwrap(),
    )
    .unwrap();
    let installed = primary
        .checks
        .iter()
        .find(|check| check.id == "renderer.install_tree")
        .unwrap();
    assert_eq!(installed.status, ost_manifest::RendererCheckStatus::Pass);
    assert!(installed.detail.is_none());
    assert_eq!(primary.producer.as_ref().unwrap().id, test_producer.id);
    let before_test: ost_manifest::RendererReport =
        serde_json::from_slice(&pristine_report).unwrap();
    for original in &before_test.checks {
        if original.id != "renderer.install_tree" {
            let after = primary
                .checks
                .iter()
                .find(|check| check.id == original.id)
                .unwrap();
            assert_eq!(after.status, original.status, "{} changed", original.id);
            assert_eq!(
                after.detail, original.detail,
                "{} detail changed",
                original.id
            );
        }
    }
    assert!(test_completion.renderer_reports.iter().any(|binding| {
        binding.path == "renderer-report.json" && binding.session == test_producer.id
    }));
    // Re-run in parallel mode to exercise idempotence and serial report writes.
    let repeated = sb.ost_env(
        &["test", "--progress", "plain"],
        &[("CTEST_PARALLEL_LEVEL", "4")],
    );
    assert!(repeated.status.success(), "{}", out_text(&repeated));
    let incremental = sb.ost(&["build", "--progress", "plain"]);
    assert!(incremental.status.success(), "{}", out_text(&incremental));
    let validate = sb.ost(&["--json", "validate"]);
    assert!(validate.status.success(), "{}", out_text(&validate));

    let validated: serde_json::Value = serde_json::from_slice(&validate.stdout).unwrap();
    let installed = validated["data"]["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["name"] == "renderer.install_tree")
        .unwrap();
    assert_eq!(installed["status"], "pass", "{validated}");

    // A later failed install must not be published as new successful evidence.
    let recover = sb.ost(&["test", "--progress", "plain"]);
    assert!(recover.status.success(), "{}", out_text(&recover));
    let successful_report = std::fs::read(&report_path).unwrap();
    let install_script = report_path.parent().unwrap().join("cmake_install.cmake");
    std::fs::write(
        &install_script,
        "message(FATAL_ERROR \"injected install failure\")\n",
    )
    .unwrap();
    let failed = sb.ost(&["test", "--progress", "plain"]);
    assert!(!failed.status.success(), "{}", out_text(&failed));
    assert!(out_text(&failed).contains("injected install failure"));
    assert_eq!(std::fs::read(&report_path).unwrap(), successful_report);
    let invalid = sb.ost(&["--json", "validate"]);
    assert!(!invalid.status.success(), "{}", out_text(&invalid));
}

#[test]
fn renderer_failed_build_replaces_stale_success_provenance() {
    if let Err(reason) = native_lifecycle_ready() {
        eprintln!("skipping renderer failed-build provenance: {reason}");
        return;
    }
    let sb = Sandbox::new("renderer-failed-build-session");
    let init = sb.ost(&[
        "init",
        "--platform",
        "cy2026",
        "--template",
        "renderer",
        "--name",
        "sample-renderer",
    ]);
    assert!(init.status.success(), "init failed:\n{}", out_text(&init));
    let cmake_path = sb.work_file("CMakeLists.txt");
    let cmake = disable_sample_renderer_vulkan(std::fs::read_to_string(&cmake_path).unwrap());
    std::fs::write(
        &cmake_path,
        format!(
            r#"{cmake}

add_custom_target(fail-after-renderer ALL
  COMMAND "${{CMAKE_COMMAND}}" -E false
  DEPENDS sample-renderer-headless)
"#,
        ),
    )
    .unwrap();
    let pull = sb.ost(&["runtime", "pull", "cy2026", "--profile", "core"]);
    assert!(pull.status.success(), "pull failed:\n{}", out_text(&pull));

    let build = sb.ost(&["build", "--progress", "plain"]);
    assert!(!build.status.success(), "build unexpectedly succeeded");
    let target = single_target_dir(&sb.work);
    let id = target.file_name().unwrap().to_string_lossy().into_owned();
    let report_path = sb.work.join("build").join(&id).join("renderer-report.json");
    let report = ost_manifest::RendererReport::load(
        camino::Utf8Path::from_path(report_path.as_path()).unwrap(),
    )
    .unwrap();
    let producer = report.producer.as_ref().expect("failed build producer");
    assert_eq!(producer.kind, "ost-build");
    assert_eq!(producer.outcome, ost_manifest::SessionOutcome::Failure);
    assert!(producer.completed_unix.is_some());
    let root = camino::Utf8Path::from_path(sb.work.as_path()).unwrap();
    let manifest = ost_manifest::RendererManifest::load(root).unwrap();
    assert!(report
        .validate_against(&manifest)
        .unwrap_err()
        .to_string()
        .contains("failed"));
}

#[test]
fn renderer_test_timeout_replaces_stale_success_provenance() {
    if let Err(reason) = native_lifecycle_ready() {
        eprintln!("skipping renderer timed-out test provenance: {reason}");
        return;
    }
    let sb = Sandbox::new("renderer-test-timeout-session");
    let init = sb.ost(&[
        "init",
        "--platform",
        "cy2026",
        "--template",
        "renderer",
        "--name",
        "sample-renderer",
    ]);
    assert!(init.status.success(), "init failed:\n{}", out_text(&init));
    std::fs::write(
        sb.work_file("touch-renderer-report.cmake"),
        "file(APPEND \"${REPORT}\" \"\\n\")\n",
    )
    .unwrap();
    let cmake_path = sb.work_file("CMakeLists.txt");
    let cmake = disable_sample_renderer_vulkan(std::fs::read_to_string(&cmake_path).unwrap());
    std::fs::write(
        &cmake_path,
        format!(
            r#"{cmake}

if(BUILD_TESTING)
  add_test(NAME provenance-touch
    COMMAND "${{CMAKE_COMMAND}}"
      "-DREPORT=${{CMAKE_BINARY_DIR}}/renderer-report.json"
      -P "${{CMAKE_SOURCE_DIR}}/touch-renderer-report.cmake")
  add_test(NAME provenance-hang
    COMMAND "${{CMAKE_COMMAND}}" -E sleep 30)
  set_tests_properties(provenance-hang PROPERTIES DEPENDS provenance-touch)
endif()
"#,
        ),
    )
    .unwrap();
    let pull = sb.ost(&["runtime", "pull", "cy2026", "--profile", "core"]);
    assert!(pull.status.success(), "pull failed:\n{}", out_text(&pull));
    let build = sb.ost(&["build", "--progress", "plain"]);
    assert!(
        build.status.success(),
        "renderer build failed:\n{}",
        out_text(&build)
    );

    let test = sb.ost(&[
        "test",
        "--filter",
        "^provenance-",
        "--timeout",
        "1",
        "--test-timeout",
        "30",
        "--progress",
        "plain",
    ]);
    assert!(!test.status.success(), "timed test unexpectedly succeeded");
    assert!(out_text(&test).contains("timed out"), "{}", out_text(&test));

    let target = single_target_dir(&sb.work);
    let id = target.file_name().unwrap().to_string_lossy().into_owned();
    let report_path = sb.work.join("build").join(&id).join("renderer-report.json");
    let report = ost_manifest::RendererReport::load(
        camino::Utf8Path::from_path(report_path.as_path()).unwrap(),
    )
    .unwrap();
    let producer = report.producer.as_ref().expect("timed-out test producer");
    assert_eq!(producer.kind, "ost-test");
    assert_eq!(producer.outcome, ost_manifest::SessionOutcome::Incomplete);
    assert!(producer.completed_unix.is_none());
    let root = camino::Utf8Path::from_path(sb.work.as_path()).unwrap();
    let manifest = ost_manifest::RendererManifest::load(root).unwrap();
    assert!(report
        .validate_against(&manifest)
        .unwrap_err()
        .to_string()
        .contains("never completed"));
}

#[test]
fn renderer_adopt_is_dry_run_first_and_idempotent() {
    let sb = Sandbox::new("renderer-adopt");
    std::fs::write(
        sb.work_file("CMakeLists.txt"),
        r#"cmake_minimum_required(VERSION 3.24)
project(hdExisting)
add_library(existing-core INTERFACE)
add_library(existing-extraction INTERFACE)
add_library(existing-vulkan INTERFACE)
add_executable(existing-headless main.cpp)
add_library(hdExisting MODULE adapter.cpp)
"#,
    )
    .unwrap();

    let args = [
        "renderer",
        "adopt",
        "--name",
        "hdExisting",
        "--core",
        "existing-core",
        "--extraction",
        "existing-extraction",
        "--backend",
        "vulkan=existing-vulkan",
        "--headless",
        "existing-headless",
        "--hydra2",
        "hdExisting",
        "--platform",
        "cy2026",
    ];
    let dry = sb.ost(&args);
    assert!(dry.status.success(), "dry run failed:\n{}", out_text(&dry));
    assert!(!sb.work_file("openstrata.toml").exists());
    assert!(!sb.work_file("openstrata.renderer.yaml").exists());

    let mut write_args = args.to_vec();
    write_args.push("--write");
    let write = sb.ost(&write_args);
    assert!(
        write.status.success(),
        "adoption write failed:\n{}",
        out_text(&write)
    );
    let manifest = ost_manifest::RendererManifest::load(
        camino::Utf8Path::from_path(sb.work.as_path()).unwrap(),
    )
    .unwrap();
    assert_eq!(manifest.composition.units["core"], "existing-core");
    assert_eq!(manifest.composition.adapters["hydra2"], "hdExisting");
    assert!(sb.work_file("openstrata.renderer-adoption.json").is_file());
    assert!(!sb.work_file("openstrata.scaffold.yaml").exists());

    let rerun = sb.ost(&write_args);
    assert!(
        rerun.status.success(),
        "idempotent rerun failed:\n{}",
        out_text(&rerun)
    );
}

#[test]
fn validate_surfaces_renderer_pass_fail_skip_evidence() {
    let sb = Sandbox::new("renderer-validate");
    let init = sb.ost(&[
        "init",
        "--platform",
        "cy2026",
        "--template",
        "renderer",
        "--name",
        "sample-renderer",
    ]);
    assert!(init.status.success(), "init failed:\n{}", out_text(&init));
    let project = std::fs::read_to_string(sb.work_file("openstrata.toml")).unwrap();
    assert!(project.contains("profile = \"core\""));
    let pull = sb.ost(&["runtime", "pull", "cy2026", "--profile", "core"]);
    assert!(pull.status.success(), "pull failed:\n{}", out_text(&pull));
    let configure = sb.ost(&["configure"]);
    assert!(
        configure.status.success(),
        "configure failed:\n{}",
        out_text(&configure)
    );

    let target = single_target_dir(&sb.work);
    let id = target.file_name().unwrap().to_string_lossy().into_owned();
    let build = sb.work.join("build").join(&id);
    std::fs::create_dir_all(&build).unwrap();
    let lock: ost_build::TargetLock =
        serde_json::from_str(&std::fs::read_to_string(target.join("target.lock.json")).unwrap())
            .unwrap();
    let completion = ost_build::BuildCompletion::from_lock(
        &lock,
        ost_build::BuildProjectIdentity {
            name: "sample-renderer".into(),
            version: "0.1.0".into(),
        },
        format!("build/{}", lock.target),
        ost_build::BuildIntent::default(),
        1,
    );
    std::fs::write(
        build.join(ost_build::BUILD_COMPLETION_FILE),
        completion.to_json().unwrap(),
    )
    .unwrap();
    std::fs::write(
        build.join("renderer-report.json"),
        r#"{
          "schema":"openstrata.renderer-report/v1alpha1",
          "renderer":{"name":"sample-renderer"},
          "producer":{"id":"headless-1","kind":"renderer-harness",
                      "target":"sample-renderer-headless",
                      "started_unix":1750000000,"completed_unix":1750000030,
                      "outcome":"success"},
          "checks":[
            {"id":"renderer.core.boundary","status":"pass"},
            {"id":"renderer.backend.capability","status":"skip","detail":"GPU unavailable"},
            {"id":"renderer.gpu.frame","status":"skip","detail":"GPU unavailable"},
            {"id":"renderer.validation.messages","status":"skip","detail":"validation layer unavailable"},
            {"id":"renderer.render_product.color","status":"skip","detail":"GPU frame skipped"},
            {"id":"renderer.render_product.depth","status":"skip","detail":"GPU frame skipped"},
            {"id":"renderer.frame.persistence","status":"skip","detail":"GPU frame skipped"},
            {"id":"renderer.install_tree","status":"pass"},
            {"id":"renderer.plugin.discovery","status":"skip","detail":"Hydra adapter disabled"},
            {"id":"renderer.delegate.creation","status":"skip","detail":"Hydra adapter disabled"},
            {"id":"renderer.render_buffer.cpu","status":"skip","detail":"Hydra adapter disabled"},
            {"id":"renderer.host.first_frame","status":"skip","detail":"usdview unavailable"},
            {"id":"renderer.host.stable_update","status":"skip","detail":"usdview unavailable"}
          ]
        }"#,
    )
    .unwrap();

    let validate = sb.ost(&["--json", "validate"]);
    assert!(
        validate.status.success(),
        "validate failed:\n{}",
        out_text(&validate)
    );
    let output: serde_json::Value = serde_json::from_slice(&validate.stdout).unwrap();
    let checks = output["data"]["checks"].as_array().unwrap();
    assert!(checks
        .iter()
        .any(|check| { check["name"] == "renderer-manifest" && check["status"] == "pass" }));
    assert!(checks.iter().any(|check| {
        check["name"] == "renderer.backend.capability" && check["status"] == "skip"
    }));
    assert!(checks
        .iter()
        .any(|check| { check["name"] == "renderer.install_tree" && check["status"] == "pass" }));
    // Every assertion names the producer session behind it, rather than
    // presenting the report as one anonymous verdict.
    assert!(
        checks.iter().any(|check| {
            check["name"] == "renderer.install_tree"
                && check["detail"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("producer headless-1")
        }),
        "a surfaced check must name its producer: {checks:#?}"
    );

    assert!(checks
        .iter()
        .filter(|check| check["name"].as_str().unwrap().starts_with("renderer."))
        .all(|check| check["producer_kind"] == "renderer-harness"
            && check["verification_class"] == "unbound"));
    assert!(checks
        .iter()
        .any(|check| check["name"] == "renderer-evidence-binding" && check["status"] == "warn"));
    let strict = sb.ost(&["--json", "validate", "--strict-renderer-evidence"]);
    assert!(
        !strict.status.success(),
        "unbound primary evidence must fail strict validation"
    );
    let strict: serde_json::Value = serde_json::from_slice(&strict.stdout).unwrap();
    assert!(strict["data"]["checks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|check| check["name"] == "renderer-evidence-binding" && check["status"] == "fail"));
    let human = sb.ost(&["validate"]);
    assert!(out_text(&human).contains("renderer-harness, unbound"));
    assert!(out_text(&human).contains("[WARN]"));

    let external_dir = format!("build/{id}");
    let external = sb.ost(&["--json", "validate", "--build-dir", &external_dir]);
    assert!(
        external.status.success(),
        "external evidence validation failed:\n{}",
        out_text(&external)
    );
    let output: serde_json::Value = serde_json::from_slice(&external.stdout).unwrap();
    let checks = output["data"]["checks"].as_array().unwrap();
    assert!(checks
        .iter()
        .any(|check| check["name"] == "built" && check["status"] == "skip"));
    assert!(checks
        .iter()
        .any(|check| check["name"] == "external-build" && check["status"] == "pass"));

    // The same report with its producer session stripped is what a pre-v0.18.0
    // harness writes, and the shape the hdMerlin defect took: PASSes nothing
    // stands behind. `ost validate` must refuse it rather than surface them.
    let report_path = build.join("renderer-report.json");
    let report = std::fs::read_to_string(&report_path).unwrap();
    let mut stripped: serde_json::Value = serde_json::from_str(&report).unwrap();
    stripped.as_object_mut().unwrap().remove("producer");
    std::fs::write(&report_path, serde_json::to_string(&stripped).unwrap()).unwrap();

    let unowned = sb.ost(&["--json", "validate"]);
    assert!(
        !unowned.status.success(),
        "an unowned PASS must not validate:\n{}",
        out_text(&unowned)
    );
    let output: serde_json::Value = serde_json::from_slice(&unowned.stdout).unwrap();
    let checks = output["data"]["checks"].as_array().unwrap();
    let evidence = checks
        .iter()
        .find(|check| check["name"] == "renderer-evidence")
        .expect("renderer-evidence check");
    assert_eq!(evidence["status"], "fail");
    assert!(
        evidence["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("records no producer session"),
        "the refusal must name the missing producer: {evidence:#?}"
    );
}

#[test]
fn validate_rejects_a_partial_build_directory() {
    let sb = Sandbox::new("partial-build");
    init_and_pull(&sb);
    let configure = sb.ost(&["configure"]);
    assert!(
        configure.status.success(),
        "configure failed:\n{}",
        out_text(&configure)
    );

    let target = single_target_dir(&sb.work);
    let id = target.file_name().unwrap().to_string_lossy().into_owned();
    let build = sb.work.join("build").join(id);
    std::fs::create_dir_all(&build).unwrap();
    std::fs::write(build.join("CMakeCache.txt"), "partial configure\n").unwrap();

    let validate = sb.ost(&["--json", "validate"]);
    assert!(
        !validate.status.success(),
        "a partial directory must not pass validation"
    );
    let output: serde_json::Value = serde_json::from_slice(&validate.stdout).unwrap();
    let checks = output["data"]["checks"].as_array().unwrap();
    assert!(checks
        .iter()
        .any(|check| check["name"] == "built" && check["status"] == "fail"));
}

#[test]
fn build_failure_names_the_phase_and_log() {
    if let Err(reason) = native_lifecycle_ready() {
        eprintln!("skipping build_failure: {reason}");
        return;
    }
    let sb = Sandbox::new("build-failure");
    init_and_pull(&sb);

    // Break the scaffolded source so the build (not configure) phase fails.
    let src = find_first(&sb.work.join("src"), ".cpp").expect("a template .cpp source");
    std::fs::write(&src, "this is not valid c++ @@@\n").unwrap();

    let out = sb.ost(&["build", "--progress", "plain"]);
    assert!(!out.status.success(), "a broken source must fail the build");
    let text = out_text(&out);
    assert!(
        text.contains("status=failed"),
        "should report a failed phase:\n{text}"
    );
    assert!(
        text.contains("build.log"),
        "should point at the build log:\n{text}"
    );
    let lease_path = single_target_dir(&sb.work).join(TARGET_LEASE_FILE);
    assert!(
        lease_is_unowned(&lease_path),
        "a handled build failure must release its target lease"
    );
}

#[test]
fn plugin_build_failure_carries_the_phase_in_json() {
    if let Err(reason) = native_lifecycle_ready() {
        eprintln!("skipping plugin_build_failure phase test: {reason}");
        return;
    }
    let sb = Sandbox::new("plugin-build-phase");
    init_and_pull(&sb);
    let new = sb.ost(&[
        "plugin",
        "new",
        "usd-fileformat",
        "toy",
        "--extension",
        "toy",
    ]);
    assert!(
        new.status.success(),
        "plugin new failed:\n{}",
        out_text(&new)
    );

    // A plugin build against the mock runtime deterministically fails at the
    // configure phase: the mock provides no real pxrConfig for `find_package(pxr)`.
    // That is enough to prove the failure is phase-attributed in the JSON envelope.
    let out = sb.ost(&[
        "--json",
        "plugin",
        "build",
        "toy",
        "--target",
        "cy2026",
        "--profile",
        "usd",
    ]);
    assert!(
        !out.status.success(),
        "a plugin build on a mock runtime must fail"
    );
    // The child's build output shares stdout with the envelope, so scan for the
    // phase-attributed error fields rather than parsing one JSON document.
    let text = out_text(&out);
    assert!(
        text.contains("\"phase\": \"configure\""),
        "the build failure should attribute the configure phase:\n{text}"
    );
    assert!(
        text.contains("\"code\": \"EXTERNAL_TOOL_FAILED\""),
        "a failed build tool is an external-tool failure:\n{text}"
    );
}

#[test]
fn generated_plugin_scaffolds_and_inspects() {
    let sb = Sandbox::new("plugin-scaffold");
    init_and_pull(&sb);

    // Scaffold a file-format plugin bundle inside the project.
    let new = sb.ost(&[
        "plugin",
        "new",
        "usd-fileformat",
        "toy",
        "--extension",
        "toy",
    ]);
    assert!(
        new.status.success(),
        "plugin new failed:\n{}",
        out_text(&new)
    );
    let bundle = sb.work.join("toy");
    assert!(
        bundle.join("openstrata.plugin.yaml").is_file(),
        "the bundle should carry its plugin manifest"
    );
    assert!(
        bundle.join("cmake/OpenStrataPlugin.cmake").is_file(),
        "the bundle should carry its self-contained CMake helper"
    );

    // Inspect is a static Level 0 report. A freshly scaffolded bundle legitimately
    // fails the *one* check that needs a built `.so` — so assert the structural
    // checks pass rather than the overall exit code (no compiler in CI).
    let inspect = sb.ost(&["plugin", "inspect", "toy"]);
    let text = out_text(&inspect);
    assert!(
        text.contains("[PASS] L0 bundle.manifest"),
        "manifest should validate:\n{text}"
    );
    assert!(
        text.contains("[PASS] L0 bundle.plug_info"),
        "plugInfo.json should validate:\n{text}"
    );
    assert!(
        text.contains("plugin.shared_library"),
        "inspect should report the (not-yet-built) shared library:\n{text}"
    );
    assert!(
        text.contains("license: Apache-2.0"),
        "inspect should surface the scaffolded plugin's license:\n{text}"
    );

    let package = sb.ost(&["plugin", "package", "toy"]);
    assert_eq!(
        package.status.code(),
        Some(5),
        "unbuilt plugin package should fail validation:\n{}",
        out_text(&package)
    );
    assert!(
        out_text(&package).contains("did not pass static packaging validation"),
        "package failure should be actionable:\n{}",
        out_text(&package)
    );

    let lib = bundle.join("lib");
    std::fs::create_dir_all(&lib).unwrap();
    std::fs::write(
        lib.join(format!("libToyFileFormat{}", std::env::consts::DLL_SUFFIX)),
        b"fake shared library for static package validation",
    )
    .unwrap();
    // A source L5 oracle is verification content, not merely a neighboring
    // developer file: packaging must preserve and bind it to the fixture.
    std::fs::write(
        bundle.join("tests/fixtures/basic.toy.golden.usda"),
        b"#usda 1.0\n",
    )
    .unwrap();
    let package = sb.ost(&["plugin", "package", "toy"]);
    assert!(
        package.status.success(),
        "plugin package failed:\n{}",
        out_text(&package)
    );
    let dist = bundle.join("dist");
    assert!(
        find_first(&dist, "tar.zst").is_some(),
        "plugin package should write an archive under dist/"
    );
    let manifest = find_first(&dist, "manifest.json").expect("plugin manifest exists");
    let manifest_text = std::fs::read_to_string(manifest).unwrap();
    let manifest_value: serde_json::Value = serde_json::from_str(&manifest_text).unwrap();
    assert!(manifest_text.contains("\"kind\": \"openstrata.plugin-bundle\""));
    assert!(manifest_text.contains("\"cxx_abi\""));
    assert!(
        manifest_text.contains("openstrata.scaffold.yaml"),
        "package should preserve deterministic scaffold provenance:\n{manifest_text}"
    );
    assert!(
        manifest_text.contains("\"license\": \"Apache-2.0\""),
        "package manifest should record the plugin license:\n{manifest_text}"
    );
    assert_eq!(
        manifest_value["verification"]["schema"],
        "openstrata.plugin-verification/v1alpha1"
    );
    assert_eq!(
        manifest_value["verification"]["contract"],
        "openstrata.verification.json"
    );
    assert_eq!(manifest_value["verification"]["roundtrip_oracles"], 1);
    assert_eq!(
        manifest_value["provenance"]["build_outputs"]["status"],
        "untracked"
    );
    assert_eq!(
        manifest_value["provenance"]["build_outputs"]["origin"],
        "external-or-unmanaged"
    );
    let golden_file = manifest_value["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["path"] == "tests/fixtures/basic.toy.golden.usda")
        .expect("the adjacent golden must be archived and hashed");
    let contract_file = manifest_value["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["path"] == "openstrata.verification.json")
        .expect("the versioned verification contract must be archived");
    assert!(contract_file["sha256"]
        .as_str()
        .unwrap()
        .starts_with("sha256:"));
    let contract_path = find_first(&bundle.join(".strata"), "openstrata.verification.json")
        .expect("package stage carries the verification contract");
    let contract: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(contract_path).unwrap()).unwrap();
    assert_eq!(
        contract["roundtrip"][0]["fixture"],
        "tests/fixtures/basic.toy"
    );
    assert_eq!(
        contract["roundtrip"][0]["oracle"],
        "tests/fixtures/basic.toy.golden.usda"
    );
    assert_eq!(
        contract["roundtrip"][0]["oracle_sha256"],
        golden_file["sha256"]
    );
    assert!(find_first(&dist, "SHA256SUMS").is_some());
}

#[test]
fn generated_usdview_addon_inspects_without_a_shared_library() {
    let sb = Sandbox::new("usdview-scaffold");
    let new = sb.ost(&[
        "--json",
        "plugin",
        "new",
        "usdview-plugin",
        "stage-runner",
        "--dir",
        "stage-runner",
    ]);
    assert!(
        new.status.success(),
        "plugin new failed:\n{}",
        out_text(&new)
    );

    let bundle = sb.work.join("stage-runner");
    assert!(bundle.join("python/stageRunner/__init__.py").is_file());
    let plug_info: serde_json::Value =
        serde_json::from_slice(&std::fs::read(bundle.join("plugin/plugInfo.json")).unwrap())
            .unwrap();
    assert_eq!(plug_info["Plugins"][0]["Name"], "stageRunner");
    assert!(plug_info["Plugins"][0]["Info"]["Types"]
        .get("stageRunner.StageRunnerPluginContainer")
        .is_some());

    let inspect = sb.ost(&["--json", "plugin", "inspect", "stage-runner"]);
    assert!(
        inspect.status.success(),
        "plugin inspect failed:\n{}",
        out_text(&inspect)
    );
    let report: serde_json::Value = serde_json::from_slice(&inspect.stdout).unwrap();
    let diagnostics = report["data"]["diagnostics"].as_array().unwrap();
    assert!(diagnostics.iter().any(|diagnostic| {
        diagnostic["id"] == "host.usdview.registration" && diagnostic["status"] == "pass"
    }));
    assert!(diagnostics.iter().any(|diagnostic| {
        diagnostic["id"] == "plugin.shared_library" && diagnostic["status"] == "skip"
    }));

    let view = sb.ost(&[
        "--json",
        "plugin",
        "view",
        "stage-runner",
        "tests/fixtures/basic.usda",
        "--target",
        "cy2026",
        "--profile",
        "usd",
    ]);
    assert!(
        !view.status.success(),
        "usd profile unexpectedly supplied usdview"
    );
    assert!(
        out_text(&view).contains("PROFILE_CAPABILITY_UNSATISFIED"),
        "explicit usd profile should be rejected:\n{}",
        out_text(&view)
    );

    // The host add-on also constrains the session when a schema is primary.
    let schema = sb.ost(&[
        "plugin",
        "new",
        "usd-schema",
        "runner-schema",
        "--dir",
        "runner-schema",
    ]);
    assert!(
        schema.status.success(),
        "schema scaffold failed:\n{}",
        out_text(&schema)
    );
    let composed_view = sb.ost(&[
        "--json",
        "plugin",
        "view",
        "runner-schema",
        "tests/fixtures/basic.usda",
        "--with",
        "stage-runner",
        "--target",
        "cy2026",
        "--profile",
        "usd",
    ]);
    assert!(
        out_text(&composed_view).contains("PROFILE_CAPABILITY_UNSATISFIED"),
        "composed add-on should also require usdview:\n{}",
        out_text(&composed_view)
    );
}

#[test]
fn plugin_package_rejects_a_runtime_that_differs_from_strata_lock() {
    let sb = Sandbox::new("package-runtime-lock");
    init_and_pull(&sb);
    let new = sb.ost(&[
        "plugin",
        "new",
        "usd-fileformat",
        "toy",
        "--extension",
        "toy",
    ]);
    assert!(new.status.success(), "{}", out_text(&new));
    let bundle = sb.work.join("toy");
    std::fs::create_dir_all(bundle.join("lib")).unwrap();
    std::fs::write(
        bundle
            .join("lib")
            .join(format!("libToyFileFormat{}", std::env::consts::DLL_SUFFIX)),
        b"fake shared library for static package validation",
    )
    .unwrap();

    let lock = sb.ost(&["lock"]);
    assert!(lock.status.success(), "{}", out_text(&lock));
    let lock_path = sb.work_file("strata.lock");
    let mut document: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&lock_path).unwrap()).unwrap();
    assert_eq!(document["runtime"]["source"], "mock");
    document["runtime"]["digest"] = format!("sha256:{}", "ab".repeat(32)).into();
    document["runtime"]["source"] = "artifact".into();
    std::fs::write(&lock_path, serde_json::to_string_pretty(&document).unwrap()).unwrap();

    let package = sb.ost(&["--json", "plugin", "package", "toy"]);
    assert_eq!(package.status.code(), Some(5), "{}", out_text(&package));
    let error: serde_json::Value = serde_json::from_slice(&package.stdout).unwrap();
    assert_eq!(error["error"]["code"], "PACKAGE_RUNTIME_LOCK_MISMATCH");
    let message = error["error"]["message"].as_str().unwrap();
    assert!(message.contains("source mock"), "{message}");
    assert!(message.contains("source artifact"), "{message}");
    assert!(message.contains("sha256:"), "{message}");
}

#[test]
fn plugin_package_refuses_overwritten_managed_outputs_without_an_explicit_override() {
    let sb = Sandbox::new("plugin-output-provenance");
    init_and_pull(&sb);
    let scaffold = sb.ost(&[
        "plugin",
        "new",
        "usd-fileformat",
        "toy",
        "--extension",
        "toy",
    ]);
    assert!(scaffold.status.success(), "{}", out_text(&scaffold));
    let configured = sb.ost(&["configure"]);
    assert!(configured.status.success(), "{}", out_text(&configured));

    let bundle = sb.work_file("toy");
    let library_relative = format!("lib/libToyFileFormat{}", std::env::consts::DLL_SUFFIX);
    let library = bundle.join(&library_relative);
    std::fs::create_dir_all(library.parent().unwrap()).unwrap();
    std::fs::write(&library, b"managed build bytes").unwrap();

    // The project target lock carries the same selected target/runtime identity
    // a successful `ost plugin build` writes into the bundle target state.
    let project_target = single_target_dir(&sb.work);
    let target_id = project_target.file_name().unwrap().to_string_lossy();
    let lock: ost_build::TargetLock = serde_json::from_str(
        &std::fs::read_to_string(project_target.join("target.lock.json")).unwrap(),
    )
    .unwrap();
    let bundle_target = bundle.join(".strata/targets").join(target_id.as_ref());
    let bundle_build = bundle.join("build").join(target_id.as_ref());
    std::fs::create_dir_all(&bundle_target).unwrap();
    std::fs::create_dir_all(&bundle_build).unwrap();
    std::fs::write(
        bundle_target.join("target.lock.json"),
        lock.to_json().unwrap(),
    )
    .unwrap();
    let mut intent = ost_build::BuildIntent::default();
    intent.cache.insert(
        "CMAKE_BUILD_TYPE".into(),
        ost_build::CMakeCacheEntry::string("Release"),
    );
    let completion = ost_build::BuildCompletion::from_lock(
        &lock,
        ost_build::BuildProjectIdentity {
            name: "toy".into(),
            version: "0.1.0".into(),
        },
        format!("build/{target_id}"),
        intent,
        1,
    )
    .with_outputs(vec![
        managed_build_output(&bundle, &library_relative),
        managed_build_output(&bundle, "plugin/resources/toy/plugInfo.json"),
        managed_build_output(&bundle, "plugin/resources/toy/plugInfo.json.in"),
    ]);
    std::fs::write(
        bundle_build.join(ost_build::BUILD_COMPLETION_FILE),
        completion.to_json().unwrap(),
    )
    .unwrap();

    let matched = sb.ost(&["--json", "plugin", "package", "toy"]);
    assert!(matched.status.success(), "{}", out_text(&matched));
    let matched: serde_json::Value = serde_json::from_slice(&matched.stdout).unwrap();
    assert_eq!(matched["data"]["build_provenance"]["status"], "matched");
    assert_eq!(matched["data"]["build_provenance"]["origin"], "ost-managed");

    let project_manifest = sb.work_file("openstrata.toml");
    let project_source = std::fs::read_to_string(&project_manifest).unwrap();
    std::fs::write(
        &project_manifest,
        format!("{project_source}\n[build.cache.REVIEW_INTENT]\ntype = \"BOOL\"\nvalue = true\n"),
    )
    .unwrap();
    let stale_intent = sb.ost(&["--json", "plugin", "package", "toy"]);
    assert_eq!(
        stale_intent.status.code(),
        Some(5),
        "{}",
        out_text(&stale_intent)
    );
    let stale_intent_text = out_text(&stale_intent);
    assert!(
        stale_intent_text.contains("PLUGIN_PACKAGE_OUTPUT_MISMATCH")
            && stale_intent_text.contains("build intent"),
        "{stale_intent_text}"
    );
    std::fs::write(&project_manifest, project_source).unwrap();

    std::fs::write(&library, b"plain CMake replacement").unwrap();
    let refused = sb.ost(&["--json", "plugin", "package", "toy"]);
    assert_eq!(refused.status.code(), Some(5), "{}", out_text(&refused));
    let refusal = out_text(&refused);
    assert!(
        refusal.contains("PLUGIN_PACKAGE_OUTPUT_MISMATCH"),
        "{refusal}"
    );
    assert!(
        refusal.contains(&library_relative.replace('\\', "/")),
        "{refusal}"
    );
    assert!(refusal.contains("expected sha256:"), "{refusal}");
    assert!(refusal.contains("observed sha256:"), "{refusal}");
    assert!(refusal.contains("last managed build sha256:"), "{refusal}");

    let overridden = sb.ost(&[
        "--json",
        "plugin",
        "package",
        "toy",
        "--allow-unmanaged-output",
    ]);
    assert!(overridden.status.success(), "{}", out_text(&overridden));
    let overridden: serde_json::Value = serde_json::from_slice(&overridden.stdout).unwrap();
    let provenance = &overridden["data"]["build_provenance"];
    assert_eq!(provenance["status"], "mismatched");
    assert_eq!(provenance["origin"], "external-or-unmanaged-override");
    assert_eq!(provenance["override_accepted"], true);
    assert_eq!(
        overridden["warnings"][0]["code"],
        "PLUGIN_PACKAGE_OUTPUT_MISMATCH_OVERRIDDEN"
    );

    let manifest_path =
        find_first(&bundle.join("dist"), "manifest.json").expect("package manifest");
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(manifest_path).unwrap()).unwrap();
    assert_eq!(
        manifest["provenance"]["build_outputs"]["status"],
        "mismatched"
    );
    assert_eq!(
        manifest["provenance"]["build_outputs"]["origin"],
        "external-or-unmanaged-override"
    );

    // A later successful root `ost build` is another managed producer of the
    // same bundle tree. Its project-relative output record must supersede the
    // now-stale bundle-local completion without requiring a hidden
    // `ost plugin build` immediately before packaging.
    let project = ost_manifest::Project::from_toml(
        &std::fs::read_to_string(sb.work_file("openstrata.toml")).unwrap(),
    )
    .unwrap();
    let project_version = project
        .effective_version(&Utf8PathBuf::from_path_buf(sb.work.clone()).unwrap())
        .unwrap();
    let root_build = sb.work_file(&format!("build/{target_id}"));
    std::fs::create_dir_all(&root_build).unwrap();
    let root_completion = ost_build::BuildCompletion::from_lock(
        &lock,
        ost_build::BuildProjectIdentity {
            name: project.project.name,
            version: project_version,
        },
        format!("build/{target_id}"),
        {
            let mut intent = ost_build::BuildIntent::default();
            intent.cache.insert(
                "CMAKE_BUILD_TYPE".into(),
                ost_build::CMakeCacheEntry::string("Release"),
            );
            intent
        },
        2,
    )
    .with_outputs(vec![
        managed_build_output(&sb.work, &format!("toy/{library_relative}")),
        managed_build_output(&sb.work, "toy/plugin/resources/toy/plugInfo.json"),
        managed_build_output(&sb.work, "toy/plugin/resources/toy/plugInfo.json.in"),
    ]);
    std::fs::write(
        root_build.join(ost_build::BUILD_COMPLETION_FILE),
        root_completion.to_json().unwrap(),
    )
    .unwrap();

    let root_managed = sb.ost(&["--json", "plugin", "package", "toy"]);
    assert!(root_managed.status.success(), "{}", out_text(&root_managed));
    let root_managed: serde_json::Value = serde_json::from_slice(&root_managed.stdout).unwrap();
    assert_eq!(
        root_managed["data"]["build_provenance"]["status"],
        "matched"
    );
    assert_eq!(
        root_managed["data"]["build_provenance"]["origin"],
        "ost-managed-root"
    );

    // Named intents use isolated build trees, and a root build may use a
    // non-Ninja generator even though `plugin package` has no generator flag.
    // Both are properties of the recorded producer, not package-time defaults.
    let project_manifest = sb.work_file("openstrata.toml");
    let mut project_source = std::fs::read_to_string(&project_manifest).unwrap();
    project_source.push_str(
        "\n[build.intents.materialx.cache.FEATURE]\n\
         type = \"BOOL\"\n\
         value = true\n",
    );
    std::fs::write(&project_manifest, project_source).unwrap();
    let project =
        ost_manifest::Project::from_toml(&std::fs::read_to_string(&project_manifest).unwrap())
            .unwrap();
    let project_version = project
        .effective_version(&Utf8PathBuf::from_path_buf(sb.work.clone()).unwrap())
        .unwrap();
    let mut named_intent = ost_build::BuildIntent {
        name: "materialx".into(),
        ..ost_build::BuildIntent::default()
    };
    named_intent.cache.insert(
        "CMAKE_BUILD_TYPE".into(),
        ost_build::CMakeCacheEntry::string("Release"),
    );
    named_intent
        .cache
        .insert("FEATURE".into(), ost_build::CMakeCacheEntry::bool(true));
    let mut custom_generator_lock = lock.clone();
    custom_generator_lock.generator = "Visual Studio 17 2022".into();
    std::fs::write(
        project_target.join("target.lock.json"),
        custom_generator_lock.to_json().unwrap(),
    )
    .unwrap();
    let named_build = sb.work_file(&format!("build/{target_id}--materialx"));
    std::fs::create_dir_all(&named_build).unwrap();
    let named_completion = ost_build::BuildCompletion::from_lock(
        &custom_generator_lock,
        ost_build::BuildProjectIdentity {
            name: project.project.name,
            version: project_version,
        },
        format!("build/{target_id}--materialx"),
        named_intent,
        3,
    )
    .with_outputs(vec![
        managed_build_output(&sb.work, &format!("toy/{library_relative}")),
        managed_build_output(&sb.work, "toy/plugin/resources/toy/plugInfo.json"),
        managed_build_output(&sb.work, "toy/plugin/resources/toy/plugInfo.json.in"),
    ]);
    std::fs::write(
        named_build.join(ost_build::BUILD_COMPLETION_FILE),
        named_completion.to_json().unwrap(),
    )
    .unwrap();

    let named_root = sb.ost(&["--json", "plugin", "package", "toy"]);
    assert!(named_root.status.success(), "{}", out_text(&named_root));
    let named_root: serde_json::Value = serde_json::from_slice(&named_root.stdout).unwrap();
    assert_eq!(
        named_root["data"]["build_provenance"]["origin"],
        "ost-managed-root"
    );
    assert_eq!(
        named_root["data"]["build_provenance"]["build"]["fingerprint"],
        named_completion.fingerprint()
    );

    std::fs::write(&library, b"plain CMake after named root build").unwrap();
    let named_refusal = sb.ost(&["--json", "plugin", "package", "toy"]);
    assert_eq!(
        named_refusal.status.code(),
        Some(5),
        "{}",
        out_text(&named_refusal)
    );
    assert!(
        out_text(&named_refusal).contains("rerun `ost build --intent materialx`"),
        "{}",
        out_text(&named_refusal)
    );
}

#[test]
fn generated_asset_resolver_requires_scheme_and_records_provenance() {
    let sb = Sandbox::new("resolver-scaffold");
    init_and_pull(&sb);

    let missing = sb.ost(&["plugin", "new", "usd-asset-resolver", "studio-assets"]);
    assert_eq!(missing.status.code(), Some(4), "{}", out_text(&missing));
    assert!(out_text(&missing).contains("needs --scheme"));

    let out = sb.ost(&[
        "--json",
        "plugin",
        "new",
        "usd-asset-resolver",
        "studio-assets",
        "--scheme",
        "studio",
    ]);
    assert!(
        out.status.success(),
        "resolver scaffold failed:\n{}",
        out_text(&out)
    );
    let body: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(body["data"]["kind"], "usd-asset-resolver");

    let root = sb.work.join("studio-assets");
    let provenance: serde_yaml::Value = serde_yaml::from_str(
        &std::fs::read_to_string(root.join("openstrata.scaffold.yaml")).unwrap(),
    )
    .unwrap();
    assert_eq!(provenance["template"]["id"], "usd-asset-resolver-cpp");
    assert_eq!(provenance["inputs"]["scheme"], "studio");
    assert!(root
        .join("plugin/resources/studio-assets/plugInfo.json")
        .is_file());
    assert!(root.join("cmake/OpenStrataPlugin.cmake").is_file());
}

#[test]
fn generated_package_resolver_requires_extension_and_records_provenance() {
    let sb = Sandbox::new("pkg-resolver-scaffold");
    init_and_pull(&sb);

    let missing = sb.ost(&["plugin", "new", "usd-package-resolver", "shot-pack"]);
    assert_eq!(missing.status.code(), Some(4), "{}", out_text(&missing));
    assert!(out_text(&missing).contains("needs --extension"));

    let out = sb.ost(&[
        "--json",
        "plugin",
        "new",
        "usd-package-resolver",
        "shot-pack",
        "--extension",
        "pack",
    ]);
    assert!(
        out.status.success(),
        "package resolver scaffold failed:\n{}",
        out_text(&out)
    );
    let body: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(body["data"]["kind"], "usd-package-resolver");
    assert_eq!(body["data"]["template"], "usd-package-resolver-cpp");

    let root = sb.work.join("shot-pack");
    let provenance: serde_yaml::Value = serde_yaml::from_str(
        &std::fs::read_to_string(root.join("openstrata.scaffold.yaml")).unwrap(),
    )
    .unwrap();
    assert_eq!(provenance["template"]["id"], "usd-package-resolver-cpp");
    assert_eq!(provenance["inputs"]["extension"], "pack");
    assert!(root
        .join("plugin/resources/shot-pack/plugInfo.json")
        .is_file());
    assert!(root.join("cmake/OpenStrataPlugin.cmake").is_file());
    // The sidecar package entry lands so the smoke fixture's packaged
    // sublayer path resolves once the plugin is built.
    assert!(root
        .join("tests/fixtures/basic.pack.contents/content/inner.usda")
        .is_file());
}

#[test]
fn generated_openexec_plugin_requires_schema_contract_inputs() {
    let sb = Sandbox::new("exec-scaffold");

    let missing = sb.ost(&["plugin", "new", "usd-exec", "pose-eval"]);
    assert_eq!(missing.status.code(), Some(4), "{}", out_text(&missing));
    assert!(out_text(&missing).contains("needs --schema-bundle"));

    let partial = sb.ost(&[
        "plugin",
        "new",
        "usd-exec",
        "pose-eval",
        "--schema-bundle",
        "rig-schema",
    ]);
    assert_eq!(partial.status.code(), Some(2), "{}", out_text(&partial));
    assert!(out_text(&partial).contains("must be provided together"));

    let out = sb.ost(&[
        "--json",
        "plugin",
        "new",
        "usd-exec",
        "pose-eval",
        "--schema-bundle",
        "rig-schema",
        "--schema-type",
        "RigContractAPI",
    ]);
    assert!(
        out.status.success(),
        "OpenExec scaffold failed:\n{}",
        out_text(&out)
    );
    let body: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["data"]["kind"], "usd-exec");
    assert_eq!(body["data"]["template"], "usd-exec-cpp");

    let root = sb.work.join("pose-eval");
    let provenance: serde_yaml::Value = serde_yaml::from_str(
        &std::fs::read_to_string(root.join("openstrata.scaffold.yaml")).unwrap(),
    )
    .unwrap();
    assert_eq!(provenance["template"]["id"], "usd-exec-cpp");
    assert_eq!(provenance["inputs"]["schema_bundle"], "rig-schema");
    assert_eq!(provenance["inputs"]["schema_type"], "RigContractAPI");
    assert!(root.join("src/PoseEvalPlugin.cpp").is_file());
}

#[test]
fn imaging_usd_profile_reaches_sdk_checks_and_preserves_explicit_requirements() {
    let sb = Sandbox::new("imaging-usd-profile");
    init_and_pull(&sb);
    let out = sb.ost(&[
        "plugin",
        "new",
        "usd-imaging",
        "adapter",
        "--schema-bundle",
        "schema",
        "--schema-type",
        "MaterialAPI",
    ]);
    assert!(out.status.success(), "{}", out_text(&out));
    let root = Utf8PathBuf::from_path_buf(sb.work.join("adapter")).unwrap();
    let mut bundle = ost_plugin::Bundle::load(&root).unwrap();
    assert_eq!(
        bundle.manifest.required_capabilities(),
        vec!["usd-stage-read"]
    );
    // Isolate runtime selection from the separate schema dependency contract.
    bundle.manifest.requires.bundles.clear();
    let path = root.join("openstrata.plugin.yaml");
    std::fs::write(&path, serde_yaml::to_string(&bundle.manifest).unwrap()).unwrap();
    let build = sb.ost(&["plugin", "build", "adapter", "--dry-run"]);
    assert!(!build.status.success());
    assert!(
        out_text(&build).contains("PLUGIN_IMAGING_RUNTIME_REQUIRED"),
        "{}",
        out_text(&build)
    );
    for args in [
        vec!["--json", "plugin", "test", "adapter", "--up-to", "1"],
        vec!["--json", "plugin", "test", "--workspace", "--up-to", "1"],
    ] {
        let out = sb.ost(&args);
        assert!(!out.status.success());
        let text = out_text(&out);
        assert!(!text.contains("PROFILE_CAPABILITY_UNSATISFIED"), "{text}");
        assert!(text.contains("runtime.usd_imaging"), "{text}");
        assert!(
            text.contains("core runtime cannot build or load adapters"),
            "{text}"
        );
    }
    bundle
        .manifest
        .requires
        .capabilities
        .push("hydra-preview".into());
    std::fs::write(path, serde_yaml::to_string(&bundle.manifest).unwrap()).unwrap();
    let explicit = sb.ost(&["plugin", "build", "adapter", "--dry-run"]);
    assert!(
        out_text(&explicit).contains("PROFILE_CAPABILITY_UNSATISFIED"),
        "{}",
        out_text(&explicit)
    );
}

#[test]
fn imaging_scaffold_graph_and_explicit_session_conflicts() {
    let sb = Sandbox::new("imaging-contract");
    let missing = sb.ost(&["plugin", "new", "usd-imaging", "missing"]);
    assert!(out_text(&missing).contains("needs --schema-bundle"));
    for name in ["first", "second"] {
        let out = sb.ost(&[
            "plugin",
            "new",
            "usd-imaging",
            name,
            "--schema-bundle",
            "schema",
            "--schema-type",
            "MaterialAPI",
        ]);
        assert!(out.status.success(), "{}", out_text(&out));
        let root = Utf8PathBuf::from_path_buf(sb.work.join(name)).unwrap();
        let bundle = ost_plugin::Bundle::load(&root).unwrap();
        assert_eq!(bundle.manifest.kind(), ost_plugin::PluginKind::UsdImaging);
        let json =
            ost_plugin::parse_plug_info(&std::fs::read_to_string(bundle.plug_info()).unwrap())
                .unwrap();
        assert_eq!(
            ost_plugin::validate_imaging_metadata(&bundle, &json).status,
            ost_plugin::Status::Pass
        );
        // Clear only the external schema edge to isolate duplicate ownership.
        let path = root.join("openstrata.plugin.yaml");
        let mut manifest = bundle.manifest;
        manifest.requires.bundles.clear();
        std::fs::write(path, serde_yaml::to_string(&manifest).unwrap()).unwrap();
    }
    let graph = sb.ost(&["plugin", "test", "--workspace", "--graph-only"]);
    assert!(!graph.status.success());
    assert!(
        out_text(&graph).contains("WORKSPACE_IMAGING_CONFLICT"),
        "{}",
        out_text(&graph)
    );
    let session = sb.ost(&[
        "plugin",
        "run",
        "first",
        "--with",
        "second",
        "--",
        "unused-command",
    ]);
    assert!(!session.status.success());
    assert!(
        out_text(&session).contains("IMAGING_CONFLICT"),
        "{}",
        out_text(&session)
    );
}

#[test]
fn compiled_schema_template_is_selected_explicitly_and_reported() {
    let sb = Sandbox::new("schema-cpp-scaffold");
    let out = sb.ost(&[
        "--json",
        "plugin",
        "new",
        "usd-schema",
        "vrm-schema",
        "--template",
        "usd-schema-cpp",
    ]);
    assert!(out.status.success(), "{}", out_text(&out));

    let body: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["data"]["template"], "usd-schema-cpp");
    let root = sb.work.join("vrm-schema");
    let provenance: serde_yaml::Value = serde_yaml::from_str(
        &std::fs::read_to_string(root.join("openstrata.scaffold.yaml")).unwrap(),
    )
    .unwrap();
    assert_eq!(provenance["template"]["id"], "usd-schema-cpp");
    assert!(root.join("generated/contractAPI.cpp").is_file());
    assert!(root.join("tests/consumer/CMakeLists.txt").is_file());

    let wrong = sb.ost(&[
        "plugin",
        "new",
        "usd-fileformat",
        "wrong",
        "--extension",
        "wrong",
        "--template",
        "usd-schema-cpp",
    ]);
    assert_eq!(wrong.status.code(), Some(4), "{}", out_text(&wrong));
    assert!(out_text(&wrong).contains("not available for plugin kind 'usd-fileformat'"));
}

/// `ost plugin test --workspace` discovers bundles at the root and under
/// plugins/*, tests each, and aggregates. Codeless schema scaffolds pass
/// L0/L1 without a build, so this runs against the mock runtime.
#[test]
fn workspace_test_discovers_and_tests_every_bundle() {
    let sb = Sandbox::new("wstest");
    init_and_pull(&sb);

    for args in [
        vec!["plugin", "new", "usd-schema", "alpha"],
        vec![
            "plugin",
            "new",
            "usd-schema",
            "beta",
            "--dir",
            "plugins/beta",
        ],
    ] {
        let out = sb.ost(&args);
        assert!(out.status.success(), "scaffold failed:\n{}", out_text(&out));
    }
    let v: serde_json::Value = serde_json::from_slice(
        &sb.ost(&["--json", "plugin", "test", "--workspace", "--up-to", "1"])
            .stdout,
    )
    .unwrap();
    assert_eq!(v["ok"], true, "workspace test passes: {v}");
    assert_eq!(v["data"]["total"], 2);
    assert_eq!(v["data"]["failed"], 0);
    assert_eq!(v["data"]["graph"]["passed"], true);
    assert_eq!(v["data"]["graph"]["nodes"].as_array().unwrap().len(), 2);
    let bundles = v["data"]["bundles"].as_array().unwrap();
    assert_eq!(bundles.len(), 2);
    for bundle in bundles {
        let dir = bundle["report_dir"].as_str().unwrap();
        assert!(Path::new(dir).is_dir(), "report dir exists: {dir}");
    }

    // Usage errors: a bundle path with --workspace, or neither.
    assert_eq!(
        sb.ost(&["--json", "plugin", "test", "alpha", "--workspace"])
            .status
            .code(),
        Some(2)
    );
    assert_eq!(sb.ost(&["--json", "plugin", "test"]).status.code(), Some(2));
}

#[test]
fn workspace_graph_uses_explicit_nested_member_globs() {
    let sb = Sandbox::new("ws-explicit-members");
    init_and_pull(&sb);

    for (name, directory) in [
        ("hydra", "adapters/hydra2/hydra"),
        ("schema", "plugins/schema"),
    ] {
        let out = sb.ost(&["plugin", "new", "usd-schema", name, "--dir", directory]);
        assert!(out.status.success(), "scaffold failed:\n{}", out_text(&out));
    }
    let manifest = sb.work_file("openstrata.toml");
    let source = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(
        manifest,
        format!("{source}\n[workspace]\nmembers = [\".\", \"adapters/*/*\", \"plugins/*\"]\n"),
    )
    .unwrap();

    let out = sb.ost(&["--json", "plugin", "test", "--workspace", "--graph-only"]);
    assert!(out.status.success(), "{}", out_text(&out));
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["ok"], true);
    assert_eq!(value["data"]["graph_only"], true);
    assert_eq!(value["data"]["total"], 2);
    assert_eq!(value["data"]["graph"]["nodes"].as_array().unwrap().len(), 2);
}

/// A wildcard member pattern is a filter over whatever the tree holds, not an
/// assertion that every directory it sweeps up is a member. A `__pycache__` a
/// test run wrote, or any other residue, used to refuse the whole graph —
/// including for commands that would never have touched it — which is what
/// pushed projects into naming every member by hand (report 36 §5.1).
#[test]
fn workspace_graph_ignores_residue_a_member_glob_sweeps_up() {
    let sb = Sandbox::new("ws-glob-residue");
    init_and_pull(&sb);

    let out = sb.ost(&[
        "plugin",
        "new",
        "usd-schema",
        "alpha",
        "--dir",
        "plugins/alpha",
    ]);
    assert!(out.status.success(), "scaffold failed:\n{}", out_text(&out));

    // Two shapes of residue: a Python cache, and a bare scratch directory that
    // no skip list could be expected to know the name of.
    for residue in ["plugins/__pycache__", "plugins/scratch"] {
        let directory = sb.work_file(residue);
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("leftover.txt"), "residue\n").unwrap();
    }

    let manifest = sb.work_file("openstrata.toml");
    let source = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(
        manifest,
        format!("{source}\n[workspace]\nmembers = [\".\", \"plugins/*\"]\n"),
    )
    .unwrap();

    let out = sb.ost(&["--json", "plugin", "test", "--workspace", "--graph-only"]);
    assert!(out.status.success(), "{}", out_text(&out));
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["ok"], true);
    assert_eq!(value["data"]["total"], 1);
}

/// The fail-closed half stands: a pattern that reaches only residue selects no
/// member, and saying which directories it did reach is what makes it fixable.
#[test]
fn a_member_glob_that_reaches_only_residue_is_still_an_error() {
    let sb = Sandbox::new("ws-glob-all-residue");
    init_and_pull(&sb);

    let out = sb.ost(&[
        "plugin",
        "new",
        "usd-schema",
        "alpha",
        "--dir",
        "plugins/alpha",
    ]);
    assert!(out.status.success(), "scaffold failed:\n{}", out_text(&out));
    std::fs::create_dir_all(sb.work_file("tools/scratch")).unwrap();

    let manifest = sb.work_file("openstrata.toml");
    let source = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(
        manifest,
        format!("{source}\n[workspace]\nmembers = [\".\", \"plugins/*\", \"tools/*\"]\n"),
    )
    .unwrap();

    let out = sb.ost(&["--json", "plugin", "test", "--workspace", "--graph-only"]);
    assert_eq!(out.status.code(), Some(5), "{}", out_text(&out));
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["error"]["code"], "WORKSPACE_MEMBER_PATTERN_EMPTY");
    let message = value["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("tools/*") && message.contains("tools/scratch"),
        "the error names the pattern and what it reached: {message}"
    );
}

#[test]
fn workspace_graph_fails_when_a_descriptor_is_not_declared() {
    let sb = Sandbox::new("ws-omitted-member");
    init_and_pull(&sb);

    for (name, directory) in [("alpha", "plugins/alpha"), ("beta", "adapters/usd/beta")] {
        let out = sb.ost(&["plugin", "new", "usd-schema", name, "--dir", directory]);
        assert!(out.status.success(), "scaffold failed:\n{}", out_text(&out));
    }
    let manifest = sb.work_file("openstrata.toml");
    let source = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(
        manifest,
        format!("{source}\n[workspace]\nmembers = [\"plugins/*\"]\n"),
    )
    .unwrap();

    let out = sb.ost(&["--json", "plugin", "test", "--workspace", "--graph-only"]);
    assert_eq!(out.status.code(), Some(5), "{}", out_text(&out));
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["error"]["code"], "WORKSPACE_DESCRIPTOR_NOT_DECLARED");
    assert!(
        value["error"]["message"]
            .as_str()
            .unwrap()
            .contains("adapters/usd/beta"),
        "{value}"
    );
}

#[test]
fn workspace_graph_rejects_an_invalid_declared_tool_descriptor() {
    let sb = Sandbox::new("ws-invalid-tool");
    init_and_pull(&sb);
    let plugin = sb.ost(&[
        "plugin",
        "new",
        "usd-schema",
        "alpha",
        "--dir",
        "plugins/alpha",
    ]);
    assert!(
        plugin.status.success(),
        "scaffold failed:\n{}",
        out_text(&plugin)
    );

    let tool = sb.work_file("tools/broken/openstrata.tool.yaml");
    std::fs::create_dir_all(tool.parent().unwrap()).unwrap();
    std::fs::write(
        &tool,
        "schema: openstrata.tool/not-supported\ntool: { id: broken }\n",
    )
    .unwrap();
    let manifest = sb.work_file("openstrata.toml");
    let source = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(
        manifest,
        format!("{source}\n[workspace]\nmembers = [\".\", \"plugins/*\", \"tools/*\"]\n"),
    )
    .unwrap();

    let out = sb.ost(&["--json", "plugin", "test", "--workspace", "--graph-only"]);
    assert_eq!(out.status.code(), Some(3), "{}", out_text(&out));
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["ok"], false);
    assert!(
        value["error"]["message"]
            .as_str()
            .unwrap()
            .contains("openstrata.tool.yaml"),
        "{value}"
    );
}

#[test]
fn workspace_graph_accepts_library_and_tool_members_without_bundles() {
    let sb = Sandbox::new("ws-bundle-free");
    init_and_pull(&sb);

    let library = sb.work_file("libs/base/openstrata.library.yaml");
    std::fs::create_dir_all(library.parent().unwrap()).unwrap();
    std::fs::write(
        library,
        "schema: openstrata.library/v1alpha1\nlibrary: { id: base, version: 1.0.0 }\ncmake: { package: base, target: 'base::base' }\n",
    )
    .unwrap();

    let tool = sb.work_file("tools/check/openstrata.tool.yaml");
    std::fs::create_dir_all(tool.parent().unwrap()).unwrap();
    std::fs::write(
        &tool,
        "schema: openstrata.tool/v1alpha1\ntool: { id: check, version: 1.0.0, license: Apache-2.0 }\nexecutables: [check]\nrequires:\n  libraries:\n    - { id: base, version: '>=1.0,<2.0' }\n",
    )
    .unwrap();

    let manifest = sb.work_file("openstrata.toml");
    let source = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(
        manifest,
        format!("{source}\n[workspace]\nmembers = [\".\", \"libs/*\", \"tools/*\"]\n"),
    )
    .unwrap();

    let out = sb.ost(&["--json", "plugin", "test", "--workspace", "--graph-only"]);
    assert!(out.status.success(), "{}", out_text(&out));
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["data"]["total"], 0);
    assert_eq!(value["data"]["member_total"], 3);
    assert_eq!(value["data"]["bundles"], 0);
    assert_eq!(value["data"]["libraries"], 2);
    assert_eq!(value["data"]["tools"], 1);
    assert_eq!(value["data"]["graph"]["passed"], true);
    assert!(value["data"]["graph"]["library_edges"]
        .as_array()
        .unwrap()
        .iter()
        .any(|edge| edge["from_kind"] == "tool" && edge["to"] == "base"));

    let source = std::fs::read_to_string(&tool).unwrap();
    std::fs::write(&tool, source.replace("id: base", "id: absent")).unwrap();
    let invalid = sb.ost(&["--json", "plugin", "test", "--workspace", "--graph-only"]);
    assert_eq!(invalid.status.code(), Some(5), "{}", out_text(&invalid));
    let error: serde_json::Value = serde_json::from_slice(&invalid.stdout).unwrap();
    assert!(error["data"]["graph"]["issues"]
        .as_array()
        .unwrap()
        .iter()
        .any(
            |issue| issue["code"] == "WORKSPACE_LIBRARY_DEPENDENCY_MISSING"
                && issue["message"].as_str().unwrap().contains("tool 'check'")
        ));
    std::fs::write(&tool, source).unwrap();

    for args in [
        vec!["--json", "plugin", "test", "--workspace"],
        vec!["--json", "plugin", "test", "--workspace", "--from-package"],
    ] {
        let test = sb.ost(&args);
        assert_eq!(test.status.code(), Some(4), "{}", out_text(&test));
        let error: serde_json::Value = serde_json::from_slice(&test.stdout).unwrap();
        assert!(
            error["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("at least one plugin bundle")),
            "{error}"
        );
        assert!(
            error["error"]["hint"]
                .as_str()
                .is_some_and(|hint| hint.contains("--graph-only")),
            "{error}"
        );
    }
}

#[test]
fn workspace_graph_fallback_discovers_nested_descriptors() {
    let sb = Sandbox::new("ws-recursive-fallback");
    init_and_pull(&sb);
    let out = sb.ost(&[
        "plugin",
        "new",
        "usd-schema",
        "nested",
        "--dir",
        "adapters/hydra2/nested",
    ]);
    assert!(out.status.success(), "scaffold failed:\n{}", out_text(&out));

    let out = sb.ost(&["--json", "plugin", "test", "--workspace", "--graph-only"]);
    assert!(out.status.success(), "{}", out_text(&out));
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["data"]["total"], 1);
}

#[test]
fn workspace_test_rejects_an_invalid_dependency_graph_before_bundle_tests() {
    let sb = Sandbox::new("wsgraph");
    init_and_pull(&sb);
    for name in ["alpha", "beta"] {
        let out = sb.ost(&["plugin", "new", "usd-schema", name]);
        assert!(out.status.success(), "scaffold failed:\n{}", out_text(&out));
    }
    for (name, dependency) in [("alpha", "beta"), ("beta", "alpha")] {
        let path = sb.work_file(&format!("{name}/openstrata.plugin.yaml"));
        let source = std::fs::read_to_string(&path).unwrap();
        std::fs::write(
            path,
            format!(
                "{source}requires:\n  bundles:\n    - {{ id: {dependency}, version: '>=0.1,<0.2', contract: 1 }}\n"
            ),
        )
        .unwrap();
    }

    let out = sb.ost(&["--json", "plugin", "test", "--workspace", "--up-to", "0"]);
    assert_eq!(out.status.code(), Some(5), "{}", out_text(&out));
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["ok"], false);
    assert_eq!(value["data"]["graph"]["passed"], false);
    let codes: Vec<_> = value["data"]["graph"]["issues"]
        .as_array()
        .unwrap()
        .iter()
        .map(|issue| issue["code"].as_str().unwrap())
        .collect();
    assert!(codes.contains(&"WORKSPACE_DEPENDENCY_DIRECTION_FORBIDDEN"));
    assert!(codes.contains(&"WORKSPACE_DEPENDENCY_CYCLE"));
    assert!(
        !sb.work_file("alpha/.strata/reports").exists(),
        "graph validation must run before bundle tests"
    );
}

#[test]
fn selected_and_workspace_tests_compose_manifest_dependencies_without_with() {
    let sb = Sandbox::new("wsclosure");
    init_and_pull(&sb);
    for args in [
        vec!["plugin", "new", "usd-schema", "schema"],
        vec![
            "plugin",
            "new",
            "usd-fileformat",
            "consumer",
            "--extension",
            "toy",
        ],
    ] {
        let out = sb.ost(&args);
        assert!(out.status.success(), "scaffold failed:\n{}", out_text(&out));
    }
    let lib = sb.work_file(&format!(
        "consumer/lib/{}ConsumerFileFormat{}",
        "lib",
        std::env::consts::DLL_SUFFIX
    ));
    std::fs::create_dir_all(lib.parent().unwrap()).unwrap();
    std::fs::write(lib, b"test library marker").unwrap();

    let path = sb.work_file("consumer/openstrata.plugin.yaml");
    let source = std::fs::read_to_string(&path).unwrap();
    let source = source.replace(
        "requires:\n  capabilities: [usd-stage-read]\n",
        "requires:\n  capabilities: [usd-stage-read]\n  bundles:\n    - { id: schema, version: '>=0.1,<0.2', contract: 1 }\n",
    );
    std::fs::write(
        &path,
        format!("manifest:\n  schema: openstrata.plugin/v1alpha1\n{source}"),
    )
    .unwrap();

    let build = sb.ost(&["plugin", "build", "consumer", "--dry-run"]);
    assert!(build.status.success(), "{}", out_text(&build));
    let plan = out_text(&build);
    assert!(plan.contains("workspace-prefix"), "{plan}");
    assert!(plan.contains("== build dependency schema =="), "{plan}");
    assert!(plan.contains("cmake --install"), "{plan}");
    assert!(plan.contains("-DCMAKE_INSTALL_PREFIX="), "{plan}");
    assert!(
        !plan.contains("add_subdirectory") && !plan.contains("OPENSTRATA_SCHEMA_SOURCES_FILE"),
        "composition uses installed package discovery and plain bundles render no stale schema fragment: {plan}"
    );

    // No --with: the selected command finds the containing source workspace
    // and injects the provider from requires.bundles.
    let out = sb.ost(&["--json", "plugin", "doctor", "consumer"]);
    assert!(out.status.success(), "{}", out_text(&out));
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let plugin_paths = value["data"]["environment"]["vars"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["key"] == "PXR_PLUGINPATH_NAME")
        .filter_map(|item| item["value"].as_str())
        .collect::<Vec<_>>();
    assert!(plugin_paths.iter().any(|path| path.contains("consumer")));
    assert!(plugin_paths.iter().any(|path| path.contains("schema")));

    // The whole-workspace path computes a distinct closure for each bundle and
    // still needs no duplicated --with declaration.
    let out = sb.ost(&["--json", "plugin", "test", "--workspace", "--up-to", "1"]);
    assert!(out.status.success(), "{}", out_text(&out));
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["data"]["graph"]["edges"][0]["from"], "consumer");
    assert_eq!(value["data"]["graph"]["edges"][0]["to"], "schema");

    // A clean-install run that points at some other package is almost always a
    // mistaken experiment. Warn before runtime launch; a matching extracted
    // identity is the intended --no-inject shape and stays quiet.
    let out = sb.ost(&[
        "plugin",
        "run",
        "consumer",
        "--no-inject",
        "--plugin-path",
        "schema",
        "--",
        "unused-command",
    ]);
    assert!(
        !out.status.success(),
        "the sandbox runtime is intentionally mock"
    );
    assert!(
        out_text(&out).contains("PLUGIN_RUN_PLUGIN_PATH_MISMATCH"),
        "a mismatched clean-install root must be called out: {}",
        out_text(&out)
    );
    let out = sb.ost(&[
        "plugin",
        "run",
        "consumer",
        "--no-inject",
        "--plugin-path",
        "consumer",
        "--",
        "unused-command",
    ]);
    assert!(
        !out.status.success(),
        "the sandbox runtime is intentionally mock"
    );
    assert!(
        !out_text(&out).contains("PLUGIN_RUN_PLUGIN_PATH_MISMATCH"),
        "the matching extracted identity is the intended clean-install shape: {}",
        out_text(&out)
    );

    // A broken sibling only matters to bundles that declare dependencies: the
    // schema (empty closure) skips workspace discovery entirely, while the
    // consumer legitimately fails closed on the unloadable workspace.
    let broken = sb.work_file("broken/openstrata.plugin.yaml");
    std::fs::create_dir_all(broken.parent().unwrap()).unwrap();
    std::fs::write(&broken, "plugin: [not: a manifest").unwrap();
    let out = sb.ost(&["--json", "plugin", "doctor", "schema"]);
    assert!(
        out.status.success(),
        "a dependency-free bundle must ignore unrelated siblings:\n{}",
        out_text(&out)
    );
    let out = sb.ost(&["--json", "plugin", "doctor", "consumer"]);
    assert!(
        !out.status.success(),
        "a declared closure fails closed on an unloadable workspace:\n{}",
        out_text(&out)
    );
}

#[test]
fn plugin_run_selects_the_minimal_profile_from_packaged_capabilities() {
    let sb = Sandbox::new("package-capability-profile");
    let init = sb.ost(&["init", "--platform", "cy2026"]);
    assert!(init.status.success(), "{}", out_text(&init));
    let scaffold = sb.ost(&[
        "plugin",
        "new",
        "usd-fileformat",
        "consumer",
        "--extension",
        "toy",
    ]);
    assert!(scaffold.status.success(), "{}", out_text(&scaffold));
    std::fs::remove_file(sb.work_file("openstrata.toml")).unwrap();

    let out = sb.ost(&[
        "plugin",
        "run",
        "consumer",
        "--target",
        "cy2026",
        "--",
        "unused-command",
    ]);
    assert!(!out.status.success(), "the runtime is intentionally absent");
    let text = out_text(&out);
    assert!(
        text.contains("--profile usd"),
        "usd-stage-read must select usd instead of defaulting to core: {text}"
    );
    assert!(!text.contains("--profile core"), "{text}");
}

/// A bundle that depends on another used to ship with nothing saying so: the
/// omission surfaced on the consumer's machine as a schema-application failure.
/// The resolved bundle closure now travels with the artifact, and `--workspace`
/// packages providers before the bundles whose closure names them.
#[test]
fn workspace_packaging_records_the_bundle_closure_in_dependency_order() {
    let sb = Sandbox::new("wspackage");
    init_and_pull(&sb);
    for args in [
        vec![
            "plugin",
            "new",
            "usd-schema",
            "schema",
            "--template",
            "usd-schema-cpp",
        ],
        vec![
            "plugin",
            "new",
            "usd-fileformat",
            "consumer",
            "--extension",
            "toy",
        ],
    ] {
        let out = sb.ost(&args);
        assert!(out.status.success(), "scaffold failed:\n{}", out_text(&out));
    }
    // Both bundles need a library artifact present to package.
    for (bundle, stem) in [("schema", "Schema"), ("consumer", "ConsumerFileFormat")] {
        let lib = sb.work_file(&format!(
            "{bundle}/lib/lib{stem}{}",
            std::env::consts::DLL_SUFFIX
        ));
        std::fs::create_dir_all(lib.parent().unwrap()).unwrap();
        std::fs::write(lib, b"test library marker").unwrap();
    }
    std::fs::create_dir_all(sb.work_file("consumer/python")).unwrap();
    std::fs::write(
        sb.work_file("consumer/python/probe.py"),
        b"# packaged probe\n",
    )
    .unwrap();

    let path = sb.work_file("consumer/openstrata.plugin.yaml");
    let source = std::fs::read_to_string(&path).unwrap();
    let source = source.replace(
        "requires:\n  capabilities: [usd-stage-read]\n",
        "requires:\n  capabilities: [usd-stage-read]\n  runtime_libs: [third_party/bin]\n  bundles:\n    - { id: schema, version: '>=0.1,<0.2', contract: 1 }\n",
    );
    std::fs::write(
        &path,
        format!("manifest:\n  schema: openstrata.plugin/v1alpha1\n{source}"),
    )
    .unwrap();
    std::fs::create_dir_all(sb.work_file("consumer/third_party/bin")).unwrap();
    std::fs::write(
        sb.work_file("consumer/third_party/bin/runtime-dependency.marker"),
        b"runtime dependency",
    )
    .unwrap();
    let motion_profile = sb.work_file("profiles/motion/walk.json");
    std::fs::create_dir_all(motion_profile.parent().unwrap()).unwrap();
    std::fs::write(&motion_profile, br#"{"clip":"walk"}"#).unwrap();
    std::fs::write(
        sb.work_file("profiles/motion/editor-notes.txt"),
        b"not distributable",
    )
    .unwrap();
    let nested_profile = sb.work_file("profiles/motion/retarget/run.json");
    std::fs::create_dir_all(nested_profile.parent().unwrap()).unwrap();
    std::fs::write(&nested_profile, br#"{"clip":"run"}"#).unwrap();
    let project_path = sb.work_file("openstrata.toml");
    let mut project = std::fs::read_to_string(&project_path).unwrap();
    project.push_str(
        "\n[workspace]\n\
         members = ['.', 'schema', 'consumer']\n\
         [[workspace.install_data]]\n\
         source = 'profiles/motion'\n\
         destination = 'share/vrm/motion'\n\
         include = ['*.json']\n",
    );
    std::fs::write(&project_path, project).unwrap();

    let bundles_only = sb.ost(&["--json", "plugin", "package", "--workspace"]);
    assert!(
        bundles_only.status.success(),
        "workspace package failed:\n{}",
        out_text(&bundles_only)
    );
    let bundles_only: serde_json::Value = serde_json::from_slice(&bundles_only.stdout).unwrap();
    assert_eq!(
        bundles_only["data"]["product"],
        serde_json::Value::Null,
        "product is present but null unless --product is selected"
    );

    let out = sb.ost(&["--json", "plugin", "package", "--workspace", "--product"]);
    assert!(
        out.status.success(),
        "workspace package failed:\n{}",
        out_text(&out)
    );
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let order: Vec<&str> = value["data"]["order"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| entry.as_str())
        .collect();
    // The provider is packaged first: the consumer's recorded closure names an
    // artifact that must already exist.
    assert_eq!(
        order,
        vec!["schema", "consumer"],
        "providers must be packaged before their dependents"
    );
    assert_eq!(value["data"]["packages"].as_array().unwrap().len(), 2);
    for package in value["data"]["packages"].as_array().unwrap() {
        assert_eq!(package["debug_archive"], serde_json::Value::Null);
        assert_eq!(package["debug_package"]["mode"], "not-produced");
        assert!(package["debug_package"]["reason"]
            .as_str()
            .unwrap()
            .contains(".pdb"));
    }
    assert_eq!(value["data"]["product"]["members"], 2);
    assert!(value["data"]["product"]["archive"]
        .as_str()
        .unwrap()
        .ends_with("-plugin-product.tar.zst"));
    let first_product_digest = value["data"]["product"]["archive_digest"]
        .as_str()
        .unwrap()
        .to_string();

    // The aggregate embeds member manifests and evidence, not only their stable
    // archives. Those sidecars used to carry a fresh wall-clock created_unix,
    // so product bytes changed while every member digest stayed identical.
    std::thread::sleep(std::time::Duration::from_secs(1));
    let repeated = sb.ost(&["--json", "plugin", "package", "--workspace", "--product"]);
    assert!(
        repeated.status.success(),
        "repeated workspace package failed:\n{}",
        out_text(&repeated)
    );
    let repeated: serde_json::Value = serde_json::from_slice(&repeated.stdout).unwrap();
    assert_eq!(
        repeated["data"]["product"]["archive_digest"], first_product_digest,
        "an unchanged aggregate product must be byte-reproducible"
    );

    // The consumer's artifact carries the bundle it needs, so a consumer can
    // detect a missing provider from the manifest instead of at load time.
    let manifest = find_first(&sb.work_file("consumer/dist"), "manifest.json").unwrap();
    let value: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(manifest).unwrap()).unwrap();
    let bundles = value["dependencies"]["bundles"].as_array().unwrap();
    assert_eq!(bundles.len(), 1, "the declared provider is recorded");
    assert_eq!(bundles[0]["id"], "schema");
    assert_eq!(bundles[0]["kind"], "usd-schema");
    // The schema contract is what a dependent actually binds to.
    assert_eq!(bundles[0]["contract"], 1);
    assert_eq!(bundles[0]["provenance"], "source-workspace");
    let component_environment = value["component"]["environment"].as_array().unwrap();
    assert!(component_environment.iter().any(|contribution| {
        contribution["variable"] == "PXR_PLUGINPATH_NAME"
            && contribution["values"]
                == serde_json::json!(["runtime/bundles/schema/plugin/resources/schema"])
    }));
    assert!(component_environment.iter().any(|contribution| {
        contribution["variable"] == "PYTHONPATH"
            && contribution["values"] == serde_json::json!(["python"])
    }));
    // …and it carries the provider's USD *registration* half, not just the
    // record and the link half. v0.18.0 shipped `libSchemaLib` plus a resolved
    // `bundles` entry while leaving `plugInfo.json` out, so the package asserted
    // a closure it did not have and still failed at `Usd.Stage.Open()`
    // (usd-vrm-plugins report 23 §2).
    let staged: Vec<&str> = value["files"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| entry["path"].as_str())
        .collect();
    assert!(
        staged.contains(&"runtime/bundles/schema/plugin/resources/schema/plugInfo.json"),
        "the provider's registration half must be staged; got: {staged:?}"
    );
    let provider_library = format!(
        "runtime/bundles/schema/lib/libSchema{}",
        std::env::consts::DLL_SUFFIX
    );
    assert!(
        staged.contains(&provider_library.as_str()),
        "the provider's link half must stay beside its copied plugInfo tree; got: {staged:?}"
    );
    for activation in [
        "openstrata.activation.json",
        "activate.ps1",
        "activate.sh",
        "openstrata_activate.py",
    ] {
        assert!(
            staged.contains(&activation),
            "consumer-facing activation entrypoint '{activation}' must ship"
        );
    }
    assert_eq!(value["debug_package"]["mode"], "not-produced");
    let activation_path = find_first(
        &sb.work_file("consumer/.strata"),
        "openstrata.activation.json",
    )
    .unwrap();
    let activation: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(activation_path).unwrap()).unwrap();
    assert_eq!(activation["schema"], "openstrata.activation/v1alpha1");
    assert!(activation["library_paths"]
        .as_array()
        .unwrap()
        .iter()
        .any(|path| path == "third_party/bin"));
    assert!(activation["library_paths"]
        .as_array()
        .unwrap()
        .iter()
        .any(|path| path == "runtime/bundles/schema/lib"));
    assert_eq!(
        activation["environment"]["loader"],
        if cfg!(windows) {
            "PATH"
        } else {
            "LD_LIBRARY_PATH"
        }
    );
    // Every staged path is portable: this list is read on hosts that never saw
    // the producer's separators.
    for path in &staged {
        assert!(!path.contains('\\'), "staged path kept separators: {path}");
    }

    // A provider with no dependencies records an empty closure, not a missing
    // one — "nothing required" and "unknown" must not look the same.
    let schema_manifest = find_first(&sb.work_file("schema/dist"), "manifest.json").unwrap();
    let value: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(schema_manifest).unwrap()).unwrap();
    if let Some(dependencies) = value.get("dependencies") {
        assert!(
            dependencies["bundles"]
                .as_array()
                .is_none_or(|items| items.is_empty()),
            "a dependency-free bundle records no providers"
        );
    }

    // The aggregate is one download containing the exact package bytes and all
    // member provenance sidecars. Its order is the validated graph order, not a
    // second hand-maintained list.
    let product_manifest = find_first(&sb.work_file("dist/products"), "manifest.json").unwrap();
    let product: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&product_manifest).unwrap()).unwrap();
    assert_eq!(product["kind"], "openstrata.plugin-product");
    assert!(
        !product["component"]["environment"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|entry| entry["values"].as_array().into_iter().flatten())
            .any(|value| value
                .as_str()
                .is_some_and(|path| path.starts_with("bundles/consumer/runtime/bundles/schema/"))),
        "the product component contract must use the schema member's own paths"
    );
    assert_eq!(
        product["install_order"],
        serde_json::json!(["schema", "consumer"])
    );
    let members = product["members"].as_array().unwrap();
    assert_eq!(members.len(), 2);
    assert_eq!(members[0]["id"], "schema");
    assert_eq!(members[1]["id"], "consumer");
    for member in members {
        assert!(member["archive_digest"]
            .as_str()
            .unwrap()
            .starts_with("sha256:"));
        assert!(member["manifest"].as_str().unwrap().starts_with("members/"));
        assert!(member["checksums"]
            .as_str()
            .unwrap()
            .starts_with("members/"));
    }
    let product_files: Vec<_> = product["files"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| entry["path"].as_str())
        .collect();
    assert!(product_files.contains(&"openstrata.product.json"));
    assert!(product_files
        .iter()
        .any(|path| path.starts_with("members/schema/") && path.ends_with(".tar.zst")));
    assert!(product_files
        .iter()
        .any(|path| path.starts_with("members/consumer/") && path.ends_with("manifest.json")));
    assert!(product_files.contains(&"data/0000/walk.json"));
    assert!(product_files.contains(&"data/0000/retarget/run.json"));
    assert!(!product_files.contains(&"data/0000/editor-notes.txt"));

    let product_dist = product_manifest.parent().unwrap().to_str().unwrap();
    let verified = sb.ost(&["--json", "plugin", "product", "verify", product_dist]);
    assert!(
        verified.status.success(),
        "product verify must cover the outer archive and every member:\n{}",
        out_text(&verified)
    );
    let verified: serde_json::Value = serde_json::from_slice(&verified.stdout).unwrap();
    assert_eq!(verified["data"]["verified"], true);
    assert_eq!(verified["data"]["archive_digest"], first_product_digest);
    assert_eq!(
        verified["data"]["members"],
        serde_json::json!(["schema", "consumer"])
    );
    assert_eq!(verified["data"]["data_files"], 2);

    let install_prefix = sb.work_file("installed-product");
    let install_prefix_arg = install_prefix.to_str().unwrap();
    let installed = sb.ost(&[
        "--json",
        "plugin",
        "product",
        "install",
        product_dist,
        "--prefix",
        install_prefix_arg,
        "--expect-digest",
        &first_product_digest,
    ]);
    assert!(
        installed.status.success(),
        "product install failed:\n{}",
        out_text(&installed)
    );
    for path in [
        "bundles/schema/openstrata.plugin.yaml",
        "bundles/consumer/openstrata.plugin.yaml",
        "openstrata.activation.json",
        "activate.ps1",
        "activate.sh",
        "openstrata_activate.py",
        "openstrata.product-install.json",
        "share/vrm/motion/walk.json",
        "share/vrm/motion/retarget/run.json",
    ] {
        assert!(
            install_prefix.join(path).is_file(),
            "product install omitted {path}"
        );
    }
    assert_eq!(
        std::fs::read(install_prefix.join("share/vrm/motion/walk.json")).unwrap(),
        br#"{"clip":"walk"}"#
    );
    assert!(!install_prefix
        .join("share/vrm/motion/editor-notes.txt")
        .exists());
    let aggregate_activation: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(install_prefix.join("openstrata.activation.json")).unwrap(),
    )
    .unwrap();
    assert!(aggregate_activation["plugin_paths"]
        .as_array()
        .unwrap()
        .iter()
        .any(|path| path == "bundles/schema/plugin/resources/schema"));
    assert!(
        !aggregate_activation["plugin_paths"]
            .as_array()
            .unwrap()
            .iter()
            .any(|path| path == "bundles/consumer/runtime/bundles/schema/plugin/resources/schema"),
        "the product must activate the schema member once, not its embedded copy"
    );
    assert!(
        !aggregate_activation["library_paths"]
            .as_array()
            .unwrap()
            .iter()
            .any(|path| path == "bundles/consumer/runtime/bundles/schema/lib"),
        "the product must use the schema member's library path once"
    );
    assert!(aggregate_activation["library_paths"]
        .as_array()
        .unwrap()
        .iter()
        .any(|path| path == "bundles/consumer/third_party/bin"));

    let imported = sb.ost(&["--json", "artifact", "import", product_dist]);
    assert!(
        imported.status.success(),
        "aggregate must be a first-class registry artifact: {}",
        out_text(&imported)
    );
    let imported: serde_json::Value = serde_json::from_slice(&imported.stdout).unwrap();
    assert_eq!(imported["data"]["artifact"]["kind"], "product");
    std::fs::write(
        sb.work_file("openstrata.renderer.yaml"),
        include_str!("../../../templates/renderer/openstrata.renderer.yaml")
            .replace("{{name}}", "sample")
            .replace("{{Name}}", "Sample"),
    )
    .unwrap();
    let digest = imported["data"]["artifact"]["digest"].as_str().unwrap();
    for input in [product_dist, digest] {
        let preflight = sb.ost(&[
            "--json",
            "renderer",
            "viewport",
            "--preflight",
            "--with",
            input,
        ]);
        assert!(preflight.status.success(), "{}", out_text(&preflight));
        let value: serde_json::Value = serde_json::from_slice(&preflight.stdout).unwrap();
        assert_eq!(
            value["data"]["preflight"]["plugins"]["bundles"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert!(
            value["data"]["preflight"]["plugins"]["inputs"][0]["artifact_digest"]
                .as_str()
                .is_some()
        );
    }
    // A corrupt stored product must be refused before a renderer build starts.
    let object_dir = sb
        .home
        .join("artifacts/objects/sha256")
        .join(digest.strip_prefix("sha256:").unwrap());
    let record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(object_dir.join("record.json")).unwrap()).unwrap();
    std::fs::write(
        object_dir.join(record["archive"].as_str().unwrap()),
        b"corrupt",
    )
    .unwrap();
    let rejected = sb.ost(&[
        "--json",
        "renderer",
        "viewport",
        "--preflight",
        "--with",
        digest,
    ]);
    assert!(
        !rejected.status.success(),
        "corrupt --with product must be refused"
    );
}

/// usd-vrm-plugins report 28 §3: a workspace-built CLI tool is a user-facing
/// deliverable that no bundle requires, so the aggregate product had no member
/// archive that could carry it — a release either omitted the tool or the
/// repository hand-rolled a second packaging path.
#[test]
fn bundle_free_workspace_packages_tools_with_pins_and_json_digests() {
    let sb = Sandbox::new("tool-only-package");
    init_and_pull(&sb);
    let project = sb.work_file("openstrata.toml");
    let source = std::fs::read_to_string(&project).unwrap();
    std::fs::write(
        &project,
        format!("{source}\n[workspace]\nmembers = ['.', 'tools/*']\n"),
    )
    .unwrap();
    let pin = format!("sha256:{}", "ab".repeat(32));
    let tool = sb.work_file("tools/recorder");
    std::fs::create_dir_all(tool.join("bin")).unwrap();
    std::fs::create_dir_all(tool.join("lib")).unwrap();
    std::fs::write(tool.join("openstrata.tool.yaml"), format!(
        "schema: openstrata.tool/v1alpha1\ntool: {{ id: recorder, version: 1.0.0 }}\nexecutables: [recorder]\ndirectories: [bin, lib]\nrequires:\n  libraries:\n    - {{ id: work, version: '>=0.1,<0.2' }}\n    - id: motionRecording\n      version: '1.0.0'\n      artifact: {{ digest: '{pin}' }}\n"
    )).unwrap();
    let executable = format!("recorder{}", std::env::consts::EXE_SUFFIX);
    std::fs::write(tool.join("bin").join(&executable), b"recorder executable").unwrap();
    std::fs::write(tool.join("lib/runtime.bin"), b"runtime library").unwrap();
    let output = sb.ost(&["--json", "plugin", "package", "--workspace"]);
    assert!(output.status.success(), "{}", out_text(&output));
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["data"]["order"], serde_json::json!([]));
    let packages = value["data"]["packages"].as_array().unwrap();
    assert_eq!(packages.len(), 1);
    assert_eq!(packages[0]["member"], "tool");
    let archive = PathBuf::from(packages[0]["archive"].as_str().unwrap());
    assert!(archive.is_file());
    let digest = packages[0]["archive_digest"].as_str().unwrap();
    let manifest: serde_json::Value = serde_json::from_slice(
        &std::fs::read(archive.parent().unwrap().join("manifest.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(manifest["archive_digest"], digest);
    assert_eq!(manifest["kind"], "openstrata.tool");
    assert_eq!(
        manifest["dependencies"]["libraries"][1]["artifact"]["digest"],
        pin
    );
    assert!(manifest["files"]
        .as_array()
        .unwrap()
        .iter()
        .any(|file| file["path"] == "lib/runtime.bin"));
    let imported = sb.ost(&[
        "artifact",
        "import",
        archive.parent().unwrap().to_str().unwrap(),
    ]);
    assert!(imported.status.success(), "{}", out_text(&imported));
    let verified = sb.ost(&["artifact", "verify", digest]);
    assert!(verified.status.success(), "{}", out_text(&verified));
    std::fs::remove_file(tool.join("bin").join(executable)).unwrap();
    let missing = sb.ost(&["--json", "plugin", "package", "--workspace"]);
    assert!(!missing.status.success(), "empty tool package passed");
}

#[test]
fn a_workspace_tool_ships_as_a_product_member() {
    let sb = Sandbox::new("wstool");
    init_and_pull(&sb);
    let out = sb.ost(&[
        "plugin",
        "new",
        "usd-fileformat",
        "consumer",
        "--extension",
        "toy",
    ]);
    assert!(out.status.success(), "scaffold failed:\n{}", out_text(&out));
    let lib = sb.work_file(&format!(
        "consumer/lib/libConsumerFileFormat{}",
        std::env::consts::DLL_SUFFIX
    ));
    std::fs::create_dir_all(lib.parent().unwrap()).unwrap();
    std::fs::write(lib, b"test library marker").unwrap();

    // A tool member: a descriptor plus what the workspace build produced.
    let tool_root = sb.work_file("tools/motion_retarget");
    std::fs::create_dir_all(tool_root.join("bin")).unwrap();
    std::fs::write(
        tool_root.join("openstrata.tool.yaml"),
        "schema: openstrata.tool/v1alpha1\n\
         tool:\n  id: motion_retarget\n  version: 0.4.0\n  license: Apache-2.0\n\
         executables: [motion_retarget]\n\
         directories: [bin]\n",
    )
    .unwrap();
    let exe = if cfg!(windows) {
        "motion_retarget.exe"
    } else {
        "motion_retarget"
    };
    std::fs::write(tool_root.join("bin").join(exe), b"tool bytes").unwrap();

    let out = sb.ost(&["--json", "plugin", "package", "--workspace", "--product"]);
    assert!(
        out.status.success(),
        "workspace package failed:\n{}",
        out_text(&out)
    );
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        value["data"]["tools"],
        serde_json::json!(["motion_retarget"])
    );
    let packages = value["data"]["packages"].as_array().unwrap();
    assert_eq!(
        packages.len(),
        2,
        "the bundle and the tool are both packaged"
    );
    let tool_package = packages
        .iter()
        .find(|p| p["member"] == "tool")
        .expect("the tool is a package of its own");
    assert_eq!(tool_package["name"], "motion_retarget");
    assert_eq!(tool_package["version"], "0.4.0");
    // Never built by `ost build` here, so its origin is recorded honestly
    // rather than claimed as managed.
    assert_eq!(
        tool_package["build_provenance"]["status"], "untracked",
        "an unmanaged tool output must not be laundered as managed"
    );
    assert_eq!(value["data"]["product"]["members"], 2);
    let product_digest = value["data"]["product"]["archive_digest"]
        .as_str()
        .unwrap()
        .to_string();

    // The tool's own dist output has the same shape a bundle's does.
    let tool_manifest =
        find_first(&sb.work_file("tools/motion_retarget/dist"), "manifest.json").unwrap();
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&tool_manifest).unwrap()).unwrap();
    assert_eq!(manifest["kind"], "openstrata.tool");
    assert_eq!(manifest["tool"]["id"], "motion_retarget");
    assert_eq!(
        manifest["component"]["schema"],
        "openstrata.component/v1alpha1"
    );
    assert_eq!(manifest["component"]["kind"], "tool");
    assert_eq!(
        manifest["tool"]["executables"],
        serde_json::json!([format!("bin/{exe}")])
    );

    let product_dist = find_first(&sb.work_file("dist/products"), "manifest.json").unwrap();
    let product_manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&product_dist).unwrap()).unwrap();
    assert_eq!(
        product_manifest["component"]["schema"],
        "openstrata.component/v1alpha1"
    );
    assert!(product_manifest["component"]["provides"]
        .as_array()
        .unwrap()
        .iter()
        .any(|provision| provision["capability"] == "tool:motion_retarget"));
    // Runtime composition consumes the outer archive inventory, not the
    // product install command. Every advertised source must therefore exist
    // there as well as inside the retained, independently verifiable archives.
    let inventory = product_manifest["files"].as_array().unwrap();
    for mapping in product_manifest["component"]["install"].as_array().unwrap() {
        assert!(
            inventory
                .iter()
                .any(|file| file["path"] == mapping["source"]),
            "component install source absent from product inventory: {mapping}"
        );
    }
    assert!(
        !product_manifest["component"]["environment"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["variable"] == "PYTHONPATH"),
        "members without Python payload must not advertise empty search paths"
    );
    let product_dist = product_dist.parent().unwrap().to_str().unwrap();
    let verified = sb.ost(&["--json", "plugin", "product", "verify", product_dist]);
    assert!(
        verified.status.success(),
        "a product with a tool member must verify:\n{}",
        out_text(&verified)
    );
    let verified: serde_json::Value = serde_json::from_slice(&verified.stdout).unwrap();
    assert_eq!(
        verified["data"]["members"],
        serde_json::json!(["consumer", "motion_retarget"]),
        "tools are composed after the bundles"
    );

    let prefix = sb.work_file("installed-product");
    let installed = sb.ost(&[
        "--json",
        "plugin",
        "product",
        "install",
        product_dist,
        "--prefix",
        prefix.to_str().unwrap(),
        "--expect-digest",
        &product_digest,
    ]);
    assert!(
        installed.status.success(),
        "product install failed:\n{}",
        out_text(&installed)
    );
    // The deliverable is installed where a user can run it, beside the bundles.
    assert!(
        prefix.join("tools/motion_retarget/bin").join(exe).is_file(),
        "the tool executable must reach the installed prefix"
    );
    assert!(prefix
        .join("bundles/consumer/openstrata.plugin.yaml")
        .is_file());
    let activation: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(prefix.join("openstrata.activation.json")).unwrap(),
    )
    .unwrap();
    assert!(
        activation["library_paths"]
            .as_array()
            .unwrap()
            .iter()
            .any(|path| path == "tools/motion_retarget/bin"),
        "the tool's directories join the aggregate loader path: {activation}"
    );
}

/// Documents that no path bakes host separators into a portable artifact.
#[test]
fn packaged_dependency_paths_are_forward_slashed() {
    let sb = Sandbox::new("wspaths");
    init_and_pull(&sb);
    let scaffold = sb.ost(&[
        "plugin",
        "new",
        "usd-fileformat",
        "consumer",
        "--extension",
        "toy",
    ]);
    assert!(scaffold.status.success(), "{}", out_text(&scaffold));

    let lib = sb.work_file(&format!(
        "consumer/lib/libConsumerFileFormat{}",
        std::env::consts::DLL_SUFFIX
    ));
    std::fs::create_dir_all(lib.parent().unwrap()).unwrap();
    std::fs::write(lib, b"test library marker").unwrap();

    let manifest_path = sb.work_file("consumer/openstrata.plugin.yaml");
    let source = std::fs::read_to_string(&manifest_path).unwrap();
    let source = source.replace(
        "requires:\n  capabilities: [usd-stage-read]\n",
        "requires:\n  capabilities: [usd-stage-read]\n  libraries:\n    - { id: container, version: '>=1.0,<2.0' }\n",
    );
    std::fs::write(
        &manifest_path,
        format!("manifest:\n  schema: openstrata.plugin/v1alpha1\n{source}"),
    )
    .unwrap();
    std::fs::create_dir_all(sb.work_file("container")).unwrap();
    std::fs::write(
        sb.work_file("container/openstrata.library.yaml"),
        "schema: openstrata.library/v1alpha1\nlibrary:\n  id: container\n  version: 1.2.0\ncmake:\n  package: Container\n  target: Container::container\nruntime:\n  directories: [bin]\n",
    )
    .unwrap();

    let out = sb.ost(&["--json", "plugin", "test", "--workspace", "--up-to", "1"]);
    assert!(out.status.success(), "{}", out_text(&out));

    // Every recorded path in the evidence document uses `/`, whatever host
    // produced it: this file is read on machines that never saw `\`.
    if let Some(evidence) = find_first(&sb.work, "dependencies.json") {
        let text = std::fs::read_to_string(evidence).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        for library in value["libraries"].as_array().into_iter().flatten() {
            for key in ["descriptor", "prefix"] {
                if let Some(path) = library[key].as_str() {
                    assert!(!path.contains('\\'), "{key} kept host separators: {path}");
                }
            }
            for directory in library["runtime_directories"]
                .as_array()
                .into_iter()
                .flatten()
            {
                let path = directory.as_str().unwrap_or_default();
                assert!(!path.contains('\\'), "runtime dir kept separators: {path}");
            }
        }
    }
}

#[test]
fn plain_library_dependencies_validate_inspect_and_render_build_order() {
    let sb = Sandbox::new("wslibrary");
    init_and_pull(&sb);
    let scaffold = sb.ost(&[
        "plugin",
        "new",
        "usd-fileformat",
        "consumer",
        "--extension",
        "toy",
    ]);
    assert!(scaffold.status.success(), "{}", out_text(&scaffold));

    let manifest_path = sb.work_file("consumer/openstrata.plugin.yaml");
    let source = std::fs::read_to_string(&manifest_path).unwrap();
    let source = source.replace(
        "requires:\n  capabilities: [usd-stage-read]\n",
        "requires:\n  capabilities: [usd-stage-read]\n  libraries:\n    - { id: container, version: '>=1.0,<2.0' }\n",
    );
    std::fs::write(
        &manifest_path,
        format!("manifest:\n  schema: openstrata.plugin/v1alpha1\n{source}"),
    )
    .unwrap();

    let library_root = sb.work_file("libs/container");
    std::fs::create_dir_all(&library_root).unwrap();
    std::fs::write(
        library_root.join("openstrata.library.yaml"),
        format!(
            "schema: openstrata.library/v1alpha1\nlibrary: {{ id: container, version: 1.2.0 }}\ncmake: {{ package: container, target: 'container::container' }}\nruntime:\n  directories: [bin, lib]\n  required_files:\n    {}: ['bin/container{}']\n",
            std::env::consts::OS,
            std::env::consts::DLL_SUFFIX
        ),
    )
    .unwrap();
    std::fs::write(
        library_root.join("CMakeLists.txt"),
        "cmake_minimum_required(VERSION 3.23)\nproject(container LANGUAGES CXX)\nadd_library(container SHARED container.cpp)\ninstall(TARGETS container EXPORT containerTargets)\n",
    )
    .unwrap();
    std::fs::write(
        library_root.join("container.cpp"),
        "int container() { return 1; }\n",
    )
    .unwrap();
    let plugin_library = sb.work_file(&format!(
        "consumer/lib/{}ConsumerFileFormat{}",
        "lib",
        std::env::consts::DLL_SUFFIX
    ));
    std::fs::create_dir_all(plugin_library.parent().unwrap()).unwrap();
    std::fs::write(plugin_library, b"test library marker").unwrap();

    let inspect = sb.ost(&["--json", "plugin", "inspect", "consumer"]);
    assert!(inspect.status.success(), "{}", out_text(&inspect));
    let value: serde_json::Value = serde_json::from_slice(&inspect.stdout).unwrap();
    assert_eq!(value["data"]["libraries"][0]["id"], "container");
    assert_eq!(value["data"]["libraries"][0]["version"], "1.2.0");
    assert_eq!(
        value["data"]["libraries"][0]["cmake_target"],
        "container::container"
    );

    let build = sb.ost(&["plugin", "build", "consumer", "--dry-run"]);
    assert!(build.status.success(), "{}", out_text(&build));
    let plan = out_text(&build);
    assert!(plan.contains("== build library container =="), "{plan}");
    assert!(plan.contains("libs/container"), "{plan}");
    assert!(plan.contains("workspace-prefix"), "{plan}");
    assert!(
        plan.find("== build library container ==") < plan.find("== build primary consumer =="),
        "library must install before the consumer configures: {plan}"
    );

    let workspace = sb.ost(&["--json", "plugin", "test", "--workspace", "--up-to", "1"]);
    assert!(workspace.status.success(), "{}", out_text(&workspace));
    let value: serde_json::Value = serde_json::from_slice(&workspace.stdout).unwrap();
    assert_eq!(value["data"]["graph"]["libraries"][0]["id"], "container");
    assert_eq!(
        value["data"]["graph"]["library_edges"][0]["from"],
        "consumer"
    );

    let plan = sb.ost(&["plugin", "build-libraries", "--dry-run"]);
    assert!(plan.status.success(), "{}", out_text(&plan));
    assert!(out_text(&plan).contains("container"));
    assert!(out_text(&plan).contains("workspace-prefix"));

    // Model the per-library install snapshot and leave a different file in the
    // mutable workspace prefix. Packaging must use only the library's own bytes.
    let consumer_target = single_target_dir(&sb.work_file("consumer"));
    let target_id = consumer_target.file_name().unwrap();
    let installed_bin = library_root
        .join(".strata/targets")
        .join(target_id)
        .join("workspace-library-prefix/bin");
    if ost_core::tools::which("cmake").is_some() && ost_core::tools::which("ninja").is_some() {
        // Exercise the generated CI step on an empty snapshot directory. NONE
        // lets this install-only fixture run without a native SDK or compiler.
        assert!(!installed_bin.exists());
        std::fs::write(library_root.join("CMakeLists.txt"), format!(
            "cmake_minimum_required(VERSION 3.23)\nproject(container NONE)\ninstall(FILES container.cpp DESTINATION bin RENAME container{})\ninstall(FILES CMakeLists.txt DESTINATION lib/cmake/container RENAME containerConfig.cmake)\n",
            std::env::consts::DLL_SUFFIX
        )).unwrap();
        let prepared = sb.ost(&["plugin", "build-libraries"]);
        assert!(prepared.status.success(), "{}", out_text(&prepared));
        assert!(installed_bin
            .parent()
            .unwrap()
            .join(".openstrata-installed-files")
            .is_file());
    } else {
        std::fs::create_dir_all(&installed_bin).unwrap();
        std::fs::write(
            installed_bin.join(format!("container{}", std::env::consts::DLL_SUFFIX)),
            b"plain library runtime marker",
        )
        .unwrap();
        let installed_config = installed_bin
            .parent()
            .unwrap()
            .join("lib/cmake/container/containerConfig.cmake");
        std::fs::create_dir_all(installed_config.parent().unwrap()).unwrap();
        std::fs::write(&installed_config, b"# installed CMake package").unwrap();
        std::fs::write(
            installed_bin
                .parent()
                .unwrap()
                .join(".openstrata-installed-files"),
            format!(
                "bin/container{}\nlib/cmake/container/containerConfig.cmake\n",
                std::env::consts::DLL_SUFFIX
            ),
        )
        .unwrap();
    }
    std::fs::write(installed_bin.join("unrecorded-marker"), b"unrecorded").unwrap();
    let shared_bin = sb
        .work_file(".strata/targets")
        .join(target_id)
        .join("workspace-prefix/bin");
    std::fs::create_dir_all(&shared_bin).unwrap();
    std::fs::write(shared_bin.join("unrelated-library-marker"), b"unrelated").unwrap();
    let package = sb.ost(&["plugin", "package", "consumer"]);
    assert!(package.status.success(), "{}", out_text(&package));
    let package_manifest = find_first(&sb.work_file("consumer/dist"), "manifest.json").unwrap();
    let value: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(package_manifest).unwrap()).unwrap();
    assert_eq!(value["dependencies"]["libraries"][0]["id"], "container");
    assert_eq!(
        value["dependencies"]["libraries"][0]["required_files"],
        serde_json::json!([format!(
            "runtime/libraries/container/bin/container{}",
            std::env::consts::DLL_SUFFIX
        )])
    );
    let recorded_files = value["dependencies"]["libraries"][0]["files"]
        .as_array()
        .expect("packaged library file inventory");
    assert!(recorded_files.iter().any(|path| {
        path.as_str()
            .is_some_and(|path| path.contains("runtime/libraries/container/bin/container"))
    }));
    for path in recorded_files {
        assert!(
            value["files"]
                .as_array()
                .unwrap()
                .iter()
                .any(|file| { file["path"].as_str() == path.as_str() }),
            "library file {path} is absent from the package inventory"
        );
    }
    assert!(value["files"].as_array().unwrap().iter().any(|file| {
        file["path"]
            .as_str()
            .is_some_and(|path| path.contains("runtime/libraries/container/bin/container"))
    }));
    assert!(value["files"].as_array().unwrap().iter().any(|file| {
        file["path"] == "runtime/libraries/container/lib/cmake/container/containerConfig.cmake"
    }));
    assert!(!value["files"].as_array().unwrap().iter().any(|file| {
        file["path"].as_str().is_some_and(|path| {
            path.contains("unrelated-library-marker") || path.contains("unrecorded-marker")
        })
    }));
    let workspace_package = sb.ost(&["plugin", "package", "--workspace", "--product"]);
    assert!(
        workspace_package.status.success(),
        "{}",
        out_text(&workspace_package)
    );
    let product_manifest = find_first(&sb.work_file("dist/products"), "manifest.json").unwrap();
    let product_dist = product_manifest.parent().unwrap().to_str().unwrap();
    let verified = sb.ost(&["plugin", "product", "verify", product_dist]);
    assert!(verified.status.success(), "{}", out_text(&verified));
    let inventory = installed_bin
        .parent()
        .unwrap()
        .join(".openstrata-installed-files");
    let recorded = std::fs::read_to_string(&inventory).unwrap();
    std::fs::write(&inventory, "lib/cmake/container/containerConfig.cmake\n").unwrap();
    let undeclared = sb.ost(&["plugin", "package", "consumer"]);
    assert!(!undeclared.status.success(), "{}", out_text(&undeclared));
    assert!(
        out_text(&undeclared).contains("WORKSPACE_LIBRARY_RUNTIME_MISSING"),
        "{}",
        out_text(&undeclared)
    );
    std::fs::write(&inventory, recorded).unwrap();
    let source_test = sb.ost(&["--json", "plugin", "test", "consumer", "--up-to", "1"]);
    assert!(source_test.status.success(), "{}", out_text(&source_test));
    let source_evidence: serde_json::Value = serde_json::from_slice(&source_test.stdout).unwrap();
    assert!(
        source_evidence["data"]["libraries"][0]["runtime_directories"]
            .as_array()
            .unwrap()
            .iter()
            .any(|path| path
                .as_str()
                .is_some_and(|path| path.contains("workspace-library-prefix/bin")))
    );
    std::fs::remove_file(installed_bin.join(format!("container{}", std::env::consts::DLL_SUFFIX)))
        .unwrap();
    let missing = sb.ost(&["plugin", "package", "consumer"]);
    assert!(!missing.status.success(), "{}", out_text(&missing));
    assert!(
        out_text(&missing).contains("WORKSPACE_LIBRARY_RUNTIME_MISSING"),
        "{}",
        out_text(&missing)
    );
    let missing_test = sb.ost(&["--json", "plugin", "test", "consumer", "--up-to", "2"]);
    assert!(
        !missing_test.status.success(),
        "{}",
        out_text(&missing_test)
    );
    let missing_test_error: serde_json::Value =
        serde_json::from_slice(&missing_test.stdout).unwrap();
    assert_eq!(
        missing_test_error["error"]["code"],
        "WORKSPACE_LIBRARY_RUNTIME_MISSING"
    );
    let packaged_test = sb.ost(&[
        "--json",
        "plugin",
        "test",
        "consumer",
        "--from-package",
        "--up-to",
        "1",
    ]);
    assert!(
        packaged_test.status.success(),
        "{}",
        out_text(&packaged_test)
    );
}

/// A packaged manifest keeps its `requires.bundles` edges, so a bundle
/// standing alone (an extracted package, a single-bundle checkout) must not
/// fail workspace graph validation for siblings that are not there.
#[test]
fn bundle_with_dependencies_but_no_siblings_stays_standalone() {
    let sb = Sandbox::new("standalone-deps");
    init_and_pull(&sb);
    let scaffold = sb.ost(&[
        "plugin",
        "new",
        "usd-fileformat",
        "consumer",
        "--extension",
        "toy",
    ]);
    assert!(scaffold.status.success(), "{}", out_text(&scaffold));

    let manifest_path = sb.work_file("consumer/openstrata.plugin.yaml");
    let source = std::fs::read_to_string(&manifest_path).unwrap();
    let source = source.replace(
        "requires:\n  capabilities: [usd-stage-read]\n",
        "requires:\n  capabilities: [usd-stage-read]\n  bundles:\n    - { id: companion, version: '>=1.0,<2.0' }\n",
    );
    std::fs::write(
        &manifest_path,
        format!("manifest:\n  schema: openstrata.plugin/v1alpha1\n{source}"),
    )
    .unwrap();
    let plugin_library = sb.work_file(&format!(
        "consumer/lib/{}ConsumerFileFormat{}",
        "lib",
        std::env::consts::DLL_SUFFIX
    ));
    std::fs::create_dir_all(plugin_library.parent().unwrap()).unwrap();
    std::fs::write(plugin_library, b"test library marker").unwrap();

    let inspect = sb.ost(&["--json", "plugin", "inspect", "consumer"]);
    assert!(
        inspect.status.success(),
        "a lone bundle with declared edges must stay inspectable:\n{}",
        out_text(&inspect)
    );
    let value: serde_json::Value = serde_json::from_slice(&inspect.stdout).unwrap();
    assert!(value["data"]["libraries"].is_null());
}

/// Inside a generated CI job the `OST_CI_*` variables travel into every
/// written report as a `ci` evidence block, so the report records which
/// support cell it proves; outside CI the block is absent.
#[test]
fn report_records_ci_evidence_from_the_env_contract() {
    let sb = Sandbox::new("cievidence");
    init_and_pull(&sb);
    let scaffold = sb.ost(&["plugin", "new", "usd-schema", "alpha"]);
    assert!(
        scaffold.status.success(),
        "scaffold failed:\n{}",
        out_text(&scaffold)
    );

    let digest = format!("sha256:{}", "ab".repeat(32));
    let out = sb.ost_env(
        &["--json", "plugin", "test", "alpha", "--up-to", "1"],
        &[
            ("OST_CI_CELL", "alpha-pr-windows"),
            ("OST_CI_LANE", "pull_request"),
            ("OST_CI_RUNNER_PROFILE", "windows-hosted"),
            ("OST_CI_RUNS_ON", "windows-2022"),
            ("OST_CI_RUNTIME_ARTIFACT", digest.as_str()),
            ("OST_CI_MINIMUM_TRUST", "attested"),
        ],
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["ok"], true, "test passes: {v}");
    let ci = &v["data"]["ci"];
    assert_eq!(ci["cell"], "alpha-pr-windows");
    assert_eq!(ci["lane"], "pull_request");
    assert_eq!(ci["runner_profile"], "windows-hosted");
    assert_eq!(ci["runtime_artifact"], digest);
    assert_eq!(ci["minimum_trust"], "attested");
    // The unset variable records as null, not a missing key.
    assert!(ci["plugin_artifact"].is_null());

    // The on-disk report.json carries the same evidence.
    let report_dir = v["data"]["report_dir"].as_str().unwrap();
    let report: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(Path::new(report_dir).join("report.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(report["ci"]["cell"], "alpha-pr-windows");

    // Outside CI (no OST_CI_CELL) the block is absent entirely.
    let out = sb.ost(&["--json", "plugin", "test", "alpha", "--up-to", "1"]);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(v["data"].get("ci").is_none(), "no ci block outside CI: {v}");
}

/// `ost lock` pins extensions from the pulled runtime's manifest — the same
/// source of truth `runtime show` reports — so an install whose recorded
/// extension version drifts (e.g. a re-adopted newer OpenUSD) makes
/// `lock --check` fail instead of silently agreeing with the catalog's
/// certified point (dogfooding report #8: runtime 26.08, lock 25.05.01,
/// `--check` still `up_to_date: true`).
#[test]
fn lock_pins_extensions_from_the_runtime_manifest() {
    let sb = Sandbox::new("lockext");
    init_and_pull(&sb);

    let lock = sb.ost(&["lock"]);
    assert!(lock.status.success(), "lock failed:\n{}", out_text(&lock));
    let check = sb.ost(&["lock", "--check"]);
    assert!(
        check.status.success(),
        "fresh lock is up to date:\n{}",
        out_text(&check)
    );

    // Simulate install drift: rewrite the manifest's openusd version the way
    // a re-adopt of a newer install would record it.
    let manifest_path = find_first(&sb.home, "runtime.json").expect("pulled runtime manifest");
    let mut doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
    let ext = doc["extensions"]
        .as_array_mut()
        .expect("manifest records extensions")
        .iter_mut()
        .find(|e| e["id"] == "openusd")
        .expect("openusd extension recorded");
    ext["version"] = "99.99".into();
    std::fs::write(&manifest_path, serde_json::to_string_pretty(&doc).unwrap()).unwrap();

    let explained = sb.ost(&["--json", "runtime", "explain", "cy2026", "--profile", "usd"]);
    assert!(explained.status.success(), "{}", out_text(&explained));
    let explained: serde_json::Value = serde_json::from_slice(&explained.stdout).unwrap();
    let extension = explained["data"]["extensions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["id"] == "openusd")
        .unwrap();
    assert_eq!(extension["version"], "99.99");
    assert!(extension["certified"].is_null());
    assert_eq!(explained["data"]["version_source"], "installed-runtime");

    // The drift is visible to --check ...
    let check = sb.ost(&["lock", "--check"]);
    assert!(
        !check.status.success(),
        "stale lock must fail --check after manifest drift:\n{}",
        out_text(&check)
    );

    // ... and a refresh pins the manifest's version, not the catalog's.
    let relock = sb.ost(&["lock"]);
    assert!(
        relock.status.success(),
        "relock failed:\n{}",
        out_text(&relock)
    );
    let lock_text = std::fs::read_to_string(sb.work_file("strata.lock")).unwrap();
    assert!(
        lock_text.contains("99.99"),
        "lock records the runtime manifest's extension version:\n{lock_text}"
    );
}

#[test]
fn lock_check_compares_the_normalized_contract() {
    let sb = Sandbox::new("lock-semantic-check");
    init_and_pull(&sb);

    let lock = sb.ost(&["lock"]);
    assert!(lock.status.success(), "lock failed:\n{}", out_text(&lock));
    let path = sb.work_file("strata.lock");
    let value: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    std::fs::write(&path, serde_json::to_string(&value).unwrap()).unwrap();

    let check = sb.ost(&["--json", "lock", "--check"]);
    assert!(
        check.status.success(),
        "format-only lock changes are not drift:\n{}",
        out_text(&check)
    );
    let report: serde_json::Value = serde_json::from_slice(&check.stdout).unwrap();
    assert_eq!(report["data"]["up_to_date"], true);

    let mut changed = value;
    changed["runtime"]["id"] = "different-runtime".into();
    std::fs::write(&path, serde_json::to_string_pretty(&changed).unwrap()).unwrap();
    let check = sb.ost(&["--json", "lock", "--check"]);
    assert_eq!(check.status.code(), Some(5), "{}", out_text(&check));
}

#[test]
fn alternate_profile_locks_preserve_the_workspace_pin_and_gate_packages() {
    let sb = Sandbox::new("profile-lock");
    init_and_pull(&sb);
    for args in [
        vec!["configure"],
        vec!["runtime", "pull", "cy2026", "--profile", "lookdev"],
    ] {
        let out = sb.ost(&args);
        assert!(out.status.success(), "{}", out_text(&out));
    }
    let original = std::fs::read(sb.work_file("strata.lock")).unwrap();
    for args in [
        vec!["configure", "--profile", "lookdev"],
        vec!["lock", "--profile", "lookdev"],
        vec!["lock", "--profile", "lookdev", "--check"],
        vec!["lock", "--check"],
    ] {
        let out = sb.ost(&args);
        assert!(out.status.success(), "{}", out_text(&out));
        assert_eq!(
            std::fs::read(sb.work_file("strata.lock")).unwrap(),
            original
        );
    }
    let alternate = std::fs::read_dir(&sb.work)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("strata.openstrata-")
        })
        .unwrap();
    let mut lock: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&alternate).unwrap()).unwrap();
    assert_eq!(lock["runtime"]["profile"], "lookdev");
    lock["runtime"]["digest"] = format!("sha256:{}", "ab".repeat(32)).into();
    std::fs::write(&alternate, serde_json::to_vec(&lock).unwrap()).unwrap();
    let new = sb.ost(&[
        "plugin",
        "new",
        "usd-fileformat",
        "toy",
        "--extension",
        "toy",
    ]);
    assert!(new.status.success(), "{}", out_text(&new));
    let package = sb.ost(&["--json", "plugin", "package", "toy", "--profile", "lookdev"]);
    assert!(
        out_text(&package).contains("PACKAGE_RUNTIME_LOCK_MISMATCH"),
        "{}",
        out_text(&package)
    );
    assert_eq!(
        std::fs::read(sb.work_file("strata.lock")).unwrap(),
        original
    );
}

/// Find the first file under `dir` whose name ends with `suffix`.
fn find_first(dir: &Path, suffix: &str) -> Option<PathBuf> {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p
                .file_name()
                .map(|n| n.to_string_lossy().ends_with(suffix))
                .unwrap_or(false)
            {
                return Some(p);
            }
        }
    }
    None
}

#[test]
fn renderer_viewport_preflight_preserves_intent_adapters_and_isolates_its_tree() {
    let sb = Sandbox::new("vp");
    let init = sb.ost(&[
        "init",
        "--platform",
        "cy2026",
        "--template",
        "renderer",
        "--name",
        "sample-renderer",
    ]);
    assert!(init.status.success(), "{}", out_text(&init));
    let pull = sb.ost(&["runtime", "pull", "cy2026", "--profile", "usd"]);
    assert!(pull.status.success(), "{}", out_text(&pull));
    let project = sb.work_file("openstrata.toml");
    let original = std::fs::read_to_string(&project).unwrap();
    let declarations = "\n[build.intents.hydra.cache]\nSAMPLERENDERER_ENABLE_HYDRA2 = { type = 'BOOL', value = true }\n";
    std::fs::write(&project, format!("{original}{declarations}")).unwrap();
    let schema = sb.ost(&["plugin", "new", "usd-schema", "schema"]);
    assert!(schema.status.success(), "{}", out_text(&schema));
    for declared in [
        "",
        "OST_RENDERER_ADAPTERS = { type = 'STRING', value = 'hydra2' }\n",
        "OST_RENDERER_ADAPTERS = { type = 'STRING', value = 'hydra2;viewport' }\n",
    ] {
        std::fs::write(&project, format!("{original}{declarations}{declared}")).unwrap();
        let preflight = sb.ost(&[
            "--json",
            "renderer",
            "viewport",
            "--preflight",
            "--intent",
            "hydra",
            "--profile",
            "usd",
            "--with",
            "schema",
            "--",
            "--stage",
            "scene",
        ]);
        assert!(preflight.status.success(), "{}", out_text(&preflight));
        let value: serde_json::Value = serde_json::from_slice(&preflight.stdout).unwrap();
        let data = &value["data"]["preflight"];
        assert_eq!(data["intent"]["name"], "hydra--renderer-viewport");
        assert_eq!(
            data["intent"]["cache"]["SAMPLERENDERER_ENABLE_HYDRA2"]["value"],
            "ON"
        );
        assert!(data["intent"]["cache"]["OST_RENDERER_ADAPTERS"]["value"]
            .as_str()
            .unwrap()
            .contains("viewport"));
        if !declared.is_empty() {
            assert_eq!(
                data["intent"]["cache"]["OST_RENDERER_ADAPTERS"]["value"],
                "hydra2;viewport"
            );
        }
        assert!(data["build_dir"]
            .as_str()
            .unwrap()
            .ends_with("--hydra--renderer-viewport"));
        assert_eq!(data["plugins"]["bundles"][0]["name"], "schema");
        assert!(
            !sb.work_file("build").exists(),
            "preflight must not configure a build tree"
        );
    }
    // Execute the actual template adapter option block: an explicit Hydra ON
    // must survive a viewport-only workflow request.
    if ost_core::tools::which("cmake").is_some() {
        let cmake = include_str!("../../../templates/renderer/CMakeLists.txt");
        let start = cmake.find("set(OST_RENDERER_ADAPTERS").unwrap();
        let end = cmake.find("option({{NAME}}_BUILD_TESTS").unwrap();
        let block = cmake[start..end].replace("{{NAME}}", "SAMPLE");
        let script = format!("cmake_minimum_required(VERSION 3.23)\nset(SAMPLE_ENABLE_HYDRA2 ON CACHE BOOL \"\")\nset(OST_RENDERER_ADAPTERS viewport CACHE STRING \"\")\n{block}\nif(NOT SAMPLE_ENABLE_HYDRA2 OR NOT SAMPLE_ENABLE_VIEWPORT)\nmessage(FATAL_ERROR \"adapter option lost\")\nendif()\n");
        let path = sb.work_file("adapter-options.cmake");
        std::fs::write(&path, script).unwrap();
        let configured = Command::new("cmake").arg("-P").arg(path).output().unwrap();
        assert!(configured.status.success(), "{}", out_text(&configured));
    }
}

#[test]
fn renderer_viewport_launch_keeps_the_ordinary_tree_and_composes_plugins() {
    if cfg!(windows) && std::env::var_os(NATIVE_LIFECYCLE_ENV).is_none() {
        eprintln!("skipping native viewport fixture: set {NATIVE_LIFECYCLE_ENV}=1");
        return;
    }
    let Some(cmake) = ost_core::tools::which("cmake") else {
        return;
    };
    let generator = if cfg!(windows) {
        let capabilities = Command::new(&cmake)
            .args(["-E", "capabilities"])
            .output()
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&capabilities.stdout).unwrap();
        let Some(generator) = value["generators"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|g| g["name"].as_str())
            .filter(|g| g.starts_with("Visual Studio "))
            .max()
            .map(str::to_owned)
        else {
            return;
        };
        generator
    } else {
        if native_lifecycle_ready().is_err() {
            return;
        }
        "Ninja".into()
    };
    let sb = Sandbox::new("vp-run");
    let init = sb.ost(&[
        "init",
        "--platform",
        "cy2026",
        "--template",
        "renderer",
        "--name",
        "sample-renderer",
    ]);
    assert!(init.status.success(), "{}", out_text(&init));
    let pull = sb.ost(&["runtime", "pull", "cy2026", "--profile", "usd"]);
    assert!(pull.status.success(), "{}", out_text(&pull));
    let schema = sb.ost(&["plugin", "new", "usd-schema", "schema"]);
    assert!(schema.status.success(), "{}", out_text(&schema));
    let project = sb.work_file("openstrata.toml");
    let original = std::fs::read_to_string(&project).unwrap();
    std::fs::write(&project, format!("{original}\n[build.intents.hydra.cache]\nSAMPLERENDERER_ENABLE_HYDRA2 = {{ type = 'BOOL', value = true }}\n")).unwrap();
    let template = include_str!("../../../templates/renderer/CMakeLists.txt");
    let start = template.find("set(OST_RENDERER_ADAPTERS").unwrap();
    let end = template.find("option({{NAME}}_BUILD_TESTS").unwrap();
    let options = template[start..end].replace("{{NAME}}", "SAMPLERENDERER");
    let cmake_source = format!(
        r#"cmake_minimum_required(VERSION 3.24)
project(sample LANGUAGES CXX)
{options}
add_executable(sample-renderer-headless main.cpp)
if(SAMPLERENDERER_ENABLE_VIEWPORT)
  add_executable(sample-renderer-viewport main.cpp)
endif()
"#
    );
    std::fs::write(sb.work_file("CMakeLists.txt"), cmake_source).unwrap();
    std::fs::write(
        sb.work_file("main.cpp"),
        r#"#include <cstdlib>
#include <iostream>
int main() {
    const char* path = std::getenv("PXR_PLUGINPATH_NAME");
    std::cout << "PXR_PLUGINPATH_NAME:" << (path ? path : "") << std::endl;
    return 0;
}
"#,
    )
    .unwrap();
    let normal = sb.ost(&[
        "build",
        "--intent",
        "hydra",
        "--profile",
        "usd",
        "--generator",
        &generator,
    ]);
    assert!(normal.status.success(), "{}", out_text(&normal));
    let target = single_target_dir(&sb.work);
    let id = target.file_name().unwrap().to_str().unwrap();
    let ordinary = sb.work_file(&format!("build/{id}--hydra"));
    let before = snapshot(&ordinary);
    let launched = sb.ost(&[
        "--json",
        "renderer",
        "viewport",
        "--intent",
        "hydra",
        "--profile",
        "usd",
        "--generator",
        &generator,
        "--with",
        "schema",
    ]);
    assert!(launched.status.success(), "{}", out_text(&launched));
    assert_eq!(
        snapshot(&ordinary),
        before,
        "viewport must preserve the ordinary build tree byte-for-byte"
    );
    let value: serde_json::Value = serde_json::from_slice(&launched.stdout).unwrap();
    let launch = &value["data"]["launch"];
    assert!(launch["stdout"].as_str().unwrap().contains("schema"));
    assert_eq!(launch["plugins"]["bundles"][0]["name"], "schema");
    let tree = PathBuf::from(launch["build_dir"].as_str().unwrap());
    let cache = std::fs::read_to_string(tree.join("CMakeCache.txt")).unwrap();
    assert!(cache.contains("SAMPLERENDERER_ENABLE_HYDRA2:BOOL=ON"));
    assert!(cache.contains("SAMPLERENDERER_ENABLE_VIEWPORT:BOOL=ON"));
    let validate = sb.ost(&[
        "--json",
        "validate",
        "--intent",
        "hydra--renderer-viewport",
        "--profile",
        "usd",
    ]);
    assert!(validate.status.success(), "{}", out_text(&validate));
    let normal_again = sb.ost(&[
        "build",
        "--intent",
        "hydra",
        "--profile",
        "usd",
        "--generator",
        &generator,
    ]);
    assert!(normal_again.status.success(), "{}", out_text(&normal_again));
    assert!(std::fs::read_to_string(ordinary.join("CMakeCache.txt"))
        .unwrap()
        .contains("SAMPLERENDERER_ENABLE_VIEWPORT:BOOL=OFF"));
}
