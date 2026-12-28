// SPDX-License-Identifier: Apache-2.0
//! Runtime validation (§18.1).
//!
//! "Installed is not enough" (§3.4): a pulled runtime is only *certified* once
//! it passes validation. This module runs the minimal structural checks that
//! apply to the local backend — schema, digest integrity, and layout — and
//! produces a report. Richer checks (Python import, native library load, USD
//! stage open) arrive with the real artifact backend and the USD phase.

use camino::Utf8Path;

use crate::manifest::RuntimeManifest;

const SCHEMA_GEN_MODULES: &[&str] = &["jinja2", "markupsafe"];
const SCHEMA_GEN_PACKAGES: &[&str] = &["jinja2", "MarkupSafe"];

/// One named validation check and its outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub name: &'static str,
    pub passed: bool,
    /// Whether the check could not run here, as opposed to running and passing.
    /// A skipped check never fails validation, and never claims to have proved
    /// anything either — "not required" and "not checked" are different answers.
    pub skipped: bool,
    /// Context shown on failure (or extra info on success).
    pub detail: Option<String>,
}

impl Check {
    fn pass(name: &'static str) -> Check {
        Check {
            name,
            passed: true,
            skipped: false,
            detail: None,
        }
    }
    fn fail(name: &'static str, detail: impl Into<String>) -> Check {
        Check {
            name,
            passed: false,
            skipped: false,
            detail: Some(detail.into()),
        }
    }

    /// A check that could not run, with the missing precondition named.
    pub fn skip(name: &'static str, detail: impl Into<String>) -> Check {
        Check {
            name,
            passed: true,
            skipped: true,
            detail: Some(detail.into()),
        }
    }

    /// The status word for this check, for human and machine output alike.
    pub fn status(&self) -> &'static str {
        match (self.passed, self.skipped) {
            (_, true) => "skip",
            (true, false) => "pass",
            (false, false) => "fail",
        }
    }
}

/// The result of validating a runtime.
#[derive(Debug, Clone)]
pub struct ValidationReport {
    pub checks: Vec<Check>,
}

impl ValidationReport {
    pub fn passed(&self) -> bool {
        self.checks.iter().all(|c| c.passed)
    }
}

