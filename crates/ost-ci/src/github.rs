// SPDX-License-Identifier: Apache-2.0
//! GitHub Actions workflow generation from a support matrix (Phase 5).
//!
//! Cells render by **lane** into up to three workflows:
//!
//! - **source CI** (`pull_request` / `main` lanes): checkout → materialize a
//!   digest-pinned runtime SDK artifact → build/test/package the bundle from
//!   source. Never publishes, never uses secrets (fork-PR safety).
//! - **support matrix** (`scheduled` / `workflow_dispatch` lanes): re-verify a
//!   pinned runtime×plugin artifact pair from the runner's local registry.
//! - **trusted release** (`publish: candidate` on `main` cells): exact tag
//!   validation → reproducible package/from-package gates → immutable candidate
//!   handoff → a separate OIDC-authorized publisher job.
//!
//! Cells reference named runner profiles; the renderer maps a profile to
//! `runs-on` (`github-hosted.image` → the image, `self-hosted.labels` → the
//! label list) and emits a billing notice on GitHub-hosted jobs. Generation is
//! deterministic (same matrix in, same YAML out) and every third-party action
//! is pinned to a full commit SHA (SEC-004), reusing the SHAs this repository
//! itself pins.

use crate::matrix::{
    Bootstrap, Lane, ReleaseMode, SourceCheck, SupportCell, SupportMatrix, WorkspaceVerify,
};

/// Default path of the generated support-matrix workflow.
pub const WORKFLOW_PATH: &str = ".github/workflows/ost-support-matrix.yml";

/// Default path of the generated source-CI workflow.
pub const SOURCE_WORKFLOW_PATH: &str = ".github/workflows/ost-source-ci.yml";

/// Default path of the generated trusted-release workflow.
pub const RELEASE_WORKFLOW_PATH: &str = ".github/workflows/ost-release.yml";

/// `actions/checkout`, pinned (SEC-004). Matches ci.yml.
const CHECKOUT: &str = "actions/checkout@9c091bb21b7c1c1d1991bb908d89e4e9dddfe3e0 # v7.0.0";

/// `actions/upload-artifact`, pinned (SEC-004). Matches release.yml.
const UPLOAD_ARTIFACT: &str =
    "actions/upload-artifact@043fb46d1a93c77aae656e7c1c64a875d1fc6a0a # v7";

/// `actions/download-artifact`, pinned (SEC-004). Matches release.yml.
const DOWNLOAD_ARTIFACT: &str =
    "actions/download-artifact@3e5f45b2cfb9172054b4087a40e8e0b5a5461e7c # v8";

/// Split `actions/cache` restore/save entry points, pinned to one commit
/// (SEC-004). Restore runs before transport; save runs only after the pinned
/// artifact passes the full gate.
const CACHE_RESTORE: &str =
    "actions/cache/restore@55cc8345863c7cc4c66a329aec7e433d2d1c52a9 # v6.1.0";
const CACHE_SAVE: &str = "actions/cache/save@55cc8345863c7cc4c66a329aec7e433d2d1c52a9 # v6.1.0";

/// `actions/setup-python`, pinned (SEC-004). Installs the runtime's declared
/// schema-tooling Python ABI on a hosted source cell that has no bundled
/// interpreter (v0.12.0 macOS dogfood).
const SETUP_PYTHON: &str = "actions/setup-python@ece7cb06caefa5fff74198d8649806c4678c61a1 # v6.3.0";

/// The `host_packages` provisioning step (rendered only when a source cell
/// declares one). Package names are validated as bare names at parse time, so
/// word-splitting them into the installer's argument list is safe and is how a
/// package manager takes several packages.
///
/// The lists cross into the script through `env:` rather than by expanding
/// `${{ matrix.* }}` inside `run:`. Parse-time validation already refuses
/// anything but a bare package name, so this changes no behaviour — it keeps the
/// guarantee from resting on that validation alone, for a generated file that is
/// committed and could be reached by a matrix edited around `ci validate`.
///
/// Every arm ends in an install or an error. An empty list on the arm the runner
/// took means the cell declared packages for an installer it never reaches, and
/// that is the failure this whole step exists to stop being silent — so it fails
/// loudly rather than skipping the dependency the configure step needs.
const HOST_PACKAGES_STEP: &str = "\
\x20     - name: Install the host packages this runtime needs to be consumed
        if: ${{ matrix.host_packages_apt != '' || matrix.host_packages_brew != '' }}
        shell: bash
        env:
          HOST_PACKAGES_APT: ${{ matrix.host_packages_apt }}
          HOST_PACKAGES_BREW: ${{ matrix.host_packages_brew }}
        run: |
          set -euo pipefail
          case \"$RUNNER_OS\" in
            Linux)
              packages=\"$HOST_PACKAGES_APT\"
              if [ -z \"$packages\" ]; then
                echo \"error: this cell declares host_packages but nothing under 'apt'; a Linux runner installs from the 'apt' list\" >&2
                exit 1
              fi
              sudo apt-get update
              sudo apt-get install -y --no-install-recommends $packages
              ;;
            macOS)
              packages=\"$HOST_PACKAGES_BREW\"
              if [ -z \"$packages\" ]; then
                echo \"error: this cell declares host_packages but nothing under 'brew'; a macOS runner installs from the 'brew' list\" >&2
                exit 1
              fi
              brew install $packages
              ;;
            *)
              echo \"error: host_packages has no installer for $RUNNER_OS; provision the dependency on the runner image instead\" >&2
              exit 1
              ;;
          esac
";

/// The hosted-runner billing notice step, gated per include entry so
/// self-hosted cells in the same job stay quiet.
const BILLING_NOTICE: &str = "\
\x20     - name: Hosted runner billing notice
        if: ${{ matrix.hosted }}
        shell: bash
        run: echo \"::notice title=OpenStrata hosted-runner usage::This job uses GitHub-hosted infrastructure. Private repositories may incur GitHub Actions usage charges. Review repository billing and Actions usage settings.\"
";

/// One rendered workflow: where it belongs and its YAML.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedWorkflow {
    pub path: &'static str,
    pub yaml: String,
}

/// How source CI is invoked. Support and trusted-release workflows retain
/// their own triggers in either mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SourceWorkflowMode {
    #[default]
    Direct,
    /// Called by a downstream dispatcher. PRs select the PR lane, pushes to
    /// main select the main lane, and manual dispatch runs all source lanes.
    Reusable,
}

/// Render the matrix into its workflows (support, source CI, then release).
/// Lanes with no cells render nothing; a non-empty matrix always yields at
/// least one workflow.
pub fn generate_github(matrix: &SupportMatrix) -> Vec<GeneratedWorkflow> {
    generate_github_with_source_mode(matrix, SourceWorkflowMode::Direct)
}

/// Render workflows with an explicit source invocation mode. Matrix entries,
/// verification steps, and support/release workflows are shared with the
/// default direct-trigger renderer.
pub fn generate_github_with_source_mode(
    matrix: &SupportMatrix,
    source_mode: SourceWorkflowMode,
) -> Vec<GeneratedWorkflow> {
    let mut out = Vec::new();
    if let Some(yaml) = generate_support(matrix) {
        out.push(GeneratedWorkflow {
            path: WORKFLOW_PATH,
            yaml,
        });
    }
    if let Some(yaml) = generate_source_with_mode(matrix, source_mode) {
        out.push(GeneratedWorkflow {
            path: SOURCE_WORKFLOW_PATH,
            yaml,
        });
    }
    if let Some(yaml) = generate_release(matrix) {
        out.push(GeneratedWorkflow {
            path: RELEASE_WORKFLOW_PATH,
            yaml,
        });
    }
    out
}