/// Validate a pulled runtime at `prefix` against its `manifest`.
pub fn validate(prefix: &Utf8Path, manifest: &RuntimeManifest) -> ValidationReport {
    let mut checks = Vec::new();

    // 1. Schema version is one we understand.
    if manifest.schema == RuntimeManifest::SCHEMA_VERSION {
        checks.push(Check::pass("manifest-schema"));
    } else {
        checks.push(Check::fail(
            "manifest-schema",
            format!(
                "manifest schema {} != expected {}",
                manifest.schema,
                RuntimeManifest::SCHEMA_VERSION
            ),
        ));
    }

    // 2. The stored digest matches a fresh recomputation.
    let recomputed = manifest.compute_digest();
    if recomputed == manifest.digest {
        checks.push(Check::pass("digest-integrity"));
    } else {
        checks.push(Check::fail(
            "digest-integrity",
            format!("recomputed {recomputed} != stored {}", manifest.digest),
        ));
    }

    match manifest
        .openusd_compatibility
        .as_ref()
        .and_then(ost_platform::ResolvedOpenUsdCompatibility::verification_failure)
    {
        None => checks.push(Check::pass("openusd-compatibility-identity")),
        // Name the provider and which of the two conditions held: a check that
        // says only "unverified or contradictory" points at the artifact and at
        // the tool reading it in the same breath (report 36 §7.1).
        Some(failure) => checks.push(Check::fail(
            "openusd-compatibility-identity",
            format!("OpenUSD compatibility identity is not verifiable: {failure}"),
        )),
    }

    if manifest.openusd_verification.is_supported() {
        checks.push(Check::pass("openusd-verification-schema"));
    } else {
        checks.push(Check::fail(
            "openusd-verification-schema",
            format!(
                "OpenUSD verification schema {} != expected 1",
                manifest.openusd_verification.schema
            ),
        ));
    }

    // 3. Every declared layout directory exists on disk. Real runtimes must
    // also retain the primary bin/lib contents: a temporary-file cleaner can
    // leave the directory skeleton intact after deleting the installed files.
    // Other declared directories can legitimately be empty for a profile.
    let missing: Vec<&str> = manifest
        .layout
        .iter()
        .filter(|sub| !prefix.join(sub).as_std_path().is_dir())
        .map(|s| s.as_str())
        .collect();
    let empty: Vec<&str> = if manifest.source.is_real() {
        manifest
            .layout
            .iter()
            .filter(|sub| sub.as_str() == "bin" || sub.as_str() == "lib")
            .filter(|sub| {
                let dir = prefix.join(sub);
                dir.as_std_path().is_dir()
                    && std::fs::read_dir(dir.as_std_path())
                        .map(|mut entries| entries.next().is_none())
                        .unwrap_or(true)
            })
            .map(String::as_str)
            .collect()
    } else {
        Vec::new()
    };
    if missing.is_empty() && empty.is_empty() {
        checks.push(Check::pass("layout-complete"));
    } else {
        checks.push(Check::fail(
            "layout-complete",
            format!(
                "missing directories: {}; empty directories: {}",
                missing.join(", "),
                empty.join(", ")
            ),
        ));
    }

    // 4. Real runtimes carry actual OpenUSD: assert the tools and bindings are
    //    present. Skipped for the mock backend, whose layout is empty stubs.
    if manifest.source.is_real() {
        checks.extend(real_runtime_checks(prefix));
        if manifest
            .capabilities
            .iter()
            .any(|cap| cap == "hydra-preview" || cap == "usdview")
        {
            checks.push(if has_usd_imaging_sdk(prefix) {
                Check::pass("usd-imaging-sdk")
            } else {
                Check::fail("usd-imaging-sdk", "imaging runtime requires usdImaging/adapterRegistry.h and an installed usdImaging library (or usd_ms monolith)")
            });
        }
    }

    ValidationReport { checks }
}

/// Structural imaging requirement shared by runtime validation and plugin L1.
/// A header alone is insufficient: core builds can retain source headers.
pub fn has_usd_imaging_sdk(prefix: &Utf8Path) -> bool {
    if !prefix
        .join("include/pxr/usdImaging/usdImaging/adapterRegistry.h")
        .is_file()
    {
        return false;
    }
    ["lib", "bin", "lib64"].iter().any(|dir| {
        std::fs::read_dir(prefix.join(dir))
            .into_iter()
            .flatten()
            .flatten()
            .any(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                is_imaging_library(&name) && entry.path().is_file()
            })
    })
}

fn is_imaging_library(name: &str) -> bool {
    [
        "usdImaging",
        "usd_usdImaging",
        "libusdImaging",
        "libusd_usdImaging",
        "usd_ms",
        "libusd_ms",
    ]
    .iter()
    .any(|stem| {
        name.strip_prefix(stem).is_some_and(|suffix| {
            suffix == ".dll"
                || suffix == ".lib"
                || suffix == ".so"
                || suffix == ".dylib"
                || suffix.starts_with(".so.")
        })
    })
}

/// Apply the installed SDK probe to verified runtime archive paths.
pub fn has_usd_imaging_sdk_files<'a>(paths: impl IntoIterator<Item = &'a str>) -> bool {
    let mut header = false;
    let mut library = false;
    for path in paths {
        header |= path == "include/pxr/usdImaging/usdImaging/adapterRegistry.h";
        library |= path.split_once('/').is_some_and(|(dir, name)| {
            matches!(dir, "lib" | "bin" | "lib64")
                && !name.contains('/')
                && is_imaging_library(name)
        });
        if header && library {
            return true;
        }
    }
    false
}

/// Structural checks that only make sense against a real OpenUSD install
/// (`local`/`build`/`artifact`): the `usdcat` tool and the `pxr` Python package.
fn real_runtime_checks(prefix: &Utf8Path) -> Vec<Check> {
    let mut checks = Vec::new();

    let bin = prefix.join("bin");
    let has_usdcat = bin.join("usdcat").as_std_path().is_file()
        || bin.join("usdcat.exe").as_std_path().is_file();
    if has_usdcat {
        checks.push(Check::pass("usdcat-present"));
    } else {
        checks.push(Check::fail("usdcat-present", format!("no usdcat in {bin}")));
    }

    let py_dir = crate::env::usd_python_dir(prefix);
    let pxr = py_dir.join("pxr");
    if pxr.as_std_path().is_dir() {
        checks.push(Check::pass("pxr-package"));
    } else {
        checks.push(Check::fail(
            "pxr-package",
            format!(
                "no pxr package under {}/lib (looked for python/ and site-packages/)",
                prefix
            ),
        ));
    }

    // A materialized runtime's `bin/` tools must keep their execute bit or the
    // session cannot run them (`usdcat: Permission denied`). Artifact packaging
    // now preserves the bit and extraction restores it, but a runtime
    // materialized some other way — a hand `cp`, an archive that dropped modes —
    // can strip it, which is exactly what a hosted macOS source-CI lane hit
    // before its temporary `chmod +x` repair. Assert it here so a non-runnable
    // runtime fails `runtime validate` (and transitively `runtime export`, which
    // requires a passing validation) instead of failing mid-build on the runner.
    // Unix-only: Windows has no POSIX execute bit (tools are `.exe`).
    #[cfg(unix)]
    {
        let non_exec = non_executable_bin_tools(&bin);
        if non_exec.is_empty() {
            checks.push(Check::pass("bin-tools-executable"));
        } else {
            checks.push(Check::fail(
                "bin-tools-executable",
                format!(
                    "{} tool(s) under {bin} are not executable: {}; restore with \
                     `chmod +x {bin}/*` (a runtime materialized from an OpenStrata \
                     artifact preserves this automatically)",
                    non_exec.len(),
                    non_exec.join(", "),
                ),
            ));
        }
    }

    // A runtime that bundles `usdGenSchema` must also carry its schema-gen Python
    // deps (`jinja2`, and `MarkupSafe` transitively). `build_usd.py` installs
    // them only on the build host, so a published image is otherwise silently
    // incomplete for `ost plugin build`'s schema-generate phase — the first
    // hosted CI run dies with a bare `ModuleNotFoundError: No module named
    // 'jinja2'` (report Finding D). Gate it here so `export` (which requires a
    // passing validation) refuses to publish such a runtime.
    if bundles_usdgenschema(&bin) {
        let missing: Vec<&str> = SCHEMA_GEN_MODULES
            .iter()
            .copied()
            .filter(|module| !module_present(&py_dir, module))
            .collect();
        if missing.is_empty() {
            checks.push(Check::pass("schema-gen-deps"));
        } else {
            checks.push(Check::fail(
                "schema-gen-deps",
                format!(
                    "runtime bundles usdGenSchema but schema-gen Python module(s) are missing \
                     under {py_dir}: {}; provision them with `pip install --target {py_dir} {}`",
                    missing.join(", "),
                    SCHEMA_GEN_PACKAGES.join(" ")
                ),
            ));
        }
    }

    checks
}

/// Whether `bin` holds the `usdGenSchema` schema tool under any common name.
fn bundles_usdgenschema(bin: &Utf8Path) -> bool {
    [
        "usdGenSchema",
        "usdGenSchema.cmd",
        "usdGenSchema.exe",
        "usdGenSchema.bat",
        "usdGenSchema.py",
    ]
    .iter()
    .any(|n| bin.join(n).as_std_path().is_file())
}