/// One `matrix.include` entry. `extra` appends lane-specific fields.
fn include_entry(matrix: &SupportMatrix, cell: &SupportCell, extra: &str) -> String {
    let runs_on = matrix
        .runs_on(cell)
        .into_iter()
        .map(|l| format!("\"{l}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let runner_profile = cell
        .runner
        .as_deref()
        .map(|name| format!("            runner_profile: {name}\n"))
        .unwrap_or_else(|| "            runner_profile: \"\"\n".into());
    let openusd_flags = cell
        .require_openusd
        .as_ref()
        .map_or_else(String::new, |selector| {
            let version = cell
                .require_openusd_version
                .as_ref()
                .map_or_else(String::new, |version| {
                    format!(" --require-openusd-version {version}")
                });
            format!("--require-openusd {selector}{version}")
        });
    let runtime_keys = cell
        .runtime_artifact
        .as_ref()
        .map_or_else(String::new, |runtime| {
            format!(
                "            runtime_artifact: {runtime}\n\
             \x20           require_openusd: \"{require_openusd}\"\n\
             \x20           require_openusd_version: \"{require_openusd_version}\"\n\
             \x20           openusd_flags: \"{openusd_flags}\"\n\
             \x20           target_trust: {target_trust}\n\
             \x20           minimum_trust: {minimum_trust}\n\
             \x20           require_evidence: {require_evidence}\n\
             \x20           evidence_flags: \"{evidence_flags}\"\n",
                require_openusd = cell.require_openusd.as_deref().unwrap_or(""),
                require_openusd_version = cell.require_openusd_version.as_deref().unwrap_or(""),
                target_trust = cell.trust,
                minimum_trust = matrix.minimum_trust(cell),
                require_evidence = matrix.require_evidence(cell).as_str(),
                evidence_flags = matrix.require_evidence(cell).verify_flags(),
            )
        });
    format!(
        "          - name: {name}\n\
         \x20           lane: {lane}\n\
         {runtime_keys}\
         \x20           platform: {platform}\n\
         \x20           profile: {profile}\n\
         {up_to}\
         \x20           runs_on: [{runs_on}]\n\
         \x20           hosted: {hosted}\n\
         {runner_profile}\
         {extra}",
        name = cell.name,
        lane = cell.lane.as_str(),
        platform = cell.platform,
        profile = cell.profile,
        // Bundle cells always run a pyramid. Runtime-backed workspace jobs
        // add this key through `workspace_include_keys`, including lower rungs:
        // skipped steps still need statically valid matrix references.
        up_to = if cell.is_workspace() {
            String::new()
        } else {
            format!("            up_to: {}\n", cell.up_to())
        },
        hosted = matrix.is_hosted(cell),
    )
}

/// The job-level `OST_CI_*` exports (CI evidence): every `ost` invocation in
/// the job — and so every report.json it writes — records which support
/// claim it proves (cell, lane, runner profile, resolved runs-on, pinned
/// digests). `matrix.runner_profile` resolves to an empty string for
/// label-based cells, which the report reader treats as absent.
fn ci_env(with_plugin_artifact: bool, with_runtime_artifact: bool) -> String {
    let mut env = String::from(
        "    env:\n\
         \x20     OST_CI_CELL: ${{ matrix.name }}\n\
         \x20     OST_CI_LANE: ${{ matrix.lane }}\n\
         \x20     OST_CI_RUNNER_PROFILE: ${{ matrix.runner_profile }}\n\
         \x20     OST_CI_RUNS_ON: ${{ join(matrix.runs_on, ',') }}",
    );
    if with_runtime_artifact {
        env.push_str(
            "\n      OST_CI_RUNTIME_ARTIFACT: ${{ matrix.runtime_artifact }}\n\
             \x20     OST_CI_MINIMUM_TRUST: ${{ matrix.minimum_trust }}",
        );
    }
    if with_plugin_artifact {
        env.push_str("\n      OST_CI_PLUGIN_ARTIFACT: ${{ matrix.plugin_artifact }}");
    }
    env
}

/// Render the support-matrix workflow (`scheduled`/`workflow_dispatch`
/// cells), or `None` when the matrix declares no such cells.
pub fn generate_support(matrix: &SupportMatrix) -> Option<String> {
    let cells = matrix.support_cells();
    if cells.is_empty() {
        return None;
    }

    let scheduled: Vec<&SupportCell> = cells
        .iter()
        .filter(|c| c.lane == Lane::Scheduled)
        .copied()
        .collect();
    let dispatch: Vec<&SupportCell> = cells
        .iter()
        .filter(|c| c.lane == Lane::WorkflowDispatch)
        .copied()
        .collect();

    let mut on = String::new();
    if !dispatch.is_empty() {
        on.push_str("  workflow_dispatch:\n");
    }
    if !scheduled.is_empty() {
        on.push_str(
            "  schedule:\n    # Weekly; real-runtime cells are too heavy for per-PR CI (which should\n    # keep its cheap mock/static checks).\n    - cron: \"0 3 * * 1\"\n",
        );
    }

    let mut jobs = String::new();
    if !scheduled.is_empty() {
        jobs.push_str(&support_job(matrix, "scheduled", "schedule", &scheduled));
    }
    if !dispatch.is_empty() {
        jobs.push_str(&support_job(
            matrix,
            "dispatch",
            "workflow_dispatch",
            &dispatch,
        ));
    }

    Some(format!(
        "\
# Generated by `ost ci generate github` from openstrata.ci.yaml.
# Regenerate after editing the matrix; do not edit the jobs by hand.
#
# Each job is one explicit support cell: a runtime artifact x a plugin
# artifact, both pinned by full registry digest. The runner's local registry
# (OST_HOME, default ~/.ost) must already hold those artifacts -- seed it with
# `ost artifact import` (e.g. from an `ost artifact export` handoff) -- and
# `ost` must be on PATH.
name: ost support matrix

on:
{on}
permissions:
  contents: read

jobs:
{jobs}"
    ))
}

/// One support-matrix job for a single support lane.
fn support_job(matrix: &SupportMatrix, id: &str, event: &str, cells: &[&SupportCell]) -> String {
    let mut include = String::new();
    for cell in cells {
        let plugin = cell
            .plugin_artifact
            .as_deref()
            .expect("validated: support cells carry a plugin artifact");
        include.push_str(&include_entry(
            matrix,
            cell,
            &format!("            plugin_artifact: {plugin}\n"),
        ));
    }

    let policy = matrix
        .trust
        .policy
        .as_deref()
        .map(|path| format!(" --policy {path}"))
        .unwrap_or_default();
    let policy_checkout = matrix
        .trust
        .policy
        .as_ref()
        .map(|_| {
            format!(
                "      - name: Check out the repository trust policy\n        uses: {CHECKOUT}\n"
            )
        })
        .unwrap_or_default();

    format!(
        "\
\x20 {id}:
    if: github.event_name == '{event}'
    name: ${{{{ matrix.name }}}}
    runs-on: ${{{{ matrix.runs_on }}}}
{env}
    strategy:
      # One broken support line must not hide the state of the others.
      fail-fast: false
      matrix:
        include:
{include}\
\x20   steps:
{BILLING_NOTICE}\
{policy_checkout}\
\x20     - name: Check the pinned artifacts are in the local registry
        run: |
          ost artifact show ${{{{ matrix.runtime_artifact }}}}
          ost artifact show ${{{{ matrix.plugin_artifact }}}}
      - name: Verify artifact integrity
        run: |
          ost artifact verify ${{{{ matrix.runtime_artifact }}}} --minimum-trust ${{{{ matrix.minimum_trust }}}} ${{{{ matrix.evidence_flags }}}} ${{{{ matrix.openusd_flags }}}}{policy}
          ost artifact verify ${{{{ matrix.plugin_artifact }}}} --minimum-trust ${{{{ matrix.minimum_trust }}}} ${{{{ matrix.evidence_flags }}}}{policy}
      - name: Materialize the runtime from the registry
        run: ost runtime pull ${{{{ matrix.platform }}}} --profile ${{{{ matrix.profile }}}} --from-artifact ${{{{ matrix.runtime_artifact }}}} --force
      - name: Extract the plugin bundle under test
        run: ost artifact extract ${{{{ matrix.plugin_artifact }}}} plugin-under-test
      - name: Run the verification pyramid
        run: ost plugin test plugin-under-test --target ${{{{ matrix.platform }}}} --profile ${{{{ matrix.profile }}}} --up-to ${{{{ matrix.up_to }}}} --json
      - name: Upload the verification report
        if: always()
        uses: {UPLOAD_ARTIFACT}
        with:
          name: report-${{{{ matrix.name }}}}
          path: plugin-under-test/.strata/reports/
",
        env = ci_env(true, true),
    )
}

/// The hosted `ost` bootstrap step (transport plan, "Bootstrap policy"):
/// download the version-pinned release asset for the runner's platform,
/// verify its checksum (against the release's published `.sha256`, plus the
/// matrix's exact-byte pin when one is declared), put the binary on PATH,
/// and save bootstrap evidence. A failure here is a *bootstrap* failure —
/// its own step — never conflated with an artifact/runtime failure.
fn bootstrap_step(bootstrap: &Bootstrap, require_exact_pin: bool) -> String {
    let ost = &bootstrap.ost;
    let mut pin_lines = String::new();
    for (triple, hex) in &ost.sha256 {
        pin_lines.push_str(&format!("            {triple}) pinned=\"{hex}\" ;;\n"));
    }
    let exact_pin_gate = if require_exact_pin {
        "          if [ -z \"$pinned\" ]; then\n            echo \"::error title=ost bootstrap::trusted release requires an exact checksum pin for $triple\" ; exit 1\n          fi\n"
    } else {
        ""
    };
    format!(
        "\
\x20     - name: Bootstrap ost {version} (pinned release asset, checksum-verified)
        if: ${{{{ matrix.hosted }}}}
        shell: bash
        run: |
          set -euo pipefail
          mkdir -p .ost-ci
          case \"${{RUNNER_OS}}-${{RUNNER_ARCH}}\" in
            Linux-X64)   triple=x86_64-unknown-linux-musl ; ext=tar.xz ;;
            macOS-ARM64) triple=aarch64-apple-darwin ; ext=tar.xz ;;
            macOS-X64)   triple=x86_64-apple-darwin ; ext=tar.xz ;;
            Windows-X64) triple=x86_64-pc-windows-msvc ; ext=zip ;;
            *) echo \"::error title=ost bootstrap::no ost release asset for ${{RUNNER_OS}}-${{RUNNER_ARCH}}\" ; exit 1 ;;
          esac
          pinned=\"\"
          case \"$triple\" in
{pin_lines}\
\x20           *) : ;;
          esac
{exact_pin_gate}\
\x20         asset=\"ost-cli-${{triple}}.${{ext}}\"
          base=\"https://github.com/{repository}/releases/download/v{version}\"
          curl -fsSLo \"$asset\" \"$base/$asset\"
          curl -fsSLo \"$asset.sha256\" \"$base/$asset.sha256\"
          actual=\"$( (command -v sha256sum > /dev/null && sha256sum \"$asset\" || shasum -a 256 \"$asset\") | cut -d' ' -f1 )\"
          published=\"$(cut -d' ' -f1 \"$asset.sha256\")\"
          if [ \"$actual\" != \"$published\" ]; then
            echo \"::error title=ost bootstrap::$asset hashes to $actual but the release publishes $published\" ; exit 1
          fi
          if [ -n \"$pinned\" ] && [ \"$actual\" != \"$pinned\" ]; then
            echo \"::error title=ost bootstrap::$asset hashes to $actual but the CI contract pins $pinned\" ; exit 1
          fi
          mkdir -p .ost-ci/bootstrap-bin
          if [ \"$ext\" = \"zip\" ]; then
            powershell -NoProfile -Command \"Expand-Archive -LiteralPath '$asset' -DestinationPath '.ost-ci/bootstrap-bin' -Force\"
          else
            tar -xf \"$asset\" -C .ost-ci/bootstrap-bin
          fi
          bin=\"$(find .ost-ci/bootstrap-bin -type f \\( -name ost -o -name ost.exe \\) | head -n 1)\"
          if [ -z \"$bin\" ]; then echo \"::error title=ost bootstrap::no ost binary inside $asset\" ; exit 1 ; fi
          chmod +x \"$bin\" 2> /dev/null || true
          bin_dir=\"$(cd \"$(dirname \"$bin\")\" && pwd)\"
          bin=\"$bin_dir/$(basename \"$bin\")\"
          executable=\"$bin\"
          exported_path=\"$bin_dir\"
          if [ \"$RUNNER_OS\" = \"Windows\" ]; then
            if ! command -v cygpath > /dev/null; then
              echo \"::error title=ost bootstrap::cygpath is required to export a native Windows PATH\" ; exit 1
            fi
            executable=\"$(cygpath -w \"$bin\")\"
            exported_path=\"$(cygpath -w \"$bin_dir\")\"
          fi
          echo \"$exported_path\" >> \"$GITHUB_PATH\"
          json_executable=\"$(printf '%s' \"$executable\" | sed 's/\\\\/\\\\\\\\/g; s/\"/\\\\\"/g')\"
          json_exported_path=\"$(printf '%s' \"$exported_path\" | sed 's/\\\\/\\\\\\\\/g; s/\"/\\\\\"/g')\"
          printf '{{\"schema\":1,\"pinned_version\":\"%s\",\"asset\":\"%s\",\"sha256\":\"%s\",\"executable\":\"%s\",\"exported_path\":\"%s\"}}\\n' \"{version}\" \"$asset\" \"$actual\" \"$json_executable\" \"$json_exported_path\" > .ost-ci/bootstrap.json
",
        version = ost.version,
        repository = ost.repository,
    )
}

/// The `ost` availability check. With a bootstrap pin, hosted cells must
/// report exactly the pinned version; the observed version always lands in
/// the CI evidence.
fn ost_version_step(bootstrap: Option<&Bootstrap>) -> String {
    let resolve_version = if bootstrap.is_some() {
        "\
\x20         if [ \"${{ matrix.hosted }}\" = \"true\" ] && [ \"$RUNNER_OS\" = \"Windows\" ]; then
            version=\"$(powershell -NoProfile -Command \"& ost.exe --version\" | tr -d '\\r')\"
          else
            version=\"$(ost --version)\"
          fi
"
    } else {
        "          version=\"$(ost --version)\"\n"
    };
    let assert = match bootstrap {
        Some(b) => format!(
            "\
\x20         if [ \"${{{{ matrix.hosted }}}}\" = \"true\" ] && [ \"$version\" != \"ost {v}\" ]; then
            echo \"::error title=ost bootstrap::expected 'ost {v}', got '$version'\" ; exit 1
          fi
",
            v = b.ost.version
        ),
        None => String::new(),
    };
    format!(
        "\
\x20     - name: Check ost is available and record its version
        shell: bash
        run: |
          set -euo pipefail
          mkdir -p .ost-ci
{resolve_version}
          echo \"$version\"
{assert}\
\x20         printf '{{\"schema\":1,\"ost_version\":\"%s\"}}\\n' \"$version\" > .ost-ci/ost-version.json
"
    )
}

/// The registry cache + remote pull steps. Cache is a bandwidth/time
/// optimization keyed by {{ost-version, os, arch, support line, runtime
/// digest}} — never branch names or run ids — and never a correctness
/// precondition: a miss (or the `OST_CI_DISABLE_CACHE` repository variable)
/// falls back to the digest-pinned remote pull, and a poisoned hosted cache
/// is wiped and re-pulled rather than trusted.
///
/// The cache-hit short-circuit asks the *same* question the gate later asks,
/// evidence flags included. A weaker predicate wedges the lane permanently: a
/// cached evidence-less record satisfies the short-circuit, so the pull that
/// would deliver the evidence never runs, so the gate fails — on every
/// subsequent run, because the cache keeps hitting.
/// Optional selector flags use positional parameters: hosted macOS Bash 3.2
/// raises an unbound-variable error for an empty array under `set -u`.
fn runtime_fetch_steps(bootstrap: Option<&Bootstrap>) -> String {
    let mut out = String::new();
    if let Some(bootstrap) = bootstrap {
        out.push_str(&format!(
            "\
\x20     - name: Restore the artifact registry cache (speed only, never correctness)
        id: runtime-cache-restore
        if: ${{{{ matrix.hosted && vars.OST_CI_DISABLE_CACHE != 'true' }}}}
        uses: {CACHE_RESTORE}
        with:
          path: .ost-ci-home/artifacts
          key: ost-registry-{version}-${{{{ runner.os }}}}-${{{{ runner.arch }}}}-${{{{ matrix.name }}}}-${{{{ matrix.runtime_artifact }}}}
",
            version = bootstrap.ost.version,
        ));
    }
    out.push_str(
        "\
\x20     - name: Pull the pinned runtime SDK from its remote reference
        if: ${{ matrix.runtime_remote != '' }}
        shell: bash
        run: |
          set -euo pipefail
          mkdir -p .ost-ci
          set --
          if [ -n \"${{ matrix.require_openusd }}\" ]; then
            set -- \"$@\" --require-openusd \"${{ matrix.require_openusd }}\"
          fi
          if [ -n \"${{ matrix.require_openusd_version }}\" ]; then
            set -- \"$@\" --require-openusd-version \"${{ matrix.require_openusd_version }}\"
          fi
          if ost artifact show \"${{ matrix.runtime_artifact }}\" --json > /dev/null 2>&1 \\
             && ost artifact verify \"${{ matrix.runtime_artifact }}\" ${{ matrix.evidence_flags }} \"$@\" --json > .ost-ci/runtime-cache-verify.json; then
            echo \"pinned runtime already present and verified (cache hit) -- skipping the remote pull\"
          else
            if [ \"${{ matrix.hosted }}\" = \"true\" ] && [ -n \"${OST_HOME:-}\" ]; then
              rm -rf \"${OST_HOME}/artifacts\"
            fi
            ost artifact pull \"${{ matrix.runtime_remote }}\" --expect-artifact \"${{ matrix.runtime_artifact }}\" --require-kind runtime \"$@\" --json | tee .ost-ci/runtime-pull.json
          fi
",
    );
    out
}

/// Save the hosted registry only after the pinned artifact has passed the
/// policy/evidence gate and materialized successfully. The resumable transport
/// directory is deliberately removed first: partial blobs are recovery state,
/// never a cacheable artifact or a cache-hit signal.
fn runtime_cache_save_step(bootstrap: Option<&Bootstrap>) -> String {
    let Some(bootstrap) = bootstrap else {
        return String::new();
    };
    format!(
        "\
\x20     - name: Remove resumable transfer state before caching
        if: ${{{{ matrix.hosted && vars.OST_CI_DISABLE_CACHE != 'true' && steps.runtime-cache-restore.outputs.cache-hit != 'true' }}}}
        shell: bash
        run: rm -rf .ost-ci-home/artifacts/.partial-blobs
      - name: Save the verified artifact registry cache
        if: ${{{{ matrix.hosted && vars.OST_CI_DISABLE_CACHE != 'true' && steps.runtime-cache-restore.outputs.cache-hit != 'true' }}}}
        uses: {CACHE_SAVE}
        with:
          path: .ost-ci-home/artifacts
          key: ost-registry-{version}-${{{{ runner.os }}}}-${{{{ runner.arch }}}}-${{{{ matrix.name }}}}-${{{{ matrix.runtime_artifact }}}}
",
        version = bootstrap.ost.version,
    )
}

/// Render the matrix's repo-specific `source_checks` as workflow steps,
/// spliced in after the verification pyramid. Each check is a quoted `- name:`
/// line plus a literal block scalar (`run: |`) whose every line is re-indented to
/// 10 spaces, so a multi-line script stays inside its own step (the validator
/// already rejected control chars and structural breakouts). Empty when the
/// matrix declares no checks, so it renders nothing. `condition` gates every
/// rendered check when one job shape carries multiple verification rungs.
fn source_check_steps(checks: &[SourceCheck], condition: Option<&str>) -> String {
    let mut out = String::new();
    for check in checks {
        let condition = condition
            .map(|condition| format!("        if: {condition}\n"))
            .unwrap_or_default();
        out.push_str(&format!(
            "      - name: \"{name}\"\n{condition}        shell: bash\n        run: |\n",
            name = check.name,
        ));
        for line in check.run.lines() {
            if line.is_empty() {
                out.push('\n');
            } else {
                out.push_str(&format!("          {line}\n"));
            }
        }
    }
    out
}

/// Modeled pre-build prerequisites, rendered as a first-class section *between*
/// runtime materialization and `ost plugin build` — deliberately distinct from
/// `source_checks`, which run after the verification pyramid and so are too late
/// for anything the build depends on (v0.12.0 macOS dogfood). Two prerequisites
/// are modeled today:
///
/// - **Host Python for schema tooling** (when a source cell declares
///   `host_python`): a pinned `setup-python` installs exactly the declared
///   CPython ABI on a hosted runner before the build, so schema-generate never
///   relies on an accidental host interpreter. The step is per-cell gated on
///   `matrix.hosted && matrix.host_python`, and every cell records the resolved
///   Python source as CI evidence.
/// - **Runnable-runtime validation** (always): `ost runtime validate` re-checks
///   the freshly materialized tree, including the Unix `bin-tools-executable`
///   invariant, so a runtime whose tools lost their execute bits fails *here*
///   with visible evidence instead of deep inside `usdGenSchema`.
///
/// Validation runs *after* the declared host Python is installed, not before:
/// a cell that declares `host_python` has said which interpreter the lane is
/// supposed to use, and running the runtime's own checks against whatever the
/// runner happened to ship first contradicts the declaration (report 36 §9).
/// This is a consistency fix, not the fix for that finding — `ost runtime
/// validate` pins the interpreter it probes with itself, so a cell that
/// declares nothing is equally correct.
/// - **Host packages for consuming the runtime** (when a source cell declares
///   `host_packages`): the runner's native installer provisions what the pinned
///   runtime needs to be *consumed*, which is not always what it needs to run.
///   The 26.08 runtime carries a `MaterialXConfig.cmake` that hard-requires X11
///   development headers on Linux, so `find_package(pxr)` fails at configure on
///   a stock `ubuntu-24.04` (report 31). Rendering it from the matrix is what
///   makes `--force` regeneration lossless.
///
/// No arbitrary pre-build shell hook is offered: prerequisites are modeled, not
/// scripted (roadmap v0.12.0 P1).
fn prebuild_steps(matrix: &SupportMatrix) -> String {
    let mut out = String::new();
    if matrix.needs_host_packages() {
        // Dispatch on $RUNNER_OS rather than on a generation-time OS guess, so a
        // self-hosted cell whose labels say nothing about its OS still resolves
        // correctly. Windows reaches the fallback arm and fails loudly: there is
        // no assumed installer there, and silently skipping would hand the
        // configure step the same unexplained failure this modeled away.
        out.push_str(HOST_PACKAGES_STEP);
    }
    if matrix.needs_host_python() {
        out.push_str(&format!(
            "\
\x20     - name: Set up host Python for schema tooling
        if: ${{{{ matrix.hosted && matrix.host_python != '' }}}}
        uses: {SETUP_PYTHON}
        with:
          python-version: ${{{{ matrix.host_python }}}}
      - name: Record the schema-tooling Python contract
        shell: bash
        run: |
          set -euo pipefail
          mkdir -p .ost-ci
          if [ \"${{{{ matrix.hosted }}}}\" = \"true\" ] && [ -n \"${{{{ matrix.host_python }}}}\" ]; then
            source=host-setup-python
          elif [ -n \"${{{{ matrix.host_python }}}}\" ]; then
            source=operator-provisioned
          else
            source=runtime-bundled
          fi
          printf '{{\"schema\":1,\"host_python\":\"%s\",\"source\":\"%s\"}}\\n' \"${{{{ matrix.host_python }}}}\" \"$source\" > .ost-ci/python-setup.json
",
        ));
    }
    out.push_str(
        "\
\x20     - name: Validate the materialized runtime (runnable tools)
        shell: bash
        run: |
          set -euo pipefail
          mkdir -p .ost-ci
          ost runtime validate ${{ matrix.platform }} --profile ${{ matrix.profile }} --json | tee .ost-ci/runtime-validate.json
",
    );
    out
}

/// The steps that only put `ost` and the checkout in place: checkout, bootstrap,
/// and manifest validation. Everything here is cheap and needs no runtime.
///
/// Split out of [`source_preamble`] so the graph-only rung can stop here — it
/// asserts something about the repository, not about a runtime, and making it
/// pay for a runtime pull would defeat the point of having it.
fn checkout_preamble(matrix: &SupportMatrix) -> String {
    let bootstrap = matrix
        .bootstrap
        .as_ref()
        .map(|bootstrap| bootstrap_step(bootstrap, false))
        .unwrap_or_default();
    format!(
        "\
\x20   steps:
      - name: Check out the repository
        uses: {CHECKOUT}
{BILLING_NOTICE}\
{bootstrap}\
{version_check}\
\x20     - name: Validate the CI manifest
        shell: bash
        run: ost ci validate
",
        version_check = ost_version_step(matrix.bootstrap.as_ref()),
    )
}

/// The steps every source-CI job runs before it builds anything: checkout,
/// bootstrap, manifest validation, and the verified pinned runtime.
///
/// Shared by the bundle and workspace jobs so the two cell shapes cannot drift
/// on how the runtime they build against is obtained and trusted.
fn source_preamble(matrix: &SupportMatrix) -> String {
    let policy = matrix
        .trust
        .policy
        .as_deref()
        .map(|path| format!(" --policy {path}"))
        .unwrap_or_default();
    format!(
        "\
{checkout}\
{fetch}\
\x20     - name: Verify and materialize the pinned runtime SDK
        shell: bash
        run: |
          set -euo pipefail
          mkdir -p .ost-ci
          printf '{{\"schema\":1,\"runtime_artifact\":\"%s\",\"require_openusd\":\"%s\",\"require_openusd_version\":\"%s\",\"source\":\"%s\"}}\\n' \"${{{{ matrix.runtime_artifact }}}}\" \"${{{{ matrix.require_openusd }}}}\" \"${{{{ matrix.require_openusd_version }}}}\" \"${{{{ matrix.runtime_remote != '' && 'remote-pull' || 'local-registry' }}}}\" > .ost-ci/runtime-source.json
          set --
          if [ -n \"${{{{ matrix.require_openusd }}}}\" ]; then
            set -- \"$@\" --require-openusd \"${{{{ matrix.require_openusd }}}}\"
          fi
          if [ -n \"${{{{ matrix.require_openusd_version }}}}\" ]; then
            set -- \"$@\" --require-openusd-version \"${{{{ matrix.require_openusd_version }}}}\"
          fi
          ost artifact verify ${{{{ matrix.runtime_artifact }}}} --minimum-trust ${{{{ matrix.minimum_trust }}}} ${{{{ matrix.evidence_flags }}}} \"$@\"{policy}
          ost runtime pull ${{{{ matrix.platform }}}} --profile ${{{{ matrix.profile }}}} --from-artifact ${{{{ matrix.runtime_artifact }}}} --force
      - name: Pull digest-pinned external library artifacts
        shell: bash
        run: ost library pull --target ${{{{ matrix.platform }}}} --profile ${{{{ matrix.profile }}}} --json
{cache_save}\
{prebuild}",
        checkout = checkout_preamble(matrix),
        fetch = runtime_fetch_steps(matrix.bootstrap.as_ref()),
        cache_save = runtime_cache_save_step(matrix.bootstrap.as_ref()),
        prebuild = prebuild_steps(matrix),
    )
}

/// The step list of a **graph-only** workspace job: the dependency-graph gate
/// and nothing else.
///
/// `verify: graph` exists to be the milliseconds-long early PR gate, so it gets
/// a job that stops after the checkout preamble: no runtime artifact is fetched,
/// verified, or materialized, and no host prerequisites are provisioned. Gating
/// those steps inside the build job instead would have left the cheap rung
/// paying for a full `ost runtime pull` — the cost the rung exists to avoid.
fn workspace_graph_steps(matrix: &SupportMatrix) -> String {
    format!(
        "\
{preamble}\
\x20     - name: Validate the workspace dependency graph
        shell: bash
        run: ost plugin test --workspace --graph-only --json
",
        preamble = checkout_preamble(matrix),
    )
}

/// The step list of a **workspace** source-CI job: the dependency-graph gate,
/// then the workspace CMake tree, its CTest suite, the per-bundle verification
/// pyramid, and workspace packaging. Each rung includes every rung before it.
///
/// This is the cell shape a plain library or a workspace-built executable has;
/// `ost build` and `ost test` are the verbs that reach them, and the graph gate
/// is `ost plugin test --workspace --graph-only`, which needs no build at all.
/// The graph rung has a job of its own ([`workspace_graph_steps`]), so every
/// step here builds; later verification/package rungs are gated by `verify`.
fn workspace_steps(matrix: &SupportMatrix) -> String {
    let checks = source_check_steps(
        &matrix.source_checks,
        Some("${{ matrix.verify == 'pyramid' || matrix.verify == 'package' }}"),
    );
    format!(
        "\
{preamble}\
\x20     - name: Validate the workspace dependency graph
        shell: bash
        run: ost plugin test --workspace --graph-only --json
      - name: Build the workspace from source
        shell: bash
        run: ost build --target ${{{{ matrix.platform }}}} --profile ${{{{ matrix.profile }}}} ${{{{ matrix.intent_flags }}}}
      - name: Run the workspace test suite
        if: ${{{{ matrix.verify != 'build' }}}}
        shell: bash
        run: ost test --target ${{{{ matrix.platform }}}} --profile ${{{{ matrix.profile }}}} ${{{{ matrix.intent_flags }}}}
      - name: Build required workspace library snapshots
        if: ${{{{ matrix.verify == 'pyramid' || matrix.verify == 'package' }}}}
        shell: bash
        run: ost plugin build-libraries --target ${{{{ matrix.platform }}}} --profile ${{{{ matrix.profile }}}}
      - name: Run the workspace verification pyramid
        if: ${{{{ matrix.verify == 'pyramid' || matrix.verify == 'package' }}}}
        shell: bash
        run: ost plugin test --workspace --target ${{{{ matrix.platform }}}} --profile ${{{{ matrix.profile }}}} --up-to ${{{{ matrix.up_to }}}} --json
{checks}\
\x20     - name: Package the workspace and aggregate product (never published from this workflow)
        if: ${{{{ matrix.verify == 'package' }}}}
        shell: bash
        run: ost plugin package --workspace --product --target ${{{{ matrix.platform }}}} --profile ${{{{ matrix.profile }}}} --json
      - name: Upload the build logs and CI evidence
        if: always()
        uses: {UPLOAD_ARTIFACT}
        with:
          name: report-${{{{ matrix.name }}}}
          path: |
            .strata/targets/
            **/.strata/reports/
            **/dist/plugins/
            **/dist/tools/
            dist/products/
            .ost-ci/
",
        preamble = source_preamble(matrix),
    )
}

/// The step list of a runtime-independent workspace job. It still uses OST's
/// typed build intent and completion/test evidence, but no runtime artifact is
/// fetched, verified, materialized, exported, or added to the process
/// environment. The explicit CLI flag makes that absence auditable rather than
/// relying on a missing runtime to fail open.
fn runtime_free_workspace_steps(matrix: &SupportMatrix) -> String {
    let host_packages = if matrix.needs_host_packages() {
        HOST_PACKAGES_STEP
    } else {
        ""
    };
    format!(
        "\
{preamble}\
{host_packages}\
\x20     - name: Validate the workspace dependency graph
        shell: bash
        run: ost plugin test --workspace --graph-only --json
      - name: Build the runtime-free workspace from source
        shell: bash
        run: ost build --without-runtime --target ${{{{ matrix.platform }}}} --profile ${{{{ matrix.profile }}}} ${{{{ matrix.intent_flags }}}}
      - name: Run the runtime-free workspace test suite
        if: ${{{{ matrix.verify == 'test' }}}}
        shell: bash
        run: ost test --without-runtime --target ${{{{ matrix.platform }}}} --profile ${{{{ matrix.profile }}}} ${{{{ matrix.intent_flags }}}}
      - name: Upload the build logs and CI evidence
        if: always()
        uses: {UPLOAD_ARTIFACT}
        with:
          name: report-${{{{ matrix.name }}}}
          path: |
            .strata/targets/
            .ost-ci/
",
        preamble = checkout_preamble(matrix),
    )
}

/// The step list of a **bundle** source-CI job.
fn source_steps(matrix: &SupportMatrix) -> String {
    format!(
        "\
{preamble}\
\x20     - name: Build the plugin from source
        shell: bash
        run: ost plugin build ${{{{ matrix.bundle }}}} --target ${{{{ matrix.platform }}}} --profile ${{{{ matrix.profile }}}}
      - name: Run the verification pyramid
        shell: bash
        run: ost plugin test ${{{{ matrix.bundle }}}} --target ${{{{ matrix.platform }}}} --profile ${{{{ matrix.profile }}}} --up-to ${{{{ matrix.up_to }}}} --json
{checks}\
\x20     - name: Package the plugin (never published from this workflow)
        shell: bash
        run: ost plugin package ${{{{ matrix.bundle }}}} --target ${{{{ matrix.platform }}}} --profile ${{{{ matrix.profile }}}}
      - name: Upload the verification report and CI evidence
        if: always()
        uses: {UPLOAD_ARTIFACT}
        with:
          name: report-${{{{ matrix.name }}}}
          path: |
            ${{{{ matrix.bundle }}}}/.strata/reports/
            .ost-ci/
",
        preamble = source_preamble(matrix),
        checks = source_check_steps(&matrix.source_checks, None),
    )
}

/// The include keys every job that builds a bundle **from source** needs: the
/// source-CI jobs and the release-candidate job.
///
/// Both run `ost plugin build` behind [`prebuild_steps`], so both need the same
/// per-cell inputs its steps are gated on. Keeping the two key sets in one place
/// is not tidiness: when only `source_job` grew `host_packages_*`, the release
/// job still rendered the provisioning step — gated on keys its own matrix never
/// defined, which GitHub evaluates as empty — so the step was present, always
/// skipped, and the tag-time candidate build hit the very X11 configure failure
/// the declaration exists to prevent.
///
/// Package lists are space-joined; empty strings are what the rendered step's
/// per-cell gate tests, so a cell that declares nothing costs nothing.
fn source_build_include_keys(cell: &SupportCell) -> String {
    let bundle = cell.bundle.as_deref().unwrap_or(".");
    format!(
        "            bundle: {bundle}\n{}",
        prerequisite_include_keys(cell)
    )
}

/// The include keys a **workspace** cell needs: the same build prerequisites,
/// plus the rung later steps are gated on. Every entry carries a pyramid level
/// so the conditional step's matrix reference is valid even in test-only jobs.
/// The level is only consumed by pyramid/package cells. It defines no `bundle`
/// key — nothing in a workspace job addresses one.
fn workspace_include_keys(cell: &SupportCell) -> String {
    let intent_flags = cell
        .intent
        .as_ref()
        .map_or_else(String::new, |intent| format!("--intent {intent}"));
    format!(
        "            verify: {}\n            intent_flags: \"{}\"\n            up_to: {}\n{}",
        cell.verify().as_str(),
        intent_flags,
        cell.up_to(),
        prerequisite_include_keys(cell)
    )
}

fn runtime_free_workspace_include_keys(cell: &SupportCell) -> String {
    let intent_flags = cell
        .intent
        .as_ref()
        .map_or_else(String::new, |intent| format!("--intent {intent}"));
    let (apt, brew) = match &cell.host_packages {
        Some(packages) => (packages.apt.join(" "), packages.brew.join(" ")),
        None => (String::new(), String::new()),
    };
    format!(
        "            verify: {}\n\
         \x20           intent_flags: \"{}\"\n\
         \x20           host_packages_apt: \"{}\"\n\
         \x20           host_packages_brew: \"{}\"\n",
        cell.verify().as_str(),
        intent_flags,
        apt,
        brew,
    )
}

/// The include keys a **graph-only** workspace cell needs: the rung it declares,
/// and nothing else. Its job builds nothing, so the build prerequisites the
/// runtime fetch and `prebuild_steps` are gated on would all be keys no step
/// reads.
fn workspace_graph_include_keys(cell: &SupportCell) -> String {
    format!("            verify: {}\n", cell.verify().as_str())
}

/// The per-cell inputs [`prebuild_steps`] and the runtime fetch are gated on,
/// shared by every job that builds from the checkout.
///
/// Package lists are space-joined; empty strings are what the rendered step's
/// per-cell gate tests, so a cell that declares nothing costs nothing.
fn prerequisite_include_keys(cell: &SupportCell) -> String {
    let remote = cell
        .runtime_remote
        .as_ref()
        .map(|r| r.uri.as_str())
        .unwrap_or("");
    let host_python = cell.host_python.as_deref().unwrap_or("");
    let (apt, brew) = match &cell.host_packages {
        Some(p) => (p.apt.join(" "), p.brew.join(" ")),
        None => (String::new(), String::new()),
    };
    format!(
        "            runtime_remote: \"{remote}\"\n\
         \x20           host_python: \"{host_python}\"\n\
         \x20           host_packages_apt: \"{apt}\"\n\
         \x20           host_packages_brew: \"{brew}\"\n"
    )
}

/// What a source-CI job builds, which selects both its per-cell include keys
/// and its step list.
///
/// Cells of the same lane render as separate jobs rather than one job whose
/// every step is gated: a step that exists but never runs is the shape that let
/// a release candidate skip its own host provisioning. The graph rung is split
/// out for the same reason and one more — its job needs no runtime at all, and
/// sharing the bundle preamble would have made the cheap gate pay for a full
/// `ost runtime pull`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobShape {
    Bundle,
    Workspace,
    WorkspaceRuntimeFree,
    WorkspaceGraph,
}

/// The job a cell belongs in: its kind, and — for a workspace cell — whether its
/// rung needs a runtime at all.
fn job_shape(cell: &SupportCell) -> JobShape {
    match (cell.is_workspace(), cell.is_runtime_free(), cell.verify()) {
        (false, _, _) => JobShape::Bundle,
        (true, _, WorkspaceVerify::Graph) => JobShape::WorkspaceGraph,
        (true, true, _) => JobShape::WorkspaceRuntimeFree,
        (true, false, _) => JobShape::Workspace,
    }
}

/// One source-CI job (`pr` or `mainline`) over the given cells.
fn source_job(
    matrix: &SupportMatrix,
    id: &str,
    condition: &str,
    shape: JobShape,
    cells: &[&SupportCell],
) -> String {
    let with_runtime_artifact = cells.iter().any(|cell| !cell.is_runtime_free());
    let mut include = String::new();
    for cell in cells {
        let keys = match shape {
            JobShape::Bundle => source_build_include_keys(cell),
            JobShape::Workspace => workspace_include_keys(cell),
            JobShape::WorkspaceRuntimeFree => runtime_free_workspace_include_keys(cell),
            JobShape::WorkspaceGraph => workspace_graph_include_keys(cell),
        };
        include.push_str(&include_entry(matrix, cell, &keys));
    }
    // Hosted cells get a workspace-local OST_HOME so the registry the cache
    // step saves/restores has a deterministic path on every runner OS;
    // self-hosted cells resolve to '' and keep the operator's store (an empty
    // OST_HOME is treated as unset).
    let ost_home = if matrix.bootstrap.is_some() {
        "\n      OST_HOME: ${{ matrix.hosted && format('{0}/.ost-ci-home', github.workspace) || '' }}"
    } else {
        ""
    };
    format!(
        "\
\x20 {id}:
    if: {condition}
    name: ${{{{ matrix.name }}}}
    runs-on: ${{{{ matrix.runs_on }}}}
{env}{ost_home}
    strategy:
      fail-fast: false
      matrix:
        include:
{include}\
{steps}",
        env = ci_env(false, with_runtime_artifact),
        steps = match shape {
            JobShape::Bundle => source_steps(matrix),
            JobShape::Workspace => workspace_steps(matrix),
            JobShape::WorkspaceRuntimeFree => runtime_free_workspace_steps(matrix),
            JobShape::WorkspaceGraph => workspace_graph_steps(matrix),
        },
    )
}

/// Render the source-CI workflow (`pull_request`/`main` cells), or `None`
/// when the matrix declares no source cells.
pub fn generate_source(matrix: &SupportMatrix) -> Option<String> {
    generate_source_with_mode(matrix, SourceWorkflowMode::Direct)
}

fn source_caller_condition(lane: Lane) -> &'static str {
    match lane {
        Lane::PullRequest => "github.event_name == 'pull_request'",
        Lane::Main => "(github.event_name == 'push' && github.ref == 'refs/heads/main')",
        _ => unreachable!("source lanes only"),
    }
}

fn generate_source_with_mode(matrix: &SupportMatrix, mode: SourceWorkflowMode) -> Option<String> {
    let source = matrix.source_cells();
    if source.is_empty() {
        return None;
    }
    let lane_cells = |lane: Lane, shape: JobShape| -> Vec<&SupportCell> {
        source
            .iter()
            .filter(|c| c.lane == lane && job_shape(c) == shape)
            .copied()
            .collect()
    };
    // (job id suffix, shape) in the order the jobs are rendered.
    let shapes = [
        ("", JobShape::Bundle),
        ("-workspace-graph", JobShape::WorkspaceGraph),
        ("-workspace-runtime-free", JobShape::WorkspaceRuntimeFree),
        ("-workspace", JobShape::Workspace),
    ];
    let lanes = [
        (Lane::PullRequest, "pr", "pull_request"),
        (Lane::Main, "mainline", "push"),
    ];

    let mut on = String::new();
    let mut jobs = String::new();
    let mut supported_callers = vec!["github.event_name == 'workflow_dispatch'"];
    for (lane, prefix, event) in lanes {
        let mut lane_has_cells = false;
        for (suffix, shape) in shapes {
            let cells = lane_cells(lane, shape);
            if cells.is_empty() {
                continue;
            }
            lane_has_cells = true;
            let condition = match mode {
                SourceWorkflowMode::Direct => format!("github.event_name == '{event}'"),
                SourceWorkflowMode::Reusable => format!(
                    "{} || github.event_name == 'workflow_dispatch'",
                    source_caller_condition(lane)
                ),
            };
            jobs.push_str(&source_job(
                matrix,
                &format!("{prefix}{suffix}"),
                &condition,
                shape,
                &cells,
            ));
        }
        if lane_has_cells {
            supported_callers.push(source_caller_condition(lane));
            on.push_str(match lane {
                Lane::PullRequest => "  pull_request:\n",
                _ => "  push:\n    branches: [main]\n",
            });
        }
    }

    let regenerate = match mode {
        SourceWorkflowMode::Direct => {
            "# Regenerate after editing the matrix; do not edit the jobs by hand."
        }
        SourceWorkflowMode::Reusable => {
            on = "  workflow_call:\n".into();
            // Reuse a declared runner so an air-gapped/self-hosted matrix
            // never acquires a new hosted-runner requirement. This job only
            // runs if no source job can accept the caller's event/ref. Keeping
            // a failing job prevents unsupported calls from succeeding with
            // every coverage job skipped. Source failures propagate normally.
            let runs_on = matrix
                .runs_on(source[0])
                .into_iter()
                .map(|label| format!("\"{label}\""))
                .collect::<Vec<_>>()
                .join(", ");
            jobs.push_str(&format!(
                "\
\x20 reject-unsupported-caller:
    if: ${{{{ !({condition}) }}}}
    runs-on: [{runs_on}]
    timeout-minutes: 5
    steps:
      - name: Reject a caller with no matching source lane
        shell: bash
        run: |
          echo \"::error::Unsupported source CI caller. Use pull_request with a PR lane, push to main with a main lane, or workflow_dispatch for all source lanes.\" >&2
          exit 1
",
                condition = supported_callers.join(" || "),
            ));
            "# Regenerate with `ost ci generate github --reusable-source`; do not edit the jobs by hand."
        }
    };

    Some(format!(
        "\
# Generated by `ost ci generate github` from openstrata.ci.yaml.
{regenerate}
#
# Source CI: each job checks out the repo, obtains a digest-pinned runtime
# SDK artifact, and builds/tests/packages the bundle from source. On
# GitHub-hosted runners the job bootstraps a pinned, checksum-verified `ost`
# and pulls the runtime from the cell's remote (oci://) reference — an
# actions/cache restore keyed by digest is a speed optimization, never a
# correctness precondition. Self-hosted runners keep their operator-managed
# `ost` and registry (air-gapped local import stays supported).
#
# Fork-PR safety: this workflow never publishes, never promotes, and uses no
# secrets; keep it that way when editing the matrix.
name: ost source ci

on:
{on}
permissions:
  contents: read

jobs:
{jobs}"
    ))
}

fn release_candidate_steps(matrix: &SupportMatrix) -> String {
    let release = matrix.release.as_ref().expect("validated release block");
    let bootstrap = matrix
        .bootstrap
        .as_ref()
        .map(|bootstrap| bootstrap_step(bootstrap, true))
        .unwrap_or_default();
    let policy = matrix
        .trust
        .policy
        .as_deref()
        .expect("validated release policy");
    let reproducibility = if release.reproducible {
        "      - name: Repackage and prove reproducibility\n        shell: bash\n        run: |\n          set -euo pipefail\n          sums=\"$(find \"${{ matrix.bundle }}/.strata/dist\" -type f -name SHA256SUMS -print -quit)\"\n          if [ -z \"$sums\" ]; then echo \"::error title=release::package produced no SHA256SUMS\"; exit 1; fi\n          cp \"$sums\" .ost-release/first-SHA256SUMS\n          ost plugin package ${{ matrix.bundle }} --target ${{ matrix.platform }} --profile ${{ matrix.profile }}\n          cmp .ost-release/first-SHA256SUMS \"$sums\"\n"
    } else {
        ""
    };
    let across_build_reproducibility = if release.reproducible_across_builds {
        "      - name: Rebuild in an isolated root and prove reproducibility\n        shell: bash\n        run: |\n          set -euo pipefail\n          first_sums=\"$(find \"${{ matrix.bundle }}/.strata/dist\" -type f -name SHA256SUMS -print -quit)\"\n          first_manifest=\"$(dirname \"$first_sums\")/manifest.json\"\n          cp \"$first_sums\" .ost-release/across-build-first-SHA256SUMS\n          cp \"$first_manifest\" .ost-release/across-build-first-manifest.json\n          mkdir -p .ost-release/rebuild-source\n          git archive --format=tar HEAD | tar -xf - -C .ost-release/rebuild-source\n          second_bundle=\".ost-release/rebuild-source/${{ matrix.bundle }}\"\n          ost plugin build \"$second_bundle\" --target ${{ matrix.platform }} --profile ${{ matrix.profile }}\n          ost plugin package \"$second_bundle\" --target ${{ matrix.platform }} --profile ${{ matrix.profile }}\n          second_sums=\"$(find \"$second_bundle/.strata/dist\" -type f -name SHA256SUMS -print -quit)\"\n          second_manifest=\"$(dirname \"$second_sums\")/manifest.json\"\n          if ! cmp .ost-release/across-build-first-SHA256SUMS \"$second_sums\"; then\n            echo \"::error title=reproducibility::isolated builds produced different artifacts; first differing sorted manifest entry follows\"\n            diff -u .ost-release/across-build-first-manifest.json \"$second_manifest\" | head -80 || true\n            exit 1\n          fi\n"
    } else {
        ""
    };
    let from_package = if release.from_package {
        "      - name: Test the clean extracted package\n        shell: bash\n        run: ost plugin test ${{ matrix.bundle }} --target ${{ matrix.platform }} --profile ${{ matrix.profile }} --up-to ${{ matrix.up_to }} --from-package --json\n"
    } else {
        ""
    };
    let mut checks = source_check_steps(&matrix.source_checks, None);
    checks.push_str(&source_check_steps(&release.checks, None));
    format!(
        "\
\x20   steps:
      - name: Check out the repository
        uses: {CHECKOUT}
{BILLING_NOTICE}\
{bootstrap}\
{version_check}\
\x20     - name: Enforce tag and bundle version agreement
        shell: bash
        run: |
          set -euo pipefail
          expected=\"v{release_version}\"
          if [ \"$GITHUB_REF_TYPE\" != tag ] || [ \"$GITHUB_REF_NAME\" != \"$expected\" ]; then
            echo \"::error title=release ref::expected tag $expected, got $GITHUB_REF_TYPE $GITHUB_REF_NAME\"; exit 1
          fi
          mkdir -p .ost-release
          ost --json plugin inspect ${{{{ matrix.bundle }}}} --expect-version {release_version} > .ost-release/inspect.json
      - name: Validate the trusted CI manifest
        shell: bash
        run: ost ci validate
{fetch}\
\x20     - name: Verify and materialize the pinned runtime SDK
        shell: bash
        run: |
          set -euo pipefail
          mkdir -p .ost-ci
          set --
          if [ -n \"${{{{ matrix.require_openusd }}}}\" ]; then
            set -- \"$@\" --require-openusd \"${{{{ matrix.require_openusd }}}}\"
          fi
          if [ -n \"${{{{ matrix.require_openusd_version }}}}\" ]; then
            set -- \"$@\" --require-openusd-version \"${{{{ matrix.require_openusd_version }}}}\"
          fi
          ost artifact verify ${{{{ matrix.runtime_artifact }}}} --minimum-trust ${{{{ matrix.minimum_trust }}}} ${{{{ matrix.evidence_flags }}}} \"$@\" --policy {policy}
          ost runtime pull ${{{{ matrix.platform }}}} --profile ${{{{ matrix.profile }}}} --from-artifact ${{{{ matrix.runtime_artifact }}}} --force
{prebuild}\
\x20     - name: Pull digest-pinned external library artifacts
        shell: bash
        run: ost library pull --target ${{{{ matrix.platform }}}} --profile ${{{{ matrix.profile }}}} --json
\x20     - name: Build the release candidate from source
        shell: bash
        run: ost plugin build ${{{{ matrix.bundle }}}} --target ${{{{ matrix.platform }}}} --profile ${{{{ matrix.profile }}}}
      - name: Run the release verification pyramid
        shell: bash
        run: ost plugin test ${{{{ matrix.bundle }}}} --target ${{{{ matrix.platform }}}} --profile ${{{{ matrix.profile }}}} --up-to ${{{{ matrix.up_to }}}} --json
{checks}\
\x20     - name: Package the lean release candidate
        shell: bash
        run: |
          set -euo pipefail
          mkdir -p .ost-release
          ost plugin package ${{{{ matrix.bundle }}}} --target ${{{{ matrix.platform }}}} --profile ${{{{ matrix.profile }}}}
{reproducibility}\
{across_build_reproducibility}\
{from_package}\
\x20     - name: Verify and stage the immutable candidate
        shell: bash
        run: |
          set -euo pipefail
          ost plugin publish ${{{{ matrix.bundle }}}} --target ${{{{ matrix.platform }}}} --profile ${{{{ matrix.profile }}}} | tee .ost-release/publish.txt
          digest=\"$(sed -n 's/^[[:space:]]*digest: \\(sha256:[0-9a-fA-F]\\{{64\\}}\\)$/\\1/p' .ost-release/publish.txt | tail -n 1)\"
          if [ -z \"$digest\" ]; then echo \"::error title=release::publish produced no artifact digest\"; exit 1; fi
          ost artifact verify \"$digest\" --minimum-trust {release_trust} --require-sbom --require-provenance --policy {policy}
          ost artifact export \"$digest\" .ost-release/candidate
          printf '%s\\n' \"$digest\" > .ost-release/candidate/artifact.digest
          printf '%s\\n' \"${{{{ matrix.name }}}}\" > .ost-release/candidate/cell.name
      - name: Upload the immutable candidate handoff
        uses: {UPLOAD_ARTIFACT}
        with:
          name: candidate-${{{{ matrix.name }}}}
          path: .ost-release/candidate/
          if-no-files-found: error
      - name: Upload release reports and CI evidence
        if: always()
        uses: {UPLOAD_ARTIFACT}
        with:
          name: release-report-${{{{ matrix.name }}}}
          path: |
            ${{{{ matrix.bundle }}}}/.strata/reports/
            .ost-ci/
            .ost-release/inspect.json
            .ost-release/publish.txt
",
        release_version = release.version,
        release_trust = matrix.trust.release_min_trust,
        version_check = ost_version_step(matrix.bootstrap.as_ref()),
        fetch = runtime_fetch_steps(matrix.bootstrap.as_ref()),
        prebuild = prebuild_steps(matrix),
    )
}

fn release_candidate_job(matrix: &SupportMatrix, cells: &[&SupportCell]) -> String {
    let mut include = String::new();
    for cell in cells {
        // The same keys the source jobs emit: a candidate cell is a source cell
        // (`publish: candidate` sits on a `main` lane) and this job builds it
        // from source through the same prebuild steps.
        include.push_str(&include_entry(
            matrix,
            cell,
            &source_build_include_keys(cell),
        ));
    }
    let ost_home = if matrix.bootstrap.is_some() {
        "\n      OST_HOME: ${{ matrix.hosted && format('{0}/.ost-release-home', github.workspace) || '' }}"
    } else {
        ""
    };
    format!(
        "\
\x20 candidates:
    needs: validate-release-ref
    name: candidate ${{{{ matrix.name }}}}
    runs-on: ${{{{ matrix.runs_on }}}}
{env}{ost_home}
    strategy:
      fail-fast: false
      matrix:
        include:
{include}\
{steps}",
        env = ci_env(false, true),
        steps = release_candidate_steps(matrix),
    )
}

fn release_publisher_job(matrix: &SupportMatrix) -> String {
    let release = matrix.release.as_ref().expect("validated release block");
    if release.mode != ReleaseMode::Publish {
        return String::new();
    }
    let runner_name = release
        .publisher_runner
        .as_deref()
        .expect("validated publisher runner");
    let runner = matrix
        .runners
        .get(runner_name)
        .expect("validated publisher runner profile");
    let runs_on = runner
        .runs_on()
        .into_iter()
        .map(|label| format!("\"{label}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let environment = release
        .environment
        .as_deref()
        .map(|name| format!("    environment: {name}\n"))
        .unwrap_or_default();
    let bootstrap = matrix
        .bootstrap
        .as_ref()
        .map(|bootstrap| bootstrap_step(bootstrap, true))
        .unwrap_or_default();
    let policy = matrix
        .trust
        .policy
        .as_deref()
        .expect("validated release policy");
    let destination = release
        .destination
        .as_deref()
        .expect("validated release destination");
    format!(
        "\
\x20 publish:
    needs: candidates
    name: Publish verified candidates
    runs-on: ${{{{ matrix.runs_on }}}}
{environment}\
\x20   permissions:
      contents: read
      id-token: write
      packages: write
    env:
      OST_HOME: ${{{{ github.workspace }}}}/.ost-publish-home
    strategy:
      matrix:
        include:
          - name: {runner_name}
            hosted: {hosted}
            runs_on: [{runs_on}]
    steps:
      - name: Check out the repository trust policy
        uses: {CHECKOUT}
{bootstrap}\
{version_check}\
\x20     - name: Download immutable candidate handoffs
        uses: {DOWNLOAD_ARTIFACT}
        with:
          pattern: candidate-*
          path: .ost-release/candidates
      - name: Re-verify and publish candidates
        shell: bash
        # The registry credential is step-scoped: bootstrap and download run
        # without it.
        env:
          OST_REGISTRY_USER: ${{{{ github.actor }}}}
          OST_REGISTRY_PASSWORD: ${{{{ secrets.GITHUB_TOKEN }}}}
        run: |
          set -euo pipefail
          mkdir -p .ost-release/results
          found=0
          for candidate in .ost-release/candidates/candidate-*; do
            [ -d \"$candidate\" ] || continue
            found=1
            digest=\"$(tr -d '\\r\\n' < \"$candidate/artifact.digest\")\"
            cell=\"$(tr -d '\\r\\n' < \"$candidate/cell.name\")\"
            case \"$digest\" in sha256:[0-9a-fA-F]*) ;; *) echo \"::error title=release::invalid candidate digest\"; exit 1 ;; esac
            ost artifact import \"$candidate\"
            ost artifact verify \"$digest\" --minimum-trust {release_trust} --require-sbom --require-provenance --policy {policy}
            ost --json artifact push \"$digest\" \"{destination}:{release_version}-$cell\" --policy {policy} > \".ost-release/results/$cell.json\"
          done
          if [ \"$found\" != 1 ]; then echo \"::error title=release::no candidate handoffs downloaded\"; exit 1; fi
      - name: Upload publication evidence
        if: always()
        uses: {UPLOAD_ARTIFACT}
        with:
          name: publication-evidence
          path: .ost-release/results/
          if-no-files-found: error
",
        hosted = runner.is_hosted(),
        release_version = release.version,
        release_trust = matrix.trust.release_min_trust,
        version_check = ost_version_step(matrix.bootstrap.as_ref()),
    )
}

/// Render the tag-triggered trusted release workflow, or `None` when the
/// matrix has no release contract.
pub fn generate_release(matrix: &SupportMatrix) -> Option<String> {
    let release = matrix.release.as_ref()?;
    let candidates = matrix.candidate_cells();
    let candidate_job = release_candidate_job(matrix, &candidates);
    let publisher = release_publisher_job(matrix);
    Some(format!(
        "\
# Generated by `ost ci generate github` from openstrata.ci.yaml.
# Regenerate after editing the matrix; do not edit the jobs by hand.
#
# Trusted release: a read-only tag/ref gate feeds isolated candidate builders.
# Only the final publisher receives OIDC/package permissions, and only after
# every candidate passes reproducibility, clean-package, evidence, and policy
# verification. Draft mode intentionally omits that publisher job.
name: ost trusted release

on:
  push:
    tags: [\"v*\"]

permissions:
  contents: read

jobs:
  validate-release-ref:
    name: Validate release ref
    runs-on: ubuntu-latest
    steps:
      - name: Require the exact release tag
        shell: bash
        run: |
          set -euo pipefail
          expected=\"v{version}\"
          if [ \"$GITHUB_REF_TYPE\" != tag ] || [ \"$GITHUB_REF_NAME\" != \"$expected\" ]; then
            echo \"::error title=release ref::expected tag $expected, got $GITHUB_REF_TYPE $GITHUB_REF_NAME\"; exit 1
          fi
{candidate_job}\
{publisher}",
        version = release.version,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::matrix::{
        Acknowledgement, Billing, CellKind, HostOs, HostSpec, Lane, OstBootstrap, Publish,
        ReleaseLane, RequireEvidence, RunnerKind, RunnerProfile, RuntimeRemote, SourceCheck,
        SupportCell, TrustRequirements, WorkspaceVerify, MATRIX_SCHEMA,
    };
    use ost_artifact::TrustLevel;
    use std::collections::BTreeMap;

    fn cell(name: &str) -> SupportCell {
        SupportCell {
            name: name.into(),
            lane: Lane::default(),
            runner: None,
            support: None,
            require_evidence: None,
            runtime_artifact: Some(format!("sha256:{}", "ab".repeat(32))),
            require_openusd: None,
            require_openusd_version: None,
            runtime_remote: None,
            plugin_artifact: Some(format!("sha256:{}", "cd".repeat(32))),
            kind: CellKind::default(),
            bundle: None,
            verify: None,
            intent: None,
            platform: "cy2026".into(),
            profile: "usd".into(),
            up_to: Some(5),
            host_python: None,
            host_packages: None,
            publish: Publish::default(),
            trust: Default::default(),
            host: HostSpec::default(),
        }
    }

    fn matrix() -> SupportMatrix {
        SupportMatrix {
            schema: MATRIX_SCHEMA,
            trust: Default::default(),
            require_evidence: Default::default(),
            bootstrap: None,
            runners: BTreeMap::new(),
            source_checks: vec![],
            release: None,
            external_workflows: vec![],
            cells: vec![
                SupportCell {
                    up_to: Some(4),
                    host: HostSpec {
                        os: HostOs::Linux,
                        labels: vec!["self-hosted".into(), "linux".into()],
                    },
                    ..cell("linux-usd-toy")
                },
                SupportCell {
                    host: HostSpec {
                        os: HostOs::Windows,
                        labels: vec![],
                    },
                    ..cell("windows-usd-toy")
                },
            ],
        }
    }

    fn lanes_matrix() -> SupportMatrix {
        let mut runners = BTreeMap::new();
        runners.insert(
            "windows-hosted".to_string(),
            RunnerProfile {
                kind: RunnerKind::GithubHosted,
                image: Some("windows-2022".into()),
                labels: vec![],
                capabilities: vec![],
                billing: None,
            },
        );
        SupportMatrix {
            schema: MATRIX_SCHEMA,
            trust: Default::default(),
            require_evidence: Default::default(),
            bootstrap: Some(Bootstrap {
                ost: OstBootstrap {
                    version: "0.9.0".into(),
                    repository: "animu-sphere/open-strata".into(),
                    sha256: BTreeMap::from([(
                        "x86_64-pc-windows-msvc".to_string(),
                        "ee".repeat(32),
                    )]),
                },
            }),
            runners,
            source_checks: vec![],
            release: None,
            external_workflows: vec![],
            cells: vec![
                SupportCell {
                    lane: Lane::PullRequest,
                    runner: Some("windows-hosted".into()),
                    plugin_artifact: None,
                    bundle: Some("plugins/toy".into()),
                    up_to: Some(4),
                    runtime_remote: Some(RuntimeRemote {
                        uri: format!(
                            "oci://ghcr.io/owner/openstrata-runtime@sha256:{}",
                            "ee".repeat(32)
                        ),
                        expected_oci_digest: Some(format!("sha256:{}", "ee".repeat(32))),
                    }),
                    ..cell("plugin-pr-windows")
                },
                SupportCell {
                    host: HostSpec {
                        os: HostOs::Linux,
                        labels: vec!["self-hosted".into(), "linux".into()],
                    },
                    ..cell("linux-usd-support")
                },
            ],
        }
    }

    fn release_matrix() -> SupportMatrix {
        let mut matrix = lanes_matrix();
        matrix.runners.get_mut("windows-hosted").unwrap().billing = Some(Billing {
            acknowledgement: Acknowledgement::Required,
        });
        matrix.trust = TrustRequirements {
            policy: Some("openstrata-artifact-policy.toml".into()),
            pr_min_trust: TrustLevel::Attested,
            main_min_trust: TrustLevel::Verified,
            release_min_trust: TrustLevel::Trusted,
        };
        matrix.cells[0].lane = Lane::Main;
        matrix.cells[0].publish = Publish::Candidate;
        matrix.cells[0].trust = TrustLevel::Trusted;
        matrix.release = Some(ReleaseLane {
            version: "1.2.3".into(),
            mode: ReleaseMode::Publish,
            destination: Some("oci://ghcr.io/owner/plugin".into()),
            publisher_runner: Some("windows-hosted".into()),
            environment: Some("release".into()),
            reproducible: true,
            reproducible_across_builds: true,
            from_package: true,
            checks: vec![SourceCheck {
                name: "Release corpus smoke".into(),
                run: "ctest --test-dir build/corpus --output-on-failure".into(),
            }],
        });
        matrix.validate().unwrap();
        matrix
    }

    #[test]
    fn workflow_is_deterministic_valid_yaml_with_one_entry_per_cell() {
        let a = generate_support(&matrix()).unwrap();
        let b = generate_support(&matrix()).unwrap();
        assert_eq!(a, b, "generation is deterministic");

        // It parses as YAML and carries an explicit include per cell.
        let doc: serde_yaml::Value = serde_yaml::from_str(&a).unwrap();
        let include = &doc["jobs"]["scheduled"]["strategy"]["matrix"]["include"];
        let entries = include.as_sequence().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["name"], "linux-usd-toy");
        assert_eq!(
            entries[0]["runtime_artifact"],
            format!("sha256:{}", "ab".repeat(32))
        );
        assert_eq!(entries[0]["up_to"], 4);
        // Labels win; a label-less cell falls back to the hosted runner.
        assert_eq!(entries[0]["runs_on"].as_sequence().unwrap().len(), 2);
        assert_eq!(entries[1]["runs_on"][0], "windows-latest");
        assert_eq!(entries[1]["hosted"], true);

        // `steps` must live under the job. A column-0 `steps:` (the v0.6.0
        // string-continuation bug) still *parses* as YAML — it just becomes a
        // stray top-level key — so assert placement, not merely parseability.
        let steps = doc["jobs"]["scheduled"]["steps"].as_sequence().unwrap();
        assert_eq!(steps.len(), 7);
        assert!(doc.get("steps").is_none(), "no stray top-level steps key");

        // Never a Cartesian product: only `include`, no free axes.
        let m = doc["jobs"]["scheduled"]["strategy"]["matrix"]
            .as_mapping()
            .unwrap();
        assert_eq!(m.len(), 1, "matrix has only the include list");

        // Scheduled, not per-PR; fail-fast off; actions SHA-pinned.
        assert!(doc["on"]["schedule"].is_sequence());
        assert!(doc["on"].get("workflow_dispatch").is_none());
        assert_eq!(
            doc["jobs"]["scheduled"]["if"],
            "github.event_name == 'schedule'"
        );
        assert_eq!(doc["jobs"]["scheduled"]["strategy"]["fail-fast"], false);
        assert!(a.contains("actions/upload-artifact@043fb46d1a93c77aae656e7c1c64a875d1fc6a0a"));
        assert!(!a.contains("@v"), "no mutable action tags");

        // CI evidence: the job exports the OST_CI_* contract so every report
        // written inside it records which support claim it proves.
        let env = &doc["jobs"]["scheduled"]["env"];
        assert_eq!(env["OST_CI_CELL"], "${{ matrix.name }}");
        assert_eq!(env["OST_CI_LANE"], "${{ matrix.lane }}");
        assert_eq!(
            env["OST_CI_PLUGIN_ARTIFACT"],
            "${{ matrix.plugin_artifact }}"
        );
        assert_eq!(entries[0]["lane"], "scheduled");

        // All cells are lane-default (scheduled): no source workflow.
        assert!(generate_source(&matrix()).is_none());
        assert_eq!(generate_github(&matrix()).len(), 1);
    }

    #[test]
    fn source_workflow_builds_from_source_on_the_profile_runner() {
        let m = lanes_matrix();
        let a = generate_source(&m).unwrap();
        assert_eq!(a, generate_source(&m).unwrap(), "deterministic");

        let doc: serde_yaml::Value = serde_yaml::from_str(&a).unwrap();
        // PR cells only: a pull_request trigger, no push trigger, one pr job.
        assert!(doc["on"]
            .as_mapping()
            .unwrap()
            .contains_key(serde_yaml::Value::from("pull_request")));
        assert!(!doc["on"]
            .as_mapping()
            .unwrap()
            .contains_key(serde_yaml::Value::from("push")));
        let entries = doc["jobs"]["pr"]["strategy"]["matrix"]["include"]
            .as_sequence()
            .unwrap();
        assert_eq!(entries.len(), 1);
        // The hosted profile maps to its fixed image and is flagged hosted.
        assert_eq!(entries[0]["runs_on"][0], "windows-2022");
        assert_eq!(entries[0]["hosted"], true);
        assert_eq!(entries[0]["bundle"], "plugins/toy");
        // No plugin artifact: the bundle is built from the checkout.
        assert!(entries[0].get("plugin_artifact").is_none());

        let steps = doc["jobs"]["pr"]["steps"].as_sequence().unwrap();
        assert!(doc.get("steps").is_none(), "steps live under the job");
        let names: Vec<&str> = steps.iter().map(|s| s["name"].as_str().unwrap()).collect();
        assert!(names.iter().any(|n| n.contains("billing notice")));
        assert!(names.iter().any(|n| n.contains("Build the plugin")));
        // Fork-PR safety: read-only token, no publish step, no secrets.
        assert_eq!(doc["permissions"]["contents"], "read");
        assert!(!a.contains("plugin publish"), "source CI never publishes");
        assert!(!a.contains("secrets."), "source CI uses no secrets");

        // CI evidence: lane + profile travel in the include entry, and the
        // job exports the OST_CI_* contract (no plugin digest on source CI —
        // the bundle is built from the checkout).
        assert_eq!(entries[0]["lane"], "pull_request");
        assert_eq!(entries[0]["runner_profile"], "windows-hosted");
        let env = &doc["jobs"]["pr"]["env"];
        assert_eq!(env["OST_CI_CELL"], "${{ matrix.name }}");
        assert_eq!(env["OST_CI_RUNS_ON"], "${{ join(matrix.runs_on, ',') }}");
        assert!(env.get("OST_CI_PLUGIN_ARTIFACT").is_none());

        // The support half renders the scheduled cell alongside.
        let workflows = generate_github(&m);
        assert_eq!(workflows.len(), 2);
        assert_eq!(workflows[0].path, WORKFLOW_PATH);
        assert_eq!(workflows[1].path, SOURCE_WORKFLOW_PATH);
    }

    /// usd-vrm-plugins reports 28 §2 / 32 §1: a plain library and a CLI
    /// executable that no bundle requires need a cell of their own. It renders
    /// as a separate job — same runtime preamble, different verbs — so a
    /// bundle job never carries steps it would always skip.
    #[test]
    fn a_workspace_cell_renders_its_own_job_with_the_workspace_verbs() {
        let mut m = lanes_matrix();
        m.cells.push(SupportCell {
            kind: CellKind::Workspace,
            lane: Lane::PullRequest,
            plugin_artifact: None,
            up_to: None,
            verify: Some(WorkspaceVerify::Test),
            host: HostSpec {
                os: HostOs::Linux,
                labels: vec!["self-hosted".into(), "linux".into()],
            },
            ..cell("workspace-pr-linux")
        });
        m.validate().unwrap();

        let yaml = generate_source(&m).unwrap();
        assert_eq!(yaml, generate_source(&m).unwrap(), "deterministic");
        let doc: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();

        // The bundle job is untouched and the workspace job is its own.
        let bundle_entries = doc["jobs"]["pr"]["strategy"]["matrix"]["include"]
            .as_sequence()
            .unwrap();
        assert_eq!(bundle_entries.len(), 1);
        let entries = doc["jobs"]["pr-workspace"]["strategy"]["matrix"]["include"]
            .as_sequence()
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["name"], "workspace-pr-linux");
        assert_eq!(entries[0]["verify"], "test");
        assert_eq!(entries[0]["up_to"], crate::matrix::DEFAULT_UP_TO);
        assert!(
            entries[0].get("bundle").is_none(),
            "a workspace cell addresses no bundle"
        );

        let steps = doc["jobs"]["pr-workspace"]["steps"].as_sequence().unwrap();
        let names: Vec<&str> = steps.iter().map(|s| s["name"].as_str().unwrap()).collect();
        assert!(names.iter().any(|n| n.contains("dependency graph")));
        assert!(names.iter().any(|n| n.contains("Build the workspace")));
        assert!(names.iter().any(|n| n.contains("workspace test suite")));
        assert!(
            !names.iter().any(|n| n.contains("Build the plugin")),
            "the workspace job runs no bundle verb: {names:?}"
        );
        // It shares the preamble that obtains and trusts the runtime.
        assert!(names.iter().any(|n| n.contains("materialize the pinned")));

        let runs: Vec<&str> = steps.iter().filter_map(|s| s["run"].as_str()).collect();
        assert!(runs
            .iter()
            .any(|r| r.contains("ost plugin test --workspace --graph-only")));
        assert!(runs.iter().any(|r| r.starts_with("ost build --target")));
        assert!(runs.iter().any(|r| r.starts_with("ost test --target")));
        let pyramid = steps
            .iter()
            .position(|step| step["name"] == "Run the workspace verification pyramid")
            .unwrap();
        let prepare = &steps[pyramid - 1];
        assert_eq!(prepare["if"], steps[pyramid]["if"]);
        assert_eq!(prepare["run"], "ost plugin build-libraries --target ${{ matrix.platform }} --profile ${{ matrix.profile }}");
    }

    /// YAML parsing does not type-check expressions. Check the property names
    /// used by each job against its own include entries (including skipped
    /// steps), rather than merely asserting that the document parses (#275).
    fn assert_matrix_references_exist(document: &serde_yaml::Value) {
        for (id, job) in document["jobs"].as_mapping().unwrap() {
            let Some(entries) = job["strategy"]["matrix"]["include"].as_sequence() else {
                continue;
            };
            let yaml = serde_yaml::to_string(job).unwrap();
            for reference in yaml.split("matrix.").skip(1) {
                let property = reference
                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .next()
                    .unwrap();
                assert!(
                    entries.iter().all(|entry| entry.get(property).is_some()),
                    "job {id:?} references undefined matrix.{property}"
                );
            }
        }
    }

    #[test]
    fn reusable_source_preserves_every_job_shape_and_rejects_unsupported_callers() {
        let mut matrix = lanes_matrix();
        let main = SupportCell {
            name: "main-bundle".into(),
            lane: Lane::Main,
            ..matrix.cells[0].clone()
        };
        matrix.cells.push(main);
        for verify in [WorkspaceVerify::Graph, WorkspaceVerify::Test] {
            matrix.cells.push(SupportCell {
                kind: CellKind::Workspace,
                lane: Lane::PullRequest,
                plugin_artifact: None,
                runtime_artifact: (verify != WorkspaceVerify::Graph)
                    .then(|| format!("sha256:{}", "ab".repeat(32))),
                up_to: None,
                verify: Some(verify),
                host: HostSpec {
                    os: HostOs::Linux,
                    labels: vec!["self-hosted".into(), "linux".into()],
                },
                ..cell(&format!("workspace-{}", verify.as_str()))
            });
        }
        matrix.cells.push(SupportCell {
            kind: CellKind::Workspace,
            lane: Lane::PullRequest,
            runner: Some("windows-hosted".into()),
            runtime_artifact: None,
            plugin_artifact: None,
            up_to: None,
            verify: Some(WorkspaceVerify::Test),
            ..cell("runtime-free")
        });
        matrix.validate().unwrap();

        let direct = generate_github(&matrix);
        let reusable = generate_github_with_source_mode(&matrix, SourceWorkflowMode::Reusable);
        assert_eq!(
            reusable,
            generate_github_with_source_mode(&matrix, SourceWorkflowMode::Reusable),
            "deterministic"
        );
        assert_eq!(direct[0], reusable[0], "support workflow is unchanged");
        let direct: serde_yaml::Value = serde_yaml::from_str(&direct[1].yaml).unwrap();
        let callable: serde_yaml::Value = serde_yaml::from_str(&reusable[1].yaml).unwrap();
        assert_eq!(callable["on"].as_mapping().unwrap().len(), 1);
        assert!(callable["on"].get("workflow_call").is_some());
        assert_eq!(callable["permissions"], direct["permissions"]);
        assert_matrix_references_exist(&callable);
        for (id, job) in direct["jobs"].as_mapping().unwrap() {
            let mut expected = job.clone();
            let guard = if id.as_str().unwrap().starts_with("pr") {
                "github.event_name == 'pull_request' || github.event_name == 'workflow_dispatch'"
            } else {
                "(github.event_name == 'push' && github.ref == 'refs/heads/main') || github.event_name == 'workflow_dispatch'"
            };
            expected["if"] = guard.into();
            assert_eq!(
                callable["jobs"][id], expected,
                "all steps/inputs for {id:?}"
            );
            assert!(callable["jobs"][id].get("continue-on-error").is_none());
        }
        let reject = &callable["jobs"]["reject-unsupported-caller"];
        assert_eq!(
            reject["if"],
            "${{ !(github.event_name == 'workflow_dispatch' || github.event_name == 'pull_request' || (github.event_name == 'push' && github.ref == 'refs/heads/main')) }}"
        );
        assert_eq!(reject["runs-on"][0], "windows-2022");
        assert!(reject["steps"][0]["run"]
            .as_str()
            .unwrap()
            .ends_with("exit 1\n"));
        assert!(!reusable[1].yaml.contains("secrets."));
        assert!(!reusable[1].yaml.contains("plugin publish"));
        assert!(!reusable[1].yaml.contains("continue-on-error"));
    }

    #[test]
    fn reusable_source_rejects_a_caller_whose_lane_is_missing() {
        for (lane, expected) in [
            (Lane::PullRequest, "${{ !(github.event_name == 'workflow_dispatch' || github.event_name == 'pull_request') }}"),
            (Lane::Main, "${{ !(github.event_name == 'workflow_dispatch' || (github.event_name == 'push' && github.ref == 'refs/heads/main')) }}"),
        ] {
            let mut matrix = lanes_matrix();
            matrix.cells.retain(|cell| cell.lane.is_source());
            matrix.cells[0].lane = lane;
            matrix.validate().unwrap();
            let yaml = generate_source_with_mode(&matrix, SourceWorkflowMode::Reusable).unwrap();
            let document: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
            assert_eq!(document["jobs"]["reject-unsupported-caller"]["if"], expected);
        }
    }

    #[test]
    fn reusable_source_does_not_change_the_trusted_release_workflow() {
        let matrix = release_matrix();
        let direct = generate_github(&matrix);
        let reusable = generate_github_with_source_mode(&matrix, SourceWorkflowMode::Reusable);
        for workflow in direct
            .iter()
            .filter(|workflow| workflow.path != SOURCE_WORKFLOW_PATH)
        {
            assert_eq!(
                reusable.iter().find(|other| other.path == workflow.path),
                Some(workflow)
            );
        }
        assert_eq!(
            generate_github(&self::matrix()),
            generate_github_with_source_mode(&self::matrix(), SourceWorkflowMode::Reusable),
            "no source cells, no reusable workflow"
        );
    }

    #[test]
    fn workspace_matrix_expressions_are_defined_for_lower_and_mixed_rungs() {
        for rungs in [
            vec![(WorkspaceVerify::Test, None)],
            vec![(WorkspaceVerify::Build, None)],
            vec![
                (WorkspaceVerify::Test, None),
                (WorkspaceVerify::Pyramid, Some(4)),
                (WorkspaceVerify::Package, Some(6)),
            ],
        ] {
            let mut matrix = lanes_matrix();
            matrix.cells = rungs
                .iter()
                .map(|&(verify, up_to)| SupportCell {
                    kind: CellKind::Workspace,
                    lane: Lane::PullRequest,
                    plugin_artifact: None,
                    up_to,
                    verify: Some(verify),
                    host: HostSpec {
                        os: HostOs::Linux,
                        labels: vec!["self-hosted".into(), "linux".into()],
                    },
                    ..cell(&format!("workspace-{}", verify.as_str()))
                })
                .collect();
            matrix.validate().unwrap();
            let document: serde_yaml::Value =
                serde_yaml::from_str(&generate_source(&matrix).unwrap()).unwrap();
            assert_matrix_references_exist(&document);
            let job = &document["jobs"]["pr-workspace"];
            for (entry, &(_, level)) in job["strategy"]["matrix"]["include"]
                .as_sequence()
                .unwrap()
                .iter()
                .zip(&rungs)
            {
                assert_eq!(
                    entry["up_to"],
                    level.unwrap_or(crate::matrix::DEFAULT_UP_TO)
                );
            }
            let steps = job["steps"].as_sequence().unwrap();
            assert!(steps.iter().any(|step| {
                step["run"]
                    .as_str()
                    .is_some_and(|run| run.starts_with("ost test --target"))
                    && step["if"] == "${{ matrix.verify != 'build' }}"
            }));
            assert!(steps.iter().any(|step| {
                step["run"]
                    .as_str()
                    .is_some_and(|run| run.contains("--up-to ${{ matrix.up_to }}"))
                    && step["if"]
                        == "${{ matrix.verify == 'pyramid' || matrix.verify == 'package' }}"
            }));
        }
    }

    #[test]
    fn a_runtime_free_workspace_job_carries_intent_without_runtime_contract_keys() {
        let mut matrix = lanes_matrix();
        matrix.cells.push(SupportCell {
            kind: CellKind::Workspace,
            lane: Lane::PullRequest,
            runner: Some("windows-hosted".into()),
            runtime_artifact: None,
            plugin_artifact: None,
            up_to: None,
            verify: Some(WorkspaceVerify::Test),
            intent: Some("core-msvc".into()),
            ..cell("runtime-free-core")
        });
        matrix.validate().unwrap();

        let yaml = generate_source(&matrix).unwrap();
        let document: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        let job = &document["jobs"]["pr-workspace-runtime-free"];
        let entry = &job["strategy"]["matrix"]["include"][0];
        assert_eq!(entry["intent_flags"], "--intent core-msvc");
        for absent in [
            "runtime_artifact",
            "runtime_remote",
            "minimum_trust",
            "evidence_flags",
            "host_python",
        ] {
            assert!(
                entry.get(absent).is_none(),
                "unexpected {absent}: {entry:?}"
            );
        }
        let env = job["env"].as_mapping().unwrap();
        assert!(
            !env.contains_key(serde_yaml::Value::from("OST_CI_RUNTIME_ARTIFACT")),
            "runtime-free evidence must not claim a runtime: {env:?}"
        );

        let steps = job["steps"].as_sequence().unwrap();
        let names = steps
            .iter()
            .filter_map(|step| step["name"].as_str())
            .collect::<Vec<_>>();
        assert!(!names.iter().any(|name| name.contains("runtime SDK")));
        assert!(!names
            .iter()
            .any(|name| name.contains("materialized runtime")));
        let runs = steps
            .iter()
            .filter_map(|step| step["run"].as_str())
            .collect::<Vec<_>>();
        assert!(runs.iter().any(|run| {
            run.starts_with("ost build --without-runtime")
                && run.contains("${{ matrix.intent_flags }}")
        }));
        assert!(runs.iter().any(|run| {
            run.starts_with("ost test --without-runtime")
                && run.contains("${{ matrix.intent_flags }}")
        }));
        assert!(runs.iter().all(|run| !run.contains("ost runtime pull")));
        assert!(runs.iter().all(|run| !run.contains("ost artifact verify")));
    }

    /// `verify: graph` is the cheap early PR gate, so it renders as a job that
    /// stops after the checkout preamble: it must not fetch, verify, or
    /// materialize a runtime, because a rung that pays for `ost runtime pull` is
    /// not the rung its callers were promised.
    #[test]
    fn the_graph_rung_renders_a_job_that_materializes_no_runtime() {
        let mut m = lanes_matrix();
        m.cells.push(SupportCell {
            kind: CellKind::Workspace,
            lane: Lane::PullRequest,
            runtime_artifact: None,
            plugin_artifact: None,
            up_to: None,
            verify: Some(WorkspaceVerify::Graph),
            host: HostSpec {
                os: HostOs::Linux,
                labels: vec!["self-hosted".into(), "linux".into()],
            },
            ..cell("workspace-graph-gate")
        });
        m.validate().unwrap();

        let doc: serde_yaml::Value = serde_yaml::from_str(&generate_source(&m).unwrap()).unwrap();
        let job = &doc["jobs"]["pr-workspace-graph"];
        let entries = job["strategy"]["matrix"]["include"].as_sequence().unwrap();
        assert_eq!(entries[0]["verify"], "graph");
        // Neither ladder's knobs, and none of the build prerequisites: this job
        // reads exactly one per-cell key beyond its identity.
        for absent in ["bundle", "up_to", "host_packages_apt", "runtime_remote"] {
            assert!(
                entries[0].get(absent).is_none(),
                "a graph-only cell defines no {absent} key: {:?}",
                entries[0]
            );
        }

        let steps = job["steps"].as_sequence().unwrap();
        let names: Vec<&str> = steps.iter().map(|s| s["name"].as_str().unwrap()).collect();
        assert!(names.iter().any(|n| n.contains("dependency graph")));
        for forbidden in [
            "materialize the pinned",
            "Build the workspace",
            "test suite",
        ] {
            assert!(
                !names.iter().any(|n| n.contains(forbidden)),
                "the graph rung must not run '{forbidden}': {names:?}"
            );
        }
        // No step is gated on the rung: the job *is* the rung. (The preamble's
        // own `matrix.hosted` gates are about the runner, not the ladder.)
        assert!(
            steps
                .iter()
                .filter_map(|s| s["if"].as_str())
                .all(|gate| !gate.contains("matrix.verify")),
            "a graph job renders no rung-gated step: {steps:?}"
        );
    }

    /// The build and later rungs share one job, since all need the same runtime;
    /// only the steps after the declared cumulative rung are gated out.
    #[test]
    fn the_workspace_job_gates_only_the_test_rung() {
        let mut m = lanes_matrix();
        m.cells.push(SupportCell {
            kind: CellKind::Workspace,
            lane: Lane::PullRequest,
            plugin_artifact: None,
            up_to: None,
            verify: Some(WorkspaceVerify::Build),
            host: HostSpec {
                os: HostOs::Linux,
                labels: vec!["self-hosted".into(), "linux".into()],
            },
            ..cell("workspace-build-rung")
        });
        m.validate().unwrap();

        let doc: serde_yaml::Value = serde_yaml::from_str(&generate_source(&m).unwrap()).unwrap();
        assert!(
            doc["jobs"].get("pr-workspace-graph").is_none(),
            "no graph cell, no graph job"
        );
        let steps = doc["jobs"]["pr-workspace"]["steps"].as_sequence().unwrap();
        let gated = |name: &str| -> Option<String> {
            steps
                .iter()
                .find(|s| s["name"].as_str().is_some_and(|n| n.contains(name)))
                .and_then(|s| s["if"].as_str())
                .map(str::to_string)
        };
        assert_eq!(gated("Build the workspace"), None, "the build rung is why");
        assert_eq!(
            gated("dependency graph"),
            None,
            "the graph gate always runs"
        );
        assert_eq!(
            gated("workspace test suite").as_deref(),
            Some("${{ matrix.verify != 'build' }}")
        );
        // The runtime this job builds against is still obtained and trusted.
        let names: Vec<&str> = steps.iter().map(|s| s["name"].as_str().unwrap()).collect();
        assert!(names.iter().any(|n| n.contains("materialize the pinned")));
    }

    #[test]
    fn workspace_package_rung_runs_ctest_pyramid_and_aggregate_packaging() {
        let mut matrix = lanes_matrix();
        matrix.cells.push(SupportCell {
            kind: CellKind::Workspace,
            lane: Lane::PullRequest,
            plugin_artifact: None,
            up_to: Some(6),
            verify: Some(WorkspaceVerify::Package),
            host: HostSpec {
                os: HostOs::Linux,
                labels: vec!["self-hosted".into(), "linux".into()],
            },
            ..cell("workspace-package-linux")
        });
        matrix.source_checks = vec![SourceCheck {
            name: "Run corpus CTest smoke".into(),
            run: "ctest --test-dir build/corpus --output-on-failure".into(),
        }];
        matrix.validate().unwrap();

        let doc: serde_yaml::Value =
            serde_yaml::from_str(&generate_source(&matrix).unwrap()).unwrap();
        let job = &doc["jobs"]["pr-workspace"];
        let entry = job["strategy"]["matrix"]["include"]
            .as_sequence()
            .unwrap()
            .iter()
            .find(|entry| entry["name"] == "workspace-package-linux")
            .unwrap();
        assert_eq!(entry["verify"], "package");
        assert_eq!(entry["up_to"], 6);
        assert!(entry.get("bundle").is_none());

        let steps = job["steps"].as_sequence().unwrap();
        let step = |name: &str| {
            steps
                .iter()
                .find(|step| {
                    step["name"]
                        .as_str()
                        .is_some_and(|value| value.contains(name))
                })
                .unwrap()
        };
        assert_eq!(
            step("workspace test suite")["if"],
            "${{ matrix.verify != 'build' }}"
        );
        assert_eq!(
            step("workspace verification pyramid")["if"],
            "${{ matrix.verify == 'pyramid' || matrix.verify == 'package' }}"
        );
        assert!(step("workspace verification pyramid")["run"]
            .as_str()
            .unwrap()
            .contains("--workspace"));
        assert!(step("workspace verification pyramid")["run"]
            .as_str()
            .unwrap()
            .contains("--up-to ${{ matrix.up_to }}"));
        assert_eq!(
            step("Package the workspace")["if"],
            "${{ matrix.verify == 'package' }}"
        );
        let package = step("Package the workspace")["run"].as_str().unwrap();
        assert!(package.contains("plugin package --workspace --product"));
        assert!(package.ends_with("--json"));

        let names: Vec<&str> = steps
            .iter()
            .map(|step| step["name"].as_str().unwrap())
            .collect();
        let pyramid = names
            .iter()
            .position(|name| name.contains("workspace verification pyramid"))
            .unwrap();
        let check = names
            .iter()
            .position(|name| *name == "Run corpus CTest smoke")
            .unwrap();
        let package = names
            .iter()
            .position(|name| name.contains("Package the workspace"))
            .unwrap();
        assert!(pyramid < check && check < package);
        assert_eq!(
            steps[check]["if"],
            "${{ matrix.verify == 'pyramid' || matrix.verify == 'package' }}"
        );

        let upload_paths = step("Upload the build logs")["with"]["path"]
            .as_str()
            .unwrap();
        assert!(upload_paths.contains("**/dist/plugins/"));
        assert!(upload_paths.contains("**/dist/tools/"));
        assert!(upload_paths.contains("dist/products/"));
        assert!(!upload_paths.contains(".strata/dist/"));
    }

    #[test]
    fn hosted_bootstrap_cache_and_remote_pull_render_into_source_ci() {
        let mut m = lanes_matrix();
        m.cells[0].require_openusd = Some("cy2026/windows/x86_64/gl".into());
        m.cells[0].require_openusd_version = Some("26.08".into());
        let a = generate_source(&m).unwrap();
        let doc: serde_yaml::Value = serde_yaml::from_str(&a).unwrap();
        let include = &doc["jobs"]["pr"]["strategy"]["matrix"]["include"][0];
        assert_eq!(include["require_openusd"], "cy2026/windows/x86_64/gl");
        assert_eq!(include["require_openusd_version"], "26.08");
        let steps = doc["jobs"]["pr"]["steps"].as_sequence().unwrap();
        let names: Vec<&str> = steps.iter().map(|s| s["name"].as_str().unwrap()).collect();

        // Bootstrap: hosted-gated, version-pinned URL, checksum verification,
        // the matrix's exact-byte pin, and evidence output.
        let bootstrap = steps
            .iter()
            .find(|s| {
                s["name"]
                    .as_str()
                    .unwrap()
                    .starts_with("Bootstrap ost 0.9.0")
            })
            .expect("bootstrap step");
        assert_eq!(bootstrap["if"], "${{ matrix.hosted }}");
        let run = bootstrap["run"].as_str().unwrap();
        assert!(
            run.contains("https://github.com/animu-sphere/open-strata/releases/download/v0.9.0")
        );
        assert!(run.contains("ost-cli-${triple}.${ext}"));
        assert!(run.contains(&"ee".repeat(32)), "matrix sha256 pin rendered");
        assert!(run.contains(".ost-ci/bootstrap.json"));
        assert!(run.contains("bin=\"$bin_dir/$(basename \"$bin\")\""));
        assert!(run.contains("cygpath -w \"$bin_dir\""));
        assert!(run.contains("echo \"$exported_path\" >> \"$GITHUB_PATH\""));
        assert!(run.contains("\"executable\":\"%s\""));
        assert!(run.contains("\"exported_path\":\"%s\""));

        // The next step asks native PowerShell process creation to find and
        // launch ost.exe. Quoted conversion/export variables preserve paths
        // containing spaces.
        let check = steps
            .iter()
            .find(|s| s["name"].as_str().unwrap().contains("record its version"))
            .expect("version step");
        let run = check["run"].as_str().unwrap();
        assert!(run.contains("ost 0.9.0"));
        assert!(run.contains("powershell -NoProfile -Command \"& ost.exe --version\""));

        // Cache: digest-keyed, hosted-gated, disableable, never branch/run ids.
        let cache = steps
            .iter()
            .find(|s| s["name"].as_str().unwrap().contains("registry cache"))
            .expect("cache step");
        assert!(cache["uses"]
            .as_str()
            .unwrap()
            .starts_with("actions/cache/restore@"));
        assert_eq!(cache["id"], "runtime-cache-restore");
        let key = cache["with"]["key"].as_str().unwrap();
        assert!(key.contains("0.9.0"));
        assert!(key.contains("${{ matrix.runtime_artifact }}"));
        assert!(
            !key.contains("github.ref"),
            "cache identity is never a branch"
        );
        assert!(!key.contains("run_id"), "cache identity is never a run id");
        assert!(cache["if"]
            .as_str()
            .unwrap()
            .contains("vars.OST_CI_DISABLE_CACHE != 'true'"));

        // Remote pull: gated on the cell's remote reference, digest-pinned,
        // kind-checked, evidence-teed; cache hit skips it via verify.
        let pull = steps
            .iter()
            .find(|s| s["name"].as_str().unwrap().contains("remote reference"))
            .expect("pull step");
        assert_eq!(pull["if"], "${{ matrix.runtime_remote != '' }}");
        let run = pull["run"].as_str().unwrap();
        assert!(run.contains("--expect-artifact"));
        assert!(run.contains("--require-kind runtime"));
        assert!(run.contains("--require-openusd"));
        assert!(run.contains("--require-openusd-version"));
        assert!(run.contains(".ost-ci/runtime-pull.json"));

        // The cache-hit short-circuit must ask exactly what the gate asks. A
        // weaker predicate here lets a cached evidence-less record skip the
        // pull that would deliver its evidence, and the lane can never
        // recover on its own.
        assert!(
            run.contains("ost artifact verify \"${{ matrix.runtime_artifact }}\" ${{ matrix.evidence_flags }}"),
            "cache short-circuit must carry the gate's evidence flags: {run}"
        );
        assert!(
            run.contains("\"$@\" --json > .ost-ci/runtime-cache-verify.json"),
            "cache short-circuit must carry the OpenUSD identity requirements: {run}"
        );
        assert!(run.contains("set -- \"$@\" --require-openusd"));
        assert!(!run.contains("openusd_args"));
        let gate = steps
            .iter()
            .find(|s| {
                s["name"]
                    .as_str()
                    .unwrap()
                    .contains("Verify and materialize")
            })
            .expect("gate step")["run"]
            .as_str()
            .unwrap();
        assert!(gate.contains("${{ matrix.evidence_flags }}"));
        assert!(gate.contains("--require-openusd"));
        assert!(gate.contains("--require-openusd-version"));
        assert!(gate.contains("\"$@\""));
        assert!(!a.contains("openusd_args"));

        // Save is a separate post-gate action: no failed or partial pull can
        // populate the digest key. Recovery-only partial blobs are removed
        // immediately before the save action.
        let cleanup_index = steps
            .iter()
            .position(|step| {
                step["name"]
                    .as_str()
                    .is_some_and(|name| name.contains("Remove resumable transfer state"))
            })
            .expect("partial cleanup step");
        let save_index = steps
            .iter()
            .position(|step| {
                step["name"]
                    .as_str()
                    .is_some_and(|name| name.contains("Save the verified artifact registry"))
            })
            .expect("cache save step");
        let gate_index = steps
            .iter()
            .position(|step| {
                step["name"]
                    .as_str()
                    .is_some_and(|name| name.contains("Verify and materialize"))
            })
            .unwrap();
        assert!(gate_index < cleanup_index && cleanup_index < save_index);
        assert_eq!(
            steps[cleanup_index]["run"],
            "rm -rf .ost-ci-home/artifacts/.partial-blobs"
        );
        assert!(steps[save_index]["uses"]
            .as_str()
            .unwrap()
            .starts_with("actions/cache/save@"));
        assert_eq!(steps[save_index]["with"]["key"], cache["with"]["key"]);
        assert!(steps[save_index]["if"]
            .as_str()
            .unwrap()
            .contains("steps.runtime-cache-restore.outputs.cache-hit != 'true'"));

        // The include entry carries the pinned remote uri; the self-hosted
        // mainline path stays possible (empty remote renders as "").
        let entries = doc["jobs"]["pr"]["strategy"]["matrix"]["include"]
            .as_sequence()
            .unwrap();
        assert!(entries[0]["runtime_remote"]
            .as_str()
            .unwrap()
            .starts_with("oci://ghcr.io/owner/openstrata-runtime@sha256:"));

        // Hosted cells get a workspace-local OST_HOME; the expression falls
        // back to '' (treated as unset) for self-hosted cells.
        let env = &doc["jobs"]["pr"]["env"];
        assert!(env["OST_HOME"].as_str().unwrap().contains("matrix.hosted"));

        // Evidence travels with the report upload.
        let upload = steps.last().unwrap();
        assert!(upload["with"]["path"]
            .as_str()
            .unwrap()
            .contains(".ost-ci/"));

        // Still no secrets, still never publishes.
        assert!(!a.contains("secrets."), "source CI uses no secrets");
        assert!(!a.contains("plugin publish"), "source CI never publishes");
        assert!(names.iter().any(|n| n.contains("Validate the CI manifest")));
    }

    #[test]
    fn source_checks_render_as_steps_after_the_pyramid() {
        let mut m = lanes_matrix();
        m.source_checks = vec![
            SourceCheck {
                name: "Run corpus CTest smoke".into(),
                run: "set -euo pipefail\nctest --test-dir build/corpus --output-on-failure".into(),
            },
            SourceCheck {
                name: "- Assert schema round-trips".into(),
                run: "python tools/check_corpus.py".into(),
            },
        ];
        let a = generate_source(&m).unwrap();
        assert_eq!(a, generate_source(&m).unwrap(), "deterministic");

        let doc: serde_yaml::Value = serde_yaml::from_str(&a).unwrap();
        let steps = doc["jobs"]["pr"]["steps"].as_sequence().unwrap();
        let names: Vec<&str> = steps.iter().map(|s| s["name"].as_str().unwrap()).collect();

        // Both checks render, in declared order.
        let smoke = names
            .iter()
            .position(|n| *n == "Run corpus CTest smoke")
            .expect("corpus check present");
        let schema = names
            .iter()
            .position(|n| *n == "- Assert schema round-trips")
            .expect("schema check present");
        assert!(smoke < schema, "checks keep declared order");

        // Placed after the verification pyramid and before packaging — the
        // built plugin is present, the package step still runs last.
        let pyramid = names
            .iter()
            .position(|n| n.contains("verification pyramid"))
            .unwrap();
        let package = names
            .iter()
            .position(|n| n.contains("Package the plugin"))
            .unwrap();
        assert!(
            pyramid < smoke && schema < package,
            "checks sit post-build, pre-package"
        );

        // The multi-line run is preserved verbatim as a block scalar.
        let step = &steps[smoke];
        assert_eq!(step["shell"], "bash");
        let run = step["run"].as_str().unwrap();
        assert!(run.contains("set -euo pipefail"));
        assert!(run.contains("ctest --test-dir build/corpus"));

        // Still fork-PR safe.
        assert!(!a.contains("secrets."), "source CI uses no secrets");
        assert!(!a.contains("plugin publish"), "source CI never publishes");

        // No checks -> no extra steps (the baseline lanes matrix).
        let plain = generate_source(&lanes_matrix()).unwrap();
        let pdoc: serde_yaml::Value = serde_yaml::from_str(&plain).unwrap();
        let pnames: Vec<&str> = pdoc["jobs"]["pr"]["steps"]
            .as_sequence()
            .unwrap()
            .iter()
            .map(|s| s["name"].as_str().unwrap())
            .collect();
        assert!(!pnames.iter().any(|n| n.contains("corpus")));
    }

    #[test]
    fn runtime_validation_renders_between_materialize_and_build() {
        // The runnable-runtime check is a modeled pre-build prerequisite: it
        // always renders, after materialization and before the build, so a
        // runtime whose tools lost their execute bits fails in CI rather than
        // silently inside usdGenSchema (v0.12.0 P0).
        let a = generate_source(&lanes_matrix()).unwrap();
        let doc: serde_yaml::Value = serde_yaml::from_str(&a).unwrap();
        let steps = doc["jobs"]["pr"]["steps"].as_sequence().unwrap();
        let names: Vec<&str> = steps.iter().map(|s| s["name"].as_str().unwrap()).collect();

        let materialize = names
            .iter()
            .position(|n| n.contains("materialize the pinned runtime"))
            .expect("materialize step");
        let validate = names
            .iter()
            .position(|n| n.contains("Validate the materialized runtime"))
            .expect("runtime validate step");
        let build = names
            .iter()
            .position(|n| n.contains("Build the plugin"))
            .expect("build step");
        assert!(
            materialize < validate && validate < build,
            "runtime validate sits between materialize and build: {names:?}"
        );
        let run = steps[validate]["run"].as_str().unwrap();
        assert!(run.contains("ost runtime validate"));
        assert!(
            run.contains(".ost-ci/runtime-validate.json"),
            "evidence teed"
        );

        // No host_python declared -> no setup-python step at all.
        assert!(
            !names.iter().any(|n| n.contains("Set up host Python")),
            "setup-python only renders when a cell declares host_python: {names:?}"
        );
    }

    #[test]
    fn host_python_renders_setup_python_before_build() {
        let mut m = lanes_matrix();
        m.cells[0].host_python = Some("3.13".into());
        let a = generate_source(&m).unwrap();
        assert_eq!(a, generate_source(&m).unwrap(), "deterministic");
        let doc: serde_yaml::Value = serde_yaml::from_str(&a).unwrap();
        let steps = doc["jobs"]["pr"]["steps"].as_sequence().unwrap();
        let names: Vec<&str> = steps.iter().map(|s| s["name"].as_str().unwrap()).collect();

        let setup = steps
            .iter()
            .position(|s| s["name"].as_str().unwrap().contains("Set up host Python"))
            .expect("setup-python step");
        let build = names
            .iter()
            .position(|n| n.contains("Build the plugin"))
            .unwrap();
        assert!(setup < build, "python setup precedes the build: {names:?}");

        // And precedes runtime validation, whose graphics probes run OpenUSD's
        // own Python tools: a cell that declares an ABI must not have the
        // runtime checked against the runner's accidental default (report 36
        // §9).
        let validate = names
            .iter()
            .position(|n| n.contains("Validate the materialized runtime"))
            .unwrap();
        assert!(
            setup < validate,
            "python setup precedes runtime validation: {names:?}"
        );

        // Pinned action (SEC-004), gated on hosted + a declared ABI, exact ABI.
        let step = &steps[setup];
        assert!(step["uses"]
            .as_str()
            .unwrap()
            .starts_with("actions/setup-python@"));
        // The raw YAML pins a full SHA with a `# vN` comment (SEC-004); YAML
        // strips the comment on parse, so assert it on the rendered text.
        assert!(
            a.contains("actions/setup-python@ece7cb06caefa5fff74198d8649806c4678c61a1 # v6.3.0"),
            "setup-python is SHA-pinned with a version comment"
        );
        assert_eq!(
            step["if"],
            "${{ matrix.hosted && matrix.host_python != '' }}"
        );
        assert_eq!(step["with"]["python-version"], "${{ matrix.host_python }}");

        // The declared ABI travels in the include entry, and the resolved
        // Python source is recorded as CI evidence.
        let entries = doc["jobs"]["pr"]["strategy"]["matrix"]["include"]
            .as_sequence()
            .unwrap();
        assert_eq!(entries[0]["host_python"], "3.13");
        let evidence = steps
            .iter()
            .find(|s| s["name"].as_str().unwrap().contains("Python contract"))
            .expect("python evidence step");
        assert!(evidence["run"]
            .as_str()
            .unwrap()
            .contains(".ost-ci/python-setup.json"));
        assert!(evidence["run"]
            .as_str()
            .unwrap()
            .contains("source=operator-provisioned"));

        // Still fork-PR safe.
        assert!(!a.contains("secrets."), "source CI uses no secrets");
    }

    /// Report 31: the MaterialX/X11 step must come from the matrix, so `ci
    /// generate --force` re-renders it instead of deleting a hand-added one.
    #[test]
    fn host_packages_render_a_provisioning_step_before_the_build() {
        let mut m = lanes_matrix();
        m.cells[0].host_packages = Some(ost_ci_host_packages(&["libx11-dev", "libxt-dev"]));
        let a = generate_source(&m).unwrap();
        assert_eq!(a, generate_source(&m).unwrap(), "deterministic");
        let doc: serde_yaml::Value = serde_yaml::from_str(&a).unwrap();
        let steps = doc["jobs"]["pr"]["steps"].as_sequence().unwrap();
        let names: Vec<&str> = steps.iter().map(|s| s["name"].as_str().unwrap()).collect();

        let install = names
            .iter()
            .position(|n| n.contains("host packages"))
            .expect("host-packages step");
        let build = names
            .iter()
            .position(|n| n.contains("Build the plugin"))
            .unwrap();
        assert!(
            install < build,
            "provisioning precedes the build: {names:?}"
        );

        // Per-cell gated, so a matrix where one cell needs X11 leaves the rest
        // untouched; and dispatch happens on the runner, not at generation.
        let step = &steps[install];
        assert_eq!(
            step["if"],
            "${{ matrix.host_packages_apt != '' || matrix.host_packages_brew != '' }}"
        );
        let run = step["run"].as_str().unwrap();
        assert!(run.contains("apt-get install -y --no-install-recommends $packages"));
        assert!(run.contains("brew install $packages"));
        // Windows reaches the fallback arm and fails loudly rather than silently
        // skipping a dependency the configure step needs.
        assert!(run.contains("no installer for $RUNNER_OS"));
        // So does an arm whose own list is empty: the cell declared packages for
        // an installer this runner never reaches.
        assert!(run.contains("nothing under 'apt'"));
        assert!(run.contains("nothing under 'brew'"));
        // The lists cross into the script through `env:`, never by expanding a
        // matrix value inside the shell body.
        assert!(
            !run.contains("${{"),
            "no expression interpolation in run: {run}"
        );
        assert_eq!(
            step["env"]["HOST_PACKAGES_APT"],
            "${{ matrix.host_packages_apt }}"
        );
        assert_eq!(
            step["env"]["HOST_PACKAGES_BREW"],
            "${{ matrix.host_packages_brew }}"
        );

        let entries = doc["jobs"]["pr"]["strategy"]["matrix"]["include"]
            .as_sequence()
            .unwrap();
        assert_eq!(entries[0]["host_packages_apt"], "libx11-dev libxt-dev");
        assert_eq!(entries[0]["host_packages_brew"], "");
        assert!(!a.contains("secrets."), "source CI uses no secrets");
    }

    /// The release-candidate job builds from source too, so it must carry the
    /// keys the provisioning step is gated on. Rendering the step into a job
    /// whose matrix never defines them makes it *look* covered while GitHub
    /// evaluates the gate as empty and skips it on every candidate build.
    #[test]
    fn release_candidates_carry_the_host_packages_gate_keys() {
        let mut m = release_matrix();
        m.cells[0].host_packages = Some(ost_ci_host_packages(&["libx11-dev", "libxt-dev"]));
        let a = generate_release(&m).unwrap();
        let doc: serde_yaml::Value = serde_yaml::from_str(&a).unwrap();

        let entry = &doc["jobs"]["candidates"]["strategy"]["matrix"]["include"][0];
        assert_eq!(entry["host_packages_apt"], "libx11-dev libxt-dev");
        assert_eq!(entry["host_packages_brew"], "");

        let steps = doc["jobs"]["candidates"]["steps"].as_sequence().unwrap();
        let names: Vec<&str> = steps.iter().map(|s| s["name"].as_str().unwrap()).collect();
        let install = names
            .iter()
            .position(|n| n.contains("host packages"))
            .expect("host-packages step");
        let build = names
            .iter()
            .position(|n| n.contains("Build the release candidate"))
            .unwrap();
        assert!(
            install < build,
            "provisioning precedes the build: {names:?}"
        );
    }

    /// A matrix declaring no host packages renders no provisioning step. The
    /// include keys stay present and empty (as `host_python` does), so every
    /// entry in a job's matrix has the same shape.
    #[test]
    fn no_host_packages_renders_no_step() {
        let a = generate_source(&lanes_matrix()).unwrap();
        assert!(!a.contains("Install the host packages"));
        assert!(a.contains("host_packages_apt: \"\""));
    }

    fn ost_ci_host_packages(apt: &[&str]) -> crate::matrix::HostPackages {
        crate::matrix::HostPackages {
            apt: apt.iter().map(|s| s.to_string()).collect(),
            brew: Vec::new(),
        }
    }

    #[test]
    fn matrix_without_bootstrap_renders_no_hosted_bootstrap_steps() {
        // A self-hosted-only source matrix keeps the operator-managed flow:
        // no bootstrap, no cache, no OST_HOME override.
        let mut m = lanes_matrix();
        m.bootstrap = None;
        m.cells[0].runner = None;
        m.cells[0].runtime_remote = None;
        m.cells[0].host = HostSpec {
            os: HostOs::Linux,
            labels: vec!["self-hosted".into(), "linux".into()],
        };
        let a = generate_source(&m).unwrap();
        let doc: serde_yaml::Value = serde_yaml::from_str(&a).unwrap();
        let steps = doc["jobs"]["pr"]["steps"].as_sequence().unwrap();
        let names: Vec<&str> = steps.iter().map(|s| s["name"].as_str().unwrap()).collect();
        assert!(!names.iter().any(|n| n.starts_with("Bootstrap ost")));
        assert!(!names.iter().any(|n| n.contains("registry cache")));
        assert!(doc["jobs"]["pr"]["env"].get("OST_HOME").is_none());
        // The pull step still renders (gated per cell) but this cell's remote
        // is empty, so it would be skipped at run time.
        assert_eq!(
            doc["jobs"]["pr"]["strategy"]["matrix"]["include"][0]["runtime_remote"],
            ""
        );
    }

    #[test]
    fn main_lane_renders_a_push_gated_job() {
        let mut m = lanes_matrix();
        m.cells[0].lane = Lane::Main;
        let a = generate_source(&m).unwrap();
        let doc: serde_yaml::Value = serde_yaml::from_str(&a).unwrap();
        assert!(doc["on"]
            .as_mapping()
            .unwrap()
            .contains_key(serde_yaml::Value::from("push")));
        assert_eq!(doc["jobs"]["mainline"]["if"], "github.event_name == 'push'");
        assert!(doc["jobs"].get("pr").is_none());
    }

    #[test]
    fn support_lanes_are_event_filtered() {
        let mut m = matrix();
        m.cells[1].lane = Lane::WorkflowDispatch;
        let a = generate_support(&m).unwrap();
        let doc: serde_yaml::Value = serde_yaml::from_str(&a).unwrap();

        assert!(doc["on"]
            .as_mapping()
            .unwrap()
            .contains_key(serde_yaml::Value::from("schedule")));
        assert!(doc["on"]
            .as_mapping()
            .unwrap()
            .contains_key(serde_yaml::Value::from("workflow_dispatch")));
        assert_eq!(
            doc["jobs"]["scheduled"]["if"],
            "github.event_name == 'schedule'"
        );
        assert_eq!(
            doc["jobs"]["dispatch"]["if"],
            "github.event_name == 'workflow_dispatch'"
        );

        let scheduled = doc["jobs"]["scheduled"]["strategy"]["matrix"]["include"]
            .as_sequence()
            .unwrap();
        let dispatch = doc["jobs"]["dispatch"]["strategy"]["matrix"]["include"]
            .as_sequence()
            .unwrap();
        assert_eq!(scheduled.len(), 1);
        assert_eq!(scheduled[0]["name"], "linux-usd-toy");
        assert_eq!(dispatch.len(), 1);
        assert_eq!(dispatch[0]["name"], "windows-usd-toy");
    }

    #[test]
    fn generated_jobs_enforce_effective_trust_and_artifact_evidence() {
        let mut source = lanes_matrix();
        source.trust = TrustRequirements {
            policy: Some("policies/artifacts.toml".into()),
            pr_min_trust: TrustLevel::Attested,
            main_min_trust: TrustLevel::Verified,
            release_min_trust: TrustLevel::Trusted,
        };
        source.cells[0].trust = TrustLevel::Unsigned;
        let yaml = generate_source(&source).unwrap();
        let doc: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        let include = &doc["jobs"]["pr"]["strategy"]["matrix"]["include"][0];
        assert_eq!(include["target_trust"], "unsigned");
        assert_eq!(include["minimum_trust"], "attested");
        assert_eq!(
            doc["jobs"]["pr"]["env"]["OST_CI_MINIMUM_TRUST"],
            "${{ matrix.minimum_trust }}"
        );
        let verify = doc["jobs"]["pr"]["steps"]
            .as_sequence()
            .unwrap()
            .iter()
            .find(|step| step["name"] == "Verify and materialize the pinned runtime SDK")
            .unwrap()["run"]
            .as_str()
            .unwrap();
        for required in [
            "--minimum-trust ${{ matrix.minimum_trust }}",
            "${{ matrix.evidence_flags }}",
            "--policy policies/artifacts.toml",
        ] {
            assert!(verify.contains(required), "missing {required}: {verify}");
        }
        // The demand itself is a matrix column, so a cell can carry its own
        // level; the default is still both sidecars.
        assert_eq!(include["require_evidence"], "all");
        assert_eq!(
            include["evidence_flags"],
            "--require-sbom --require-provenance"
        );
        assert!(!yaml.contains("artifact push"));
        assert!(!yaml.contains("plugin publish"));

        let mut support = matrix();
        support.trust.policy = Some("policies/artifacts.toml".into());
        support.cells[0].trust = TrustLevel::Verified;
        support.cells[0].require_openusd = Some("cy2026/linux/x86_64/gl".into());
        support.cells[0].require_openusd_version = Some("26.08".into());
        let yaml = generate_support(&support).unwrap();
        let doc: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        let include = &doc["jobs"]["scheduled"]["strategy"]["matrix"]["include"][0];
        assert_eq!(include["minimum_trust"], "verified");
        assert_eq!(
            include["openusd_flags"],
            "--require-openusd cy2026/linux/x86_64/gl --require-openusd-version 26.08"
        );
        let verify_step = doc["jobs"]["scheduled"]["steps"]
            .as_sequence()
            .unwrap()
            .iter()
            .find(|step| step["name"] == "Verify artifact integrity")
            .unwrap();
        assert!(
            verify_step.get("shell").is_none(),
            "support verification must keep the runner's native shell"
        );
        let verify = verify_step["run"].as_str().unwrap();
        assert_eq!(verify.matches("${{ matrix.evidence_flags }}").count(), 2);
        assert!(verify.contains("${{ matrix.openusd_flags }}"));
        assert_eq!(
            doc["jobs"]["scheduled"]["strategy"]["matrix"]["include"][0]["evidence_flags"],
            "--require-sbom --require-provenance"
        );
        assert!(doc["jobs"]["scheduled"]["steps"]
            .as_sequence()
            .unwrap()
            .iter()
            .any(|step| step["name"] == "Check out the repository trust policy"));
    }

    #[test]
    fn require_evidence_is_declarable_globally_and_per_cell() {
        // A repo whose pins predate evidence must be able to render a gate it
        // can actually satisfy while it republishes, rather than adopting a
        // release that reds out every lane with no repo-side cause.
        let mut matrix = matrix();
        matrix.require_evidence = RequireEvidence::None;
        let doc: serde_yaml::Value =
            serde_yaml::from_str(&generate_support(&matrix).unwrap()).unwrap();
        let include = &doc["jobs"]["scheduled"]["strategy"]["matrix"]["include"][0];
        assert_eq!(include["require_evidence"], "none");
        assert_eq!(include["evidence_flags"], "");

        // The gate line is unchanged — only what the column expands to moves,
        // so trust and integrity checks still run either way.
        let verify = doc["jobs"]["scheduled"]["steps"]
            .as_sequence()
            .unwrap()
            .iter()
            .find(|step| step["name"] == "Verify artifact integrity")
            .unwrap()["run"]
            .as_str()
            .unwrap();
        assert!(verify.contains("--minimum-trust ${{ matrix.minimum_trust }}"));
        assert!(verify.contains("${{ matrix.evidence_flags }}"));

        // A cell overrides the document default in either direction.
        let mut mixed = matrix.clone();
        mixed.cells[0].require_evidence = Some(RequireEvidence::Sbom);
        let doc: serde_yaml::Value =
            serde_yaml::from_str(&generate_support(&mixed).unwrap()).unwrap();
        let include = &doc["jobs"]["scheduled"]["strategy"]["matrix"]["include"][0];
        assert_eq!(include["require_evidence"], "sbom");
        assert_eq!(include["evidence_flags"], "--require-sbom");
        assert_eq!(
            mixed.require_evidence(&mixed.cells[0]),
            RequireEvidence::Sbom
        );
        // Uniformity is about the resolved level across all cells: an override
        // on one cell of many makes the document non-uniform.
        assert_eq!(
            matrix.uniform_require_evidence(),
            Some(RequireEvidence::None)
        );
        if mixed.cells.len() > 1 {
            assert_eq!(mixed.uniform_require_evidence(), None);
        }
    }

    #[test]
    fn trusted_release_separates_candidate_and_publisher_permissions() {
        let matrix = release_matrix();
        let yaml = generate_release(&matrix).expect("release workflow");
        assert_eq!(yaml, generate_release(&matrix).unwrap(), "deterministic");
        let doc: serde_yaml::Value = serde_yaml::from_str(&yaml).expect("valid YAML");

        assert_eq!(doc["permissions"]["contents"], "read");
        assert_eq!(doc["jobs"]["candidates"]["needs"], "validate-release-ref");
        assert!(doc["jobs"]["candidates"].get("permissions").is_none());
        let candidate_text = serde_yaml::to_string(&doc["jobs"]["candidates"]).unwrap();
        for gate in [
            "trusted release requires an exact checksum pin",
            "--expect-version 1.2.3",
            "Repackage and prove reproducibility",
            "--from-package",
            "--require-sbom",
            "--require-provenance",
            "--minimum-trust trusted",
            "Release corpus smoke",
        ] {
            assert!(
                candidate_text.contains(gate),
                "missing {gate}:\n{candidate_text}"
            );
        }
        assert!(!candidate_text.contains("secrets."));
        assert!(!candidate_text.contains("artifact push"));
        assert!(candidate_text.contains("\"$@\""));
        assert!(!candidate_text.contains("openusd_args"));

        let publisher = &doc["jobs"]["publish"];
        assert_eq!(publisher["needs"], "candidates");
        assert_eq!(publisher["environment"], "release");
        assert_eq!(publisher["permissions"]["contents"], "read");
        assert_eq!(publisher["permissions"]["id-token"], "write");
        assert_eq!(publisher["permissions"]["packages"], "write");
        let publisher_text = serde_yaml::to_string(publisher).unwrap();
        assert!(publisher_text.contains("secrets.GITHUB_TOKEN"));
        assert!(publisher_text.contains("artifact push"));
        assert!(publisher_text.contains("oci://ghcr.io/owner/plugin:1.2.3-$cell"));
        assert!(publisher_text.contains("actions/download-artifact@"));
        // The registry credential is step-scoped, never job-wide.
        assert!(publisher["env"]["OST_REGISTRY_PASSWORD"].is_null());
        let publish_step = publisher["steps"]
            .as_sequence()
            .unwrap()
            .iter()
            .find(|step| step["name"] == "Re-verify and publish candidates")
            .expect("publish step");
        assert!(publish_step["env"]["OST_REGISTRY_PASSWORD"]
            .as_str()
            .unwrap()
            .contains("secrets.GITHUB_TOKEN"));

        let workflows = generate_github(&matrix);
        assert_eq!(workflows.last().unwrap().path, RELEASE_WORKFLOW_PATH);
    }

    #[test]
    fn draft_release_renders_candidates_without_a_publisher_or_secrets() {
        let mut matrix = release_matrix();
        matrix.release.as_mut().unwrap().mode = ReleaseMode::Draft;
        matrix.validate().unwrap();

        let yaml = generate_release(&matrix).expect("release workflow");
        let doc: serde_yaml::Value = serde_yaml::from_str(&yaml).expect("valid YAML");
        assert!(doc["jobs"]["candidates"].is_mapping());
        assert!(doc["jobs"]["publish"].is_null());
        assert!(!yaml.contains("secrets."));
        assert!(!yaml.contains("artifact push"));
        assert!(!yaml.contains("id-token"));
    }

    #[cfg(unix)]
    #[test]
    fn generated_optional_openusd_source_fetch_runs_with_empty_and_populated_selectors() {
        // Execute the actual generated Bash step, not a hand-written copy of
        // its flag construction. Hosted macOS runs this under /bin/bash 3.2.
        let fragment = runtime_fetch_steps(None);
        let document: serde_yaml::Value =
            serde_yaml::from_str(&format!("steps:\n{fragment}")).unwrap();
        let template = document["steps"][0]["run"].as_str().unwrap();
        for (selectors, cache_hit) in [(false, false), (false, true), (true, false), (true, true)] {
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "ost-ci-openusd-bash-{}-{nonce}",
                std::process::id()
            ));
            std::fs::create_dir_all(&root).unwrap();
            let calls = root.join("calls.txt");
            let mut run = template.to_string();
            for (key, value) in [
                (
                    "${{ matrix.require_openusd }}",
                    if selectors {
                        "cy2026/linux/x86_64/gl"
                    } else {
                        ""
                    },
                ),
                (
                    "${{ matrix.require_openusd_version }}",
                    if selectors { "26.08" } else { "" },
                ),
                ("${{ matrix.runtime_artifact }}", "sha256:fixture"),
                ("${{ matrix.runtime_remote }}", "file://fixture"),
                ("${{ matrix.evidence_flags }}", ""),
                ("${{ matrix.hosted }}", "false"),
            ] {
                run = run.replace(key, value);
            }
            assert!(!run.contains("${{"), "unsubstituted expression: {run}");
            let script = [
                r#"ost() {
  printf '%s\n' "$*" >> "$OST_CALL_LOG"
  if [ "$1" = artifact ] && [ "$2" = show ]; then
    return "$OST_SHOW_STATUS"
  fi
  printf '{}\n'
}"#,
                &run,
            ]
            .join("\n");
            let output = std::process::Command::new("/bin/bash")
                .arg("-c")
                .arg(script)
                .current_dir(&root)
                .env("OST_CALL_LOG", &calls)
                .env("OST_SHOW_STATUS", if cache_hit { "0" } else { "1" })
                .env_remove("OST_HOME")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "selectors={selectors} cache_hit={cache_hit}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let calls = std::fs::read_to_string(calls).unwrap();
            let action = if cache_hit {
                "artifact verify"
            } else {
                "artifact pull"
            };
            let line = calls.lines().find(|line| line.starts_with(action)).unwrap();
            assert_eq!(line.contains("--require-openusd "), selectors, "{line}");
            assert_eq!(
                line.contains("--require-openusd-version "),
                selectors,
                "{line}"
            );
            if cache_hit {
                assert!(!calls.contains("artifact pull"));
            }
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn generated_optional_openusd_release_gate_runs_with_empty_and_populated_selectors() {
        let release: serde_yaml::Value =
            serde_yaml::from_str(&generate_release(&release_matrix()).unwrap()).unwrap();
        let steps = release["jobs"]["candidates"]["steps"]
            .as_sequence()
            .unwrap();
        let template = steps
            .iter()
            .find(|step| step["name"] == "Verify and materialize the pinned runtime SDK")
            .unwrap()["run"]
            .as_str()
            .unwrap();
        for selectors in [false, true] {
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "ost-ci-release-bash-{}-{nonce}",
                std::process::id()
            ));
            std::fs::create_dir_all(&root).unwrap();
            let calls = root.join("calls.txt");
            let mut run = template.to_string();
            for (key, value) in [
                (
                    "${{ matrix.require_openusd }}",
                    if selectors {
                        "cy2026/linux/x86_64/gl"
                    } else {
                        ""
                    },
                ),
                (
                    "${{ matrix.require_openusd_version }}",
                    if selectors { "26.08" } else { "" },
                ),
                ("${{ matrix.runtime_artifact }}", "sha256:fixture"),
                ("${{ matrix.minimum_trust }}", "trusted"),
                ("${{ matrix.evidence_flags }}", ""),
                ("${{ matrix.platform }}", "cy2026"),
                ("${{ matrix.profile }}", "usd"),
            ] {
                run = run.replace(key, value);
            }
            assert!(!run.contains("${{"), "unsubstituted expression: {run}");
            let script = [
                r#"ost() {
  printf '%s\n' "$*" >> "$OST_CALL_LOG"
  printf '{}\n'
}"#,
                &run,
            ]
            .join("\n");
            let output = std::process::Command::new("/bin/bash")
                .arg("-c")
                .arg(script)
                .current_dir(&root)
                .env("OST_CALL_LOG", &calls)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "selectors={selectors}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let calls = std::fs::read_to_string(calls).unwrap();
            let verify = calls
                .lines()
                .find(|line| line.starts_with("artifact verify"))
                .unwrap();
            assert_eq!(verify.contains("--require-openusd "), selectors, "{verify}");
            assert_eq!(
                verify.contains("--require-openusd-version "),
                selectors,
                "{verify}"
            );
            assert!(calls.contains("runtime pull"));
            std::fs::remove_dir_all(root).unwrap();
        }
    }
}