/// Top-level regular files under `bin` that lack any Unix execute bit. A real
/// runtime's `bin/` holds only tools and scripts, all of which must be
/// executable — mirroring the `chmod +x <runtime>/bin/*` repair the dogfood
/// needed. Non-recursive: only direct `bin/` entries are runtime tools.
#[cfg(unix)]
fn non_executable_bin_tools(bin: &Utf8Path) -> Vec<String> {
    use std::os::unix::fs::PermissionsExt;
    let Ok(entries) = std::fs::read_dir(bin.as_std_path()) else {
        return Vec::new();
    };
    let mut bad = Vec::new();
    for entry in entries.flatten() {
        // Follow symlinks: a link to a real tool is fine as long as the tool is
        // executable; only a non-executable regular file is a problem.
        let Ok(meta) = std::fs::metadata(entry.path()) else {
            continue;
        };
        if meta.is_file() && meta.permissions().mode() & 0o111 == 0 {
            bad.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    bad.sort();
    bad
}

fn module_present(python_lib_dir: &Utf8Path, module: &str) -> bool {
    python_lib_dir.join(module).as_std_path().is_dir()
        || python_lib_dir
            .join(format!("{module}.py"))
            .as_std_path()
            .is_file()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{ExtensionRecord, RuntimeSource};
    use crate::Runtime;
    use camino::Utf8PathBuf;
    use ost_core::host::{Arch, Os};
    use ost_core::Host;

    fn manifest(source: RuntimeSource, layout: Vec<String>) -> RuntimeManifest {
        let host = Host {
            os: Os::Linux,
            arch: Arch::X86_64,
        };
        let rt = Runtime::resolve("cy2026", "usd", &host, "3.13.x");
        RuntimeManifest::build(
            &rt,
            "3.13.x",
            vec!["usd-stage-read".into()],
            layout,
            vec![ExtensionRecord {
                id: "openusd".into(),
                version: "25.05.01".into(),
                features: vec!["core".into()],
            }],
            1_700_000_000,
            source,
        )
    }

    fn tmp_dir(tag: &str) -> Utf8PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let mut dir = Utf8PathBuf::from_path_buf(std::env::temp_dir()).unwrap();
        dir.push(format!("ost-validate-{tag}-{}-{nanos}", std::process::id()));
        dir
    }

    #[test]
    fn archive_imaging_probe_requires_direct_library_and_header() {
        let header = "include/pxr/usdImaging/usdImaging/adapterRegistry.h";
        assert!(has_usd_imaging_sdk_files([
            header,
            "lib/libusd_usdImaging.so.1"
        ]));
        assert!(has_usd_imaging_sdk_files(["bin/usd_ms.dll", header]));
        assert!(!has_usd_imaging_sdk_files([header, "lib/other/usd_ms.dll"]));
        assert!(!has_usd_imaging_sdk_files(["lib/usd_ms.lib"]));
    }

    #[test]
    fn imaging_requires_both_headers_and_a_matching_library() {
        let dir = tmp_dir("imaging");
        let header = dir.join("include/pxr/usdImaging/usdImaging/adapterRegistry.h");
        std::fs::create_dir_all(header.parent().unwrap()).unwrap();
        std::fs::create_dir_all(dir.join("lib")).unwrap();
        std::fs::write(&header, "// fixture").unwrap();
        assert!(!has_usd_imaging_sdk(&dir));
        std::fs::write(dir.join("lib/libusd_usdImagingGL.so"), "wrong library").unwrap();
        assert!(!has_usd_imaging_sdk(&dir));
        std::fs::write(dir.join("lib/libusd_usdImaging.so"), "fixture").unwrap();
        assert!(has_usd_imaging_sdk(&dir));
        std::fs::remove_file(&header).unwrap();
        assert!(!has_usd_imaging_sdk(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Write a runtime `bin/` tool, marking it executable on Unix so it satisfies
    /// the `bin-tools-executable` check the way a real materialized tool does.
    fn write_tool(path: &Utf8Path, bytes: &[u8]) {
        std::fs::write(path.as_std_path(), bytes).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path.as_std_path(), std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }
    }

    fn named(report: &ValidationReport, name: &str) -> Option<bool> {
        report
            .checks
            .iter()
            .find(|c| c.name == name)
            .map(|c| c.passed)
    }

    #[test]
    fn mock_skips_real_runtime_checks() {
        let prefix = tmp_dir("mock");
        std::fs::create_dir_all(prefix.join("bin").as_std_path()).unwrap();
        std::fs::create_dir_all(prefix.join("lib").as_std_path()).unwrap();
        let m = manifest(RuntimeSource::Mock, vec!["bin".into(), "lib".into()]);

        let report = validate(&prefix, &m);
        // The real-runtime checks must not even be emitted for a mock backend.
        assert_eq!(named(&report, "usdcat-present"), None);
        assert_eq!(named(&report, "pxr-package"), None);

        std::fs::remove_dir_all(prefix.as_std_path()).ok();
    }

    #[test]
    fn unresolved_openusd_identity_fails_its_named_check() {
        let prefix = tmp_dir("unresolved-openusd");
        std::fs::create_dir_all(prefix.join("bin").as_std_path()).unwrap();
        std::fs::create_dir_all(prefix.join("lib").as_std_path()).unwrap();
        let mut m = manifest(RuntimeSource::Mock, vec!["bin".into(), "lib".into()]);
        let platform = ost_platform::load_one("cy2026").unwrap();
        let (compatibility, _) = platform
            .resolve_openusd(Os::Linux, Arch::X86_64, ost_platform::OpenUsdVariantId::Gl)
            .unwrap();
        m.openusd_compatibility = Some(compatibility);

        let report = validate(&prefix, &m);
        assert_eq!(
            named(&report, "openusd-compatibility-identity"),
            Some(false)
        );

        std::fs::remove_dir_all(prefix.as_std_path()).ok();
    }

    #[test]
    fn real_runtime_with_usdcat_and_pxr_passes() {
        let prefix = tmp_dir("real-ok");
        let bin = prefix.join("bin");
        std::fs::create_dir_all(bin.as_std_path()).unwrap();
        std::fs::create_dir_all(prefix.join("lib").as_std_path()).unwrap();
        std::fs::create_dir_all(prefix.join("lib/python/pxr").as_std_path()).unwrap();
        // Cover the .exe fallback on non-Windows too: either name satisfies it.
        write_tool(&bin.join("usdcat"), b"");
        let m = manifest(RuntimeSource::Local, vec!["bin".into(), "lib".into()]);

        let report = validate(&prefix, &m);
        assert_eq!(named(&report, "usdcat-present"), Some(true));
        assert_eq!(named(&report, "pxr-package"), Some(true));

        std::fs::remove_dir_all(prefix.as_std_path()).ok();
    }

    #[test]
    fn usdgenschema_without_jinja2_fails_schema_gen_deps() {
        let prefix = tmp_dir("schema-deps");
        let bin = prefix.join("bin");
        std::fs::create_dir_all(bin.as_std_path()).unwrap();
        std::fs::create_dir_all(prefix.join("lib").as_std_path()).unwrap();
        std::fs::create_dir_all(prefix.join("lib/python/pxr").as_std_path()).unwrap();
        write_tool(&bin.join("usdcat"), b"");
        // Bundles usdGenSchema but no jinja2 on the runtime PYTHONPATH.
        write_tool(&bin.join("usdGenSchema"), b"");
        let m = manifest(RuntimeSource::Build, vec!["bin".into(), "lib".into()]);

        let report = validate(&prefix, &m);
        assert_eq!(named(&report, "schema-gen-deps"), Some(false));
        assert!(
            !report.passed(),
            "a schema runtime missing jinja2 must not validate"
        );

        // jinja2 alone is not enough: Jinja imports MarkupSafe at runtime.
        std::fs::create_dir_all(prefix.join("lib/python/jinja2").as_std_path()).unwrap();
        let report = validate(&prefix, &m);
        assert_eq!(named(&report, "schema-gen-deps"), Some(false));

        // Provision the full import set and it passes — the export gate is now
        // satisfiable.
        std::fs::create_dir_all(prefix.join("lib/python/markupsafe").as_std_path()).unwrap();
        let report = validate(&prefix, &m);
        assert_eq!(named(&report, "schema-gen-deps"), Some(true));

        std::fs::remove_dir_all(prefix.as_std_path()).ok();
    }

    #[test]
    fn no_usdgenschema_skips_schema_gen_deps_check() {
        let prefix = tmp_dir("no-schema");
        let bin = prefix.join("bin");
        std::fs::create_dir_all(bin.as_std_path()).unwrap();
        std::fs::create_dir_all(prefix.join("lib/python/pxr").as_std_path()).unwrap();
        write_tool(&bin.join("usdcat"), b"");
        let m = manifest(RuntimeSource::Local, vec!["bin".into()]);

        // A runtime that does not bundle usdGenSchema never needs the deps, so
        // the check is not emitted at all (no false failure).
        let report = validate(&prefix, &m);
        assert_eq!(named(&report, "schema-gen-deps"), None);

        std::fs::remove_dir_all(prefix.as_std_path()).ok();
    }

    #[test]
    fn real_runtime_missing_artifacts_fails() {
        let prefix = tmp_dir("real-missing");
        std::fs::create_dir_all(prefix.join("bin").as_std_path()).unwrap();
        std::fs::create_dir_all(prefix.join("lib").as_std_path()).unwrap();
        // No usdcat, no pxr package.
        let m = manifest(RuntimeSource::Local, vec!["bin".into(), "lib".into()]);

        let report = validate(&prefix, &m);
        assert_eq!(named(&report, "layout-complete"), Some(false));
        assert_eq!(named(&report, "usdcat-present"), Some(false));
        assert_eq!(named(&report, "pxr-package"), Some(false));
        assert!(!report.passed());

        std::fs::remove_dir_all(prefix.as_std_path()).ok();
    }

    #[cfg(unix)]
    #[test]
    fn real_runtime_with_non_executable_bin_tool_fails() {
        use std::os::unix::fs::PermissionsExt;

        let prefix = tmp_dir("real-noexec");
        let bin = prefix.join("bin");
        std::fs::create_dir_all(bin.as_std_path()).unwrap();
        std::fs::create_dir_all(prefix.join("lib/python/pxr").as_std_path()).unwrap();
        // usdcat is present and readable but lost its execute bit (the exact
        // condition a hosted macOS runner hit before its `chmod +x` repair).
        std::fs::write(bin.join("usdcat").as_std_path(), b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(
            bin.join("usdcat").as_std_path(),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        let m = manifest(RuntimeSource::Artifact, vec!["bin".into()]);

        let report = validate(&prefix, &m);
        // The tool is *present* but not *runnable* — so presence passes while the
        // runnable invariant fails, and the whole runtime fails to validate.
        assert_eq!(named(&report, "usdcat-present"), Some(true));
        assert_eq!(named(&report, "bin-tools-executable"), Some(false));
        assert!(
            !report.passed(),
            "a runtime whose tools are not executable must not validate"
        );

        // Restoring the bit makes it validate.
        std::fs::set_permissions(
            bin.join("usdcat").as_std_path(),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let report = validate(&prefix, &m);
        assert_eq!(named(&report, "bin-tools-executable"), Some(true));

        std::fs::remove_dir_all(prefix.as_std_path()).ok();
    }
}
