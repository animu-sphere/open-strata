// SPDX-License-Identifier: Apache-2.0
//! The local content-addressed artifact store + registry index (Phase 6 MVP).
//!
//! Layout under `~/.ost/artifacts/` (§10.4):
//!
//! ```text
//! artifacts/
//!   index.json                    # {schema, artifacts:[ArtifactRecord]} sorted by digest
//!   .partial-blobs/<hex>.part     # unindexed resumable OCI layers; scavenged after 7 days
//!   .partial-blobs/<hex>.lock     # persistent kernel-lock anchor for concurrent pulls
//!   objects/sha256/<hex>/         # one directory per artifact, keyed by digest
//!     record.json                 # the registry's identity record
//!     manifest.json               # the producer manifest, byte-for-byte
//!     <name>-<version>-<target>.tar.zst
//!     sbom.spdx.json              # optional SPDX evidence sidecar
//!     provenance.intoto.jsonl     # optional SLSA/in-toto evidence sidecar
//!     SHA256SUMS
//! ```
//!
//! The digest is the identity: importing the same bytes twice is a no-op, and
//! every read path (`export`, `verify`, `RuntimeSource::Artifact`) addresses an
//! artifact by digest, never by mutable name. The index is a convenience for
//! `list`/prefix resolution and can always be rebuilt from the object dirs.

use std::fs::File;
use std::time::{SystemTime, UNIX_EPOCH};

use camino::{Utf8Path, Utf8PathBuf};
use serde::{Deserialize, Serialize};

use ost_core::paths::Store;
use ost_core::{digest, fs::write_atomic, Category, Error, Result};

use crate::evidence::{
    record_evidence, verify_provenance, verify_sbom, EvidenceDigest, PROVENANCE_FILE, SBOM_FILE,
};
use crate::record::{
    manifest_debug_archive, manifest_files, ArtifactRecord, ArtifactSource, DebugArchive,
    MANIFEST_FILE, RECORD_FILE, RECORD_SCHEMA,
};

/// Filename of the registry index at the store root.
pub const INDEX_FILE: &str = "index.json";

/// The registry index: every known artifact record, sorted by digest so the
/// serialized index is deterministic.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Index {
    pub schema: u32,
    pub artifacts: Vec<ArtifactRecord>,
}

/// Outcome of an import: the record, whether the bytes were already stored, and
/// what happened to every evidence sidecar the caller supplied.
///
/// Evidence is never dropped silently: each sidecar the caller offered appears
/// in exactly one of `evidence_attached` or `evidence_skipped`, and a sidecar
/// that cannot be honoured is a coded error rather than an omission.
#[derive(Debug, Clone)]
pub struct ImportOutcome {
    pub record: ArtifactRecord,
    pub already_present: bool,
    /// Sidecars this import bound to the record (newly stored or newly
    /// referenced), by file name.
    pub evidence_attached: Vec<String>,
    /// Sidecars the caller supplied that were already stored, byte-identical,
    /// and already referenced by the record — the import changed nothing.
    pub evidence_skipped: Vec<String>,
}

/// Integrity verification result for one stored artifact.
#[derive(Debug, Clone, Serialize)]
pub struct VerifyReport {
    pub digest: String,
    /// The recomputed archive digest matches the record.
    pub archive_digest_ok: bool,
    /// Files whose archived bytes hash to the producer manifest's value.
    pub files_matched: u64,
    /// Files present in both but hashing differently (path list).
    pub files_mismatched: Vec<String>,
    /// Files the manifest lists but the archive lacks.
    pub files_missing: Vec<String>,
    /// Files the archive carries but the manifest does not list.
    pub files_extra: Vec<String>,
}

impl VerifyReport {
    pub fn passed(&self) -> bool {
        self.archive_digest_ok
            && self.files_mismatched.is_empty()
            && self.files_missing.is_empty()
            && self.files_extra.is_empty()
    }
}

/// Handle on the local artifact store.
pub struct ArtifactStore {
    root: Utf8PathBuf,
}

impl ArtifactStore {
    /// The store under the user store root (`$OST_HOME`-aware).
    pub fn discover() -> ArtifactStore {
        ArtifactStore {
            root: Store::discover().artifacts(),
        }
    }

    /// A store rooted at an explicit path (tests, CI handoff dirs).
    pub fn at(root: Utf8PathBuf) -> ArtifactStore {
        ArtifactStore { root }
    }

    pub fn root(&self) -> &Utf8Path {
        &self.root
    }

    /// Object directory for a digest (bare hex).
    pub fn object_dir(&self, digest_hex: &str) -> Utf8PathBuf {
        self.root.join("objects").join("sha256").join(digest_hex)
    }

    /// Absolute path of a stored artifact's archive.
    pub fn archive_path(&self, record: &ArtifactRecord) -> Utf8PathBuf {
        self.object_dir(record.digest_hex()).join(&record.archive)
    }

    /// The stored producer manifest for a record, parsed.
    pub fn producer_manifest(&self, record: &ArtifactRecord) -> Result<serde_json::Value> {
        let path = self.object_dir(record.digest_hex()).join(MANIFEST_FILE);
        let bytes =
            std::fs::read(path.as_std_path()).map_err(|e| Error::io(path.to_string(), e))?;
        serde_json::from_slice(&bytes)
            .map_err(|e| Error::parse(path.to_string(), anyhow::Error::new(e)))
    }

    /// Evidence descriptors recorded with an artifact, in SBOM/provenance
    /// order. Old records with no evidence remain valid.
    pub fn evidence(
        &self,
        record: &ArtifactRecord,
    ) -> Result<(Option<EvidenceDigest>, Option<EvidenceDigest>)> {
        Ok((
            record_evidence(
                record.sbom.as_deref(),
                record.sbom_digest.as_deref(),
                record.sbom_size,
                "SBOM",
                SBOM_FILE,
            )?,
            record_evidence(
                record.provenance.as_deref(),
                record.provenance_digest.as_deref(),
                record.provenance_size,
                "provenance",
                PROVENANCE_FILE,
            )?,
        ))
    }

    /// Import the producer output at `path` (a dist directory containing
    /// `manifest.json`, or the `manifest.json` itself) into the store.
    ///
    /// The archive is re-hashed on the way in and must match the manifest's
    /// `archive_digest`; a mismatch is a hard validation error, never a warning
    /// — a wrong digest means the bytes are not what the manifest describes.
    pub fn import(&self, path: &Utf8Path, source: ArtifactSource) -> Result<ImportOutcome> {
        let (dist_dir, manifest_path) = locate_manifest(path)?;
        let manifest_bytes = std::fs::read(manifest_path.as_std_path())
            .map_err(|e| Error::io(manifest_path.to_string(), e))?;
        let manifest: serde_json::Value = serde_json::from_slice(&manifest_bytes)
            .map_err(|e| Error::parse(manifest_path.to_string(), anyhow::Error::new(e)))?;

        let created = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let producer = format!("ost {}", env!("CARGO_PKG_VERSION"));
        let mut record =
            ArtifactRecord::from_producer_manifest(&manifest, source, created, &producer)?;
        let debug = manifest_debug_archive(&manifest)?;
        let sbom = evidence_in_dist(&dist_dir, SBOM_FILE)?;
        if let Some(evidence) = &sbom {
            verify_sbom(
                &dist_dir.join(SBOM_FILE),
                &record.digest,
                &record.dependency_identities,
            )?;
            record.sbom = Some(evidence.path.clone());
            record.sbom_digest = Some(evidence.digest.clone());
            record.sbom_size = Some(evidence.size);
        }
        let provenance = evidence_in_dist(&dist_dir, PROVENANCE_FILE)?;
        if let Some(evidence) = &provenance {
            verify_provenance(
                &dist_dir.join(PROVENANCE_FILE),
                &manifest,
                &record.digest,
                None,
            )?;
            record.provenance = Some(evidence.path.clone());
            record.provenance_digest = Some(evidence.digest.clone());
            record.provenance_size = Some(evidence.size);
        }

        // Re-hash the archive: the manifest's digest is a claim, the bytes are
        // the truth. Import refuses to register bytes it cannot vouch for.
        let archive_src = dist_dir.join(&record.archive);
        let mut f = File::open(archive_src.as_std_path())
            .map_err(|e| Error::io(archive_src.to_string(), e))?;
        let (actual, actual_size) =
            digest::sha256_hex_reader(&mut f).map_err(|e| Error::io(archive_src.to_string(), e))?;
        if actual != record.digest {
            return Err(Error::coded(
                "ARTIFACT_DIGEST_MISMATCH",
                Category::Validation,
                format!(
                    "archive '{}' hashes to {actual} but its manifest records {} — \
                     the artifact was modified after packaging",
                    record.archive, record.digest
                ),
            )
            .with_hint("re-run the package step to produce a consistent archive + manifest"));
        }
        if actual_size != record.archive_size {
            return Err(Error::coded(
                "ARTIFACT_DIGEST_MISMATCH",
                Category::Validation,
                format!(
                    "archive '{}' is {actual_size} bytes but its manifest records {}",
                    record.archive, record.archive_size
                ),
            ));
        }

        if let Some(debug) = &debug {
            verify_archive_claim(&dist_dir, debug)?;
        }

        let hex = record.digest_hex().to_string();
        let object_dir = self.object_dir(&hex);
        if object_dir.join(RECORD_FILE).as_std_path().is_file() {
            // Same digest ⇒ same bytes: nothing to copy. Keep the existing
            // record (its provenance reflects the first entry). If this exact
            // producer manifest was imported by a pre-sidecar-aware version,
            // repair the promised debug archive and checksum file in place.
            let mut existing = self.read_record(&object_dir)?;
            let stored_manifest_path = object_dir.join(MANIFEST_FILE);
            let stored_manifest = std::fs::read(stored_manifest_path.as_std_path())
                .map_err(|e| Error::io(stored_manifest_path.to_string(), e))?;

            // The debug sidecar is a claim *of this producer manifest*, so
            // repairing it in place stays gated on the manifests being equal.
            // `manifest_committed` tracks whether the incoming manifest is the
            // one on disk; the evidence path below can still make it so, and
            // SHA256SUMS must describe whichever manifest wins.
            let mut manifest_committed = stored_manifest == manifest_bytes;
            let incoming_evidence = sbom.is_some() || provenance.is_some();
            let source_conflict = match (&existing.source_identity, &record.source_identity) {
                (Some(stored), Some(incoming)) => stored != incoming,
                (Some(_), None) => incoming_evidence,
                _ => false,
            };
            let dependency_conflict = if existing.dependency_identities.is_empty() {
                false
            } else if record.dependency_identities.is_empty() {
                incoming_evidence
            } else {
                existing.dependency_identities != record.dependency_identities
            };
            let openusd_conflict = match (
                &existing.openusd_compatibility,
                &record.openusd_compatibility,
            ) {
                (Some(stored), Some(incoming)) => stored != incoming,
                (Some(_), None) => incoming_evidence,
                _ => false,
            };
            let verification_conflict =
                match (&existing.openusd_verification, &record.openusd_verification) {
                    (Some(stored), Some(incoming)) => stored != incoming,
                    (Some(_), None) => incoming_evidence,
                    _ => false,
                };
            if source_conflict || dependency_conflict || openusd_conflict || verification_conflict {
                return Err(Error::coded(
                    "ARTIFACT_IDENTITY_CONFLICT",
                    Category::Validation,
                    format!(
                        "artifact {} is already stored with different source, dependency, OpenUSD compatibility, or verification identity",
                        existing.short_digest()
                    ),
                )
                .with_hint(
                    "the same archive digest cannot carry two producer identities; verify the producer manifest and evidence",
                ));
            }

            // A byte-identical re-import can enrich a record written before
            // these normalized fields existed. With a differing manifest, each
            // new identity needs evidence that actually binds it: provenance
            // binds source, and the SBOM binds the dependency closure. OpenUSD
            // compatibility and verification are not currently carried by
            // either sidecar, so they can only be recovered from the already-
            // committed manifest.
            let source_enrichment =
                existing.source_identity.is_none() && record.source_identity.is_some();
            let dependency_enrichment = existing.dependency_identities.is_empty()
                && !record.dependency_identities.is_empty();
            let openusd_enrichment =
                existing.openusd_compatibility.is_none() && record.openusd_compatibility.is_some();
            let verification_enrichment =
                existing.openusd_verification.is_none() && record.openusd_verification.is_some();
            let identity_enrichment_requested = source_enrichment
                || dependency_enrichment
                || openusd_enrichment
                || verification_enrichment;
            let enrichment_is_bound = (!source_enrichment || provenance.is_some())
                && (!dependency_enrichment || sbom.is_some())
                && !openusd_enrichment
                && !verification_enrichment;
            if !manifest_committed
                && incoming_evidence
                && identity_enrichment_requested
                && !enrichment_is_bound
            {
                return Err(Error::coded(
                    "ARTIFACT_IDENTITY_EVIDENCE_INCOMPLETE",
                    Category::Validation,
                    format!(
                        "artifact {} cannot enrich source, dependency, OpenUSD compatibility, or verification identity because the incoming evidence does not bind every new field",
                        existing.short_digest()
                    ),
                )
                .with_hint(
                    "attach provenance for a new source identity and an SBOM for new dependency identities; OpenUSD compatibility and verification enrichment require the original producer manifest",
                ));
            }
            let can_enrich_identity =
                manifest_committed || (identity_enrichment_requested && enrichment_is_bound);
            let mut identity_enriched = false;
            if can_enrich_identity {
                if existing.source_identity.is_none() && record.source_identity.is_some() {
                    existing.source_identity = record.source_identity.clone();
                    identity_enriched = true;
                }
                if existing.dependency_identities.is_empty()
                    && !record.dependency_identities.is_empty()
                {
                    existing.dependency_identities = record.dependency_identities.clone();
                    identity_enriched = true;
                }
                if existing.openusd_compatibility.is_none()
                    && record.openusd_compatibility.is_some()
                {
                    existing.openusd_compatibility = record.openusd_compatibility.clone();
                    identity_enriched = true;
                }
                if existing.openusd_verification.is_none() && record.openusd_verification.is_some()
                {
                    existing.openusd_verification = record.openusd_verification.clone();
                    identity_enriched = true;
                }
            }
            if manifest_committed {
                if let Some(debug) = &debug {
                    materialize_debug_archive(&object_dir, &dist_dir, debug)?;
                    write_atomic(
                        object_dir.join("SHA256SUMS").as_std_path(),
                        checksum_contents(&existing, Some(debug)).as_bytes(),
                    )?;
                }
            }

            // Evidence attach is deliberately *not* gated on the producer
            // manifest. A sidecar verifies against the archive digest, which is
            // the identity we just matched on, so it describes these exact
            // bytes whatever the manifest says about who produced them.
            // Gating here is what silently stranded evidence on machines that
            // already held a pre-evidence digest.
            let mut evidence_attached = Vec::new();
            let mut evidence_skipped = Vec::new();
            for (evidence, stored_digest) in [
                (&sbom, existing.sbom_digest.as_deref()),
                (&provenance, existing.provenance_digest.as_deref()),
            ] {
                let Some(evidence) = evidence else { continue };
                let destination = object_dir.join(&evidence.path);
                let already_bound =
                    stored_digest == Some(evidence.digest.as_str()) && destination.is_file();
                if already_bound {
                    // Same sidecar, already stored and already referenced:
                    // verify it still hashes true, then report the no-op.
                    crate::evidence::verify_evidence_digest(&object_dir, evidence)?;
                    evidence_skipped.push(evidence.path.clone());
                    continue;
                }
                let source = dist_dir.join(&evidence.path);
                let temp = object_dir.join(format!(
                    ".tmp-evidence-{}-{}",
                    std::process::id(),
                    evidence.path
                ));
                std::fs::copy(source.as_std_path(), temp.as_std_path())
                    .map_err(|error| Error::io(source.to_string(), error))?;
                if let Err(error) = std::fs::rename(temp.as_std_path(), destination.as_std_path()) {
                    let _ = std::fs::remove_file(temp.as_std_path());
                    return Err(Error::io(destination.to_string(), error));
                }
                crate::evidence::verify_evidence_digest(&object_dir, evidence)?;
                evidence_attached.push(evidence.path.clone());
            }

            // Provenance is verified *against the producer manifest's*
            // build.source, so attaching it without the manifest it binds to
            // would store provenance that can never verify. The archive digest
            // is identical either way, so both manifests describe these exact
            // bytes; the incoming one is the half of the pair that agrees with
            // the sidecar we just accepted.
            if (evidence_attached.iter().any(|name| name == PROVENANCE_FILE) || identity_enriched)
                && !manifest_committed
            {
                // Committing the incoming manifest also commits its promises:
                // materialize the debug archive it names first, so the object
                // directory is never described by a manifest it disagrees with.
                if let Some(debug) = &debug {
                    materialize_debug_archive(&object_dir, &dist_dir, debug)?;
                }
                write_atomic(
                    object_dir.join(MANIFEST_FILE).as_std_path(),
                    &manifest_bytes,
                )?;
                manifest_committed = true;
            }

            if !evidence_attached.is_empty() || identity_enriched {
                if sbom.is_some() {
                    existing.sbom = record.sbom.clone();
                    existing.sbom_digest = record.sbom_digest.clone();
                    existing.sbom_size = record.sbom_size;
                }
                if provenance.is_some() {
                    existing.provenance = record.provenance.clone();
                    existing.provenance_digest = record.provenance_digest.clone();
                    existing.provenance_size = record.provenance_size;
                }
                let record_json = serde_json::to_string_pretty(&existing)
                    .map_err(|error| Error::parse("artifact record", anyhow::Error::new(error)))?;
                write_atomic(
                    object_dir.join(RECORD_FILE).as_std_path(),
                    format!("{record_json}\n").as_bytes(),
                )?;
                // SHA256SUMS describes the manifest that is actually on disk.
                // When the incoming manifest was not committed the stored one
                // still rules, and *its* debug archive — not the incoming
                // one's — is what accompanies these bytes. Listing a file the
                // object directory does not hold breaks `export`.
                let committed_debug = if manifest_committed {
                    debug.clone()
                } else {
                    let stored: serde_json::Value = serde_json::from_slice(&stored_manifest)
                        .map_err(|e| {
                            Error::parse(stored_manifest_path.to_string(), anyhow::Error::new(e))
                        })?;
                    manifest_debug_archive(&stored)?
                };
                write_atomic(
                    object_dir.join("SHA256SUMS").as_std_path(),
                    checksum_contents(&existing, committed_debug.as_ref()).as_bytes(),
                )?;
            }

            self.index_upsert(&existing)?;
            return Ok(ImportOutcome {
                record: existing,
                already_present: true,
                evidence_attached,
                evidence_skipped,
            });
        }

        // Stage into a sibling temp dir, then rename into place so a crashed
        // import never leaves a half-populated object directory.
        let staging = self.root.join("objects").join("sha256").join(format!(
            ".tmp-{}-{}",
            &hex[..12],
            std::process::id()
        ));
        if staging.as_std_path().exists() {
            std::fs::remove_dir_all(staging.as_std_path())
                .map_err(|e| Error::io(staging.to_string(), e))?;
        }
        std::fs::create_dir_all(staging.as_std_path())
            .map_err(|e| Error::io(staging.to_string(), e))?;

        let stage_result = (|| -> Result<()> {
            std::fs::copy(
                archive_src.as_std_path(),
                staging.join(&record.archive).as_std_path(),
            )
            .map_err(|e| Error::io(archive_src.to_string(), e))?;
            // The producer manifest is stored byte-for-byte: it is the
            // provenance document, not ours to normalize.
            write_atomic(staging.join(MANIFEST_FILE).as_std_path(), &manifest_bytes)?;
            if let Some(debug) = &debug {
                let debug_src = dist_dir.join(&debug.archive);
                std::fs::copy(
                    debug_src.as_std_path(),
                    staging.join(&debug.archive).as_std_path(),
                )
                .map_err(|e| Error::io(debug_src.to_string(), e))?;
            }
            for evidence in [&sbom, &provenance].into_iter().flatten() {
                let source = dist_dir.join(&evidence.path);
                std::fs::copy(
                    source.as_std_path(),
                    staging.join(&evidence.path).as_std_path(),
                )
                .map_err(|error| Error::io(source.to_string(), error))?;
            }
            write_atomic(
                staging.join("SHA256SUMS").as_std_path(),
                checksum_contents(&record, debug.as_ref()).as_bytes(),
            )?;
            let record_json = serde_json::to_string_pretty(&record)
                .map_err(|e| Error::parse("artifact record", anyhow::Error::new(e)))?;
            write_atomic(
                staging.join(RECORD_FILE).as_std_path(),
                format!("{record_json}\n").as_bytes(),
            )?;
            Ok(())
        })();
        if let Err(e) = stage_result {
            let _ = std::fs::remove_dir_all(staging.as_std_path());
            return Err(e);
        }

        match std::fs::rename(staging.as_std_path(), object_dir.as_std_path()) {
            Ok(()) => {}
            Err(e) => {
                let _ = std::fs::remove_dir_all(staging.as_std_path());
                // A concurrent import of the same digest landed first: same
                // bytes, so losing the race is success.
                if !object_dir.join(RECORD_FILE).as_std_path().is_file() {
                    return Err(Error::io(object_dir.to_string(), e));
                }
            }
        }

        let evidence_attached = [&sbom, &provenance]
            .into_iter()
            .flatten()
            .map(|evidence| evidence.path.clone())
            .collect();
        self.index_upsert(&record)?;
        Ok(ImportOutcome {
            record,
            already_present: false,
            evidence_attached,
            evidence_skipped: Vec::new(),
        })
    }

    /// Drop an artifact from the registry: its object directory and its index
    /// entry both go away, so the next import of the same digest is a fresh
    /// one. Returns the record that was removed.
    ///
    /// This is the supported way to recover a machine that already holds a
    /// digest imported before its evidence existed. Deleting `$OST_HOME`
    /// internals by hand leaves the index pointing at objects that are gone.
    pub fn remove(&self, digest_ref: &str) -> Result<ArtifactRecord> {
        let record = self.resolve(digest_ref)?;
        let object_dir = self.object_dir(record.digest_hex());

        // Index first: a crash between the two steps leaves an unreferenced
        // object directory rather than an index entry pointing at bytes that
        // no longer exist. The store stays coherent, but the *reset* does not
        // survive — the leftover directory still holds its record, so the next
        // import takes the already-present path and puts the entry back. Rerun
        // `rm` after a crash. The reverse order would be worse: a fresh import
        // renames a staging directory into place and fails outright against a
        // leftover directory that no longer carries a record to defer to.
        let mut index = self.read_index()?;
        index.artifacts.retain(|r| r.digest != record.digest);
        self.write_index(index)?;

        if let Err(error) = std::fs::remove_dir_all(object_dir.as_std_path()) {
            if error.kind() != std::io::ErrorKind::NotFound {
                return Err(Error::io(object_dir.to_string(), error));
            }
        }
        Ok(record)
    }

    /// All records in the registry, sorted by digest (empty store ⇒ empty list).
    pub fn list(&self) -> Result<Vec<ArtifactRecord>> {
        Ok(self.read_index()?.artifacts)
    }

    /// Resolve a digest reference — `sha256:<hex>`, bare hex, or a unique hex
    /// prefix of at least 6 chars — to its record.
    pub fn resolve(&self, digest_ref: &str) -> Result<ArtifactRecord> {
        let needle = digest_ref.strip_prefix("sha256:").unwrap_or(digest_ref);
        if needle.len() < 6 || !needle.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Error::usage(format!(
                "'{digest_ref}' is not a digest reference (expected sha256:<hex> or a hex prefix of >= 6 chars)"
            )));
        }
        let needle = needle.to_ascii_lowercase();

        let index = self.read_index()?;
        let mut matches = index
            .artifacts
            .into_iter()
            .filter(|r| r.digest_hex().starts_with(&needle));
        match (matches.next(), matches.next()) {
            (Some(one), None) => Ok(one),
            (Some(a), Some(b)) => Err(Error::usage(format!(
                "digest prefix '{digest_ref}' is ambiguous (matches at least {} and {})",
                a.short_digest(),
                b.short_digest()
            ))),
            (None, _) => Err(Error::coded(
                "ARTIFACT_NOT_FOUND",
                Category::Precondition,
                format!("no artifact matches '{digest_ref}' in the local registry"),
            )
            .with_hint("run `ost artifact list` to see what is stored")),
        }
    }

    /// Copy an artifact's files (archive, producer manifest, SHA256SUMS,
    /// record) into `dest`, re-verifying the archive digest on the way out.
    /// Returns the record and the paths written.
    pub fn export(
        &self,
        digest_ref: &str,
        dest: &Utf8Path,
    ) -> Result<(ArtifactRecord, Vec<Utf8PathBuf>)> {
        let record = self.resolve(digest_ref)?;
        let object_dir = self.object_dir(record.digest_hex());
        let manifest = self.producer_manifest(&record)?;
        let debug = manifest_debug_archive(&manifest)?;
        let (sbom, provenance) = self.evidence(&record)?;

        std::fs::create_dir_all(dest.as_std_path()).map_err(|e| Error::io(dest.to_string(), e))?;

        let mut written = Vec::new();
        let mut names = vec![record.archive.as_str()];
        if let Some(debug) = &debug {
            names.push(debug.archive.as_str());
        }
        if let Some(sbom) = &sbom {
            names.push(sbom.path.as_str());
        }
        if let Some(provenance) = &provenance {
            names.push(provenance.path.as_str());
        }
        names.extend([MANIFEST_FILE, "SHA256SUMS", RECORD_FILE]);
        for name in names {
            let src = object_dir.join(name);
            let dst = dest.join(name);
            if dst.as_std_path().exists() {
                return Err(Error::usage(format!(
                    "refusing to overwrite existing '{dst}' — export into an empty directory"
                )));
            }
            std::fs::copy(src.as_std_path(), dst.as_std_path())
                .map_err(|e| Error::io(src.to_string(), e))?;
            written.push(dst);
        }

        // Verify the exported archive against the record: a store corrupted at
        // rest must not silently propagate into a CI handoff.
        let exported = dest.join(&record.archive);
        let mut f =
            File::open(exported.as_std_path()).map_err(|e| Error::io(exported.to_string(), e))?;
        let (actual, _) =
            digest::sha256_hex_reader(&mut f).map_err(|e| Error::io(exported.to_string(), e))?;
        if actual != record.digest {
            return Err(Error::coded(
                "ARTIFACT_DIGEST_MISMATCH",
                Category::Validation,
                format!(
                    "stored archive for {} hashes to {actual} — the local store is corrupted",
                    record.short_digest()
                ),
            )
            .with_hint("re-import the artifact from its original producer output"));
        }
        if let Some(debug) = &debug {
            verify_archive_claim(dest, debug)?;
        }
        for evidence in [&sbom, &provenance].into_iter().flatten() {
            crate::evidence::verify_evidence_digest(dest, evidence)?;
        }

        Ok((record, written))
    }

    /// Extract a stored artifact's archive into `dest`, re-verifying the
    /// archive digest before trusting the bytes. Returns the record.
    ///
    /// This is the "use" edge of the registry: a runtime fetch or a CI job
    /// unpacking a plugin bundle under test. Extraction requires an empty
    /// destination and refuses entries that would escape it (tar unpack
    /// sanitization).
    pub fn extract(&self, digest_ref: &str, dest: &Utf8Path) -> Result<ArtifactRecord> {
        let record = self.resolve(digest_ref)?;
        let archive = self.archive_path(&record);
        extract_archive(&archive, &record.digest, dest)?;
        Ok(record)
    }

    /// Verify a stored artifact: recompute the archive digest, then hash every
    /// tar entry and compare it against the producer manifest's `files` list.
    pub fn verify(&self, digest_ref: &str) -> Result<VerifyReport> {
        let record = self.resolve(digest_ref)?;
        let object_dir = self.object_dir(record.digest_hex());

        let archive = object_dir.join(&record.archive);
        let mut f =
            File::open(archive.as_std_path()).map_err(|e| Error::io(archive.to_string(), e))?;
        let (actual, _) =
            digest::sha256_hex_reader(&mut f).map_err(|e| Error::io(archive.to_string(), e))?;
        let archive_digest_ok = actual == record.digest;
        if !archive_digest_ok {
            // The bytes are not the recorded bytes; decoding them as tar.zst
            // would fail (or worse, "succeed") on corrupted input, so the
            // per-file comparison is meaningless — report the digest failure.
            return Ok(VerifyReport {
                digest: record.digest,
                archive_digest_ok: false,
                files_matched: 0,
                files_mismatched: Vec::new(),
                files_missing: Vec::new(),
                files_extra: Vec::new(),
            });
        }

        let manifest_path = object_dir.join(MANIFEST_FILE);
        let manifest: serde_json::Value = serde_json::from_slice(
            &std::fs::read(manifest_path.as_std_path())
                .map_err(|e| Error::io(manifest_path.to_string(), e))?,
        )
        .map_err(|e| Error::parse(manifest_path.to_string(), anyhow::Error::new(e)))?;
        let expected = manifest_files(&manifest)?;

        // Hash each archived entry. Even when the archive digest already
        // matches, this proves the *manifest's* per-file claims — the digest
        // covers the bytes, the file list is what consumers trust per-file.
        let walk = walk_archive(&archive)?;
        let comparison = compare_archive_files(&walk.files, &expected);

        Ok(VerifyReport {
            digest: record.digest,
            archive_digest_ok,
            files_matched: comparison.matched,
            files_mismatched: comparison.mismatched,
            files_missing: comparison.missing,
            files_extra: comparison.extra,
        })
    }

    fn read_record(&self, object_dir: &Utf8Path) -> Result<ArtifactRecord> {
        let path = object_dir.join(RECORD_FILE);
        let bytes =
            std::fs::read(path.as_std_path()).map_err(|e| Error::io(path.to_string(), e))?;
        let mut record: ArtifactRecord = serde_json::from_slice(&bytes)
            .map_err(|e| Error::parse(path.to_string(), anyhow::Error::new(e)))?;
        record.migrate_legacy_producer();
        Ok(record)
    }

    fn read_index(&self) -> Result<Index> {
        let path = self.root.join(INDEX_FILE);
        match std::fs::read(path.as_std_path()) {
            Ok(bytes) => {
                let mut index: Index = serde_json::from_slice(&bytes)
                    .map_err(|e| Error::parse(path.to_string(), anyhow::Error::new(e)))?;
                // Records written before v0.18.0 stored the importing tool under
                // `producer`; reinterpret them on the way in so nothing downstream
                // reads that value as the artifact's origin.
                for record in &mut index.artifacts {
                    record.migrate_legacy_producer();
                }
                Ok(index)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Index {
                schema: RECORD_SCHEMA,
                artifacts: Vec::new(),
            }),
            Err(e) => Err(Error::io(path.to_string(), e)),
        }
    }

    /// Insert or replace the record for its digest, keeping the index sorted.
    fn index_upsert(&self, record: &ArtifactRecord) -> Result<()> {
        let mut index = self.read_index()?;
        index.artifacts.retain(|r| r.digest != record.digest);
        index.artifacts.push(record.clone());
        self.write_index(index)
    }

    fn write_index(&self, mut index: Index) -> Result<()> {
        index.schema = RECORD_SCHEMA;
        index.artifacts.sort_by(|a, b| a.digest.cmp(&b.digest));

        std::fs::create_dir_all(self.root.as_std_path())
            .map_err(|e| Error::io(self.root.to_string(), e))?;
        let json = serde_json::to_string_pretty(&index)
            .map_err(|e| Error::parse("artifact index", anyhow::Error::new(e)))?;
        write_atomic(
            self.root.join(INDEX_FILE).as_std_path(),
            format!("{json}\n").as_bytes(),
        )
    }
}

fn evidence_in_dist(dist: &Utf8Path, name: &str) -> Result<Option<EvidenceDigest>> {
    let path = dist.join(name);
    if !path.as_std_path().exists() {
        return Ok(None);
    }
    if !path.as_std_path().is_file() {
        return Err(Error::coded(
            "ARTIFACT_EVIDENCE_INVALID",
            Category::Validation,
            format!("evidence path '{path}' is not a regular file"),
        ));
    }
    EvidenceDigest::from_file(&path, name).map(Some)
}

/// Re-hash one optional archive against the producer-manifest claim before it
/// enters or leaves the store.
/// Copy a producer manifest's promised debug archive into an object directory
/// when it is missing, then verify what landed there.
///
/// Called wherever a manifest is committed to the object directory, so the
/// files on disk always match the manifest that describes them. A manifest
/// promising a debug archive the store does not hold makes `ost artifact
/// export` fail on a file that was never stored.
fn materialize_debug_archive(
    object_dir: &Utf8Path,
    dist_dir: &Utf8Path,
    debug: &DebugArchive,
) -> Result<()> {
    let destination = object_dir.join(&debug.archive);
    if !destination.as_std_path().is_file() {
        let source = dist_dir.join(&debug.archive);
        let temp = object_dir.join(format!(
            ".tmp-debug-{}-{}",
            std::process::id(),
            debug.archive
        ));
        std::fs::copy(source.as_std_path(), temp.as_std_path())
            .map_err(|e| Error::io(source.to_string(), e))?;
        if let Err(error) = std::fs::rename(temp.as_std_path(), destination.as_std_path()) {
            let _ = std::fs::remove_file(temp.as_std_path());
            return Err(Error::io(destination.to_string(), error));
        }
    }
    verify_archive_claim(object_dir, debug)
}

pub(crate) fn verify_archive_claim(dist_dir: &Utf8Path, archive: &DebugArchive) -> Result<()> {
    let path = dist_dir.join(&archive.archive);
    let mut f = File::open(path.as_std_path()).map_err(|e| Error::io(path.to_string(), e))?;
    let (actual, actual_size) =
        digest::sha256_hex_reader(&mut f).map_err(|e| Error::io(path.to_string(), e))?;
    if actual != archive.digest || actual_size != archive.archive_size {
        return Err(Error::coded(
            "ARTIFACT_DIGEST_MISMATCH",
            Category::Validation,
            format!(
                "debug archive '{}' hashes to {actual} ({actual_size} bytes) but its manifest \
                 records {} ({} bytes)",
                archive.archive, archive.digest, archive.archive_size
            ),
        )
        .with_hint("re-run the package step to produce a consistent debug archive + manifest"));
    }
    Ok(())
}

fn checksum_contents(record: &ArtifactRecord, debug: Option<&DebugArchive>) -> String {
    let mut sums = format!("{}  {}\n", record.digest_hex(), record.archive);
    if let Some(debug) = debug {
        sums.push_str(&format!(
            "{}  {}\n",
            debug
                .digest
                .strip_prefix("sha256:")
                .unwrap_or(&debug.digest),
            debug.archive
        ));
    }
    if let (Some(path), Some(digest)) = (&record.sbom, &record.sbom_digest) {
        sums.push_str(&format!(
            "{}  {path}\n",
            digest.strip_prefix("sha256:").unwrap_or(digest)
        ));
    }
    if let (Some(path), Some(digest)) = (&record.provenance, &record.provenance_digest) {
        sums.push_str(&format!(
            "{}  {path}\n",
            digest.strip_prefix("sha256:").unwrap_or(digest)
        ));
    }
    sums
}

/// One hashed file entry from an artifact archive walk.
#[derive(Debug, Clone)]
pub(crate) struct ArchiveFile {
    pub path: String,
    pub sha256: String,
    pub size: u64,
    /// Set for a symlink entry: its (validated, in-tree) target. `sha256`/`size`
    /// then cover the target string. `None` for a regular file.
    pub link_target: Option<String>,
    /// `true` if the tar entry's mode carries a Unix execute bit — the packed
    /// runnable-tool invariant, checked against the manifest so a runtime whose
    /// tools lost `+x` fails verification, not just at runtime.
    pub executable: bool,
}

/// The result of decoding and hashing every entry of a `tar.zst` archive.
#[derive(Debug, Default)]
pub(crate) struct ArchiveWalk {
    /// Regular files, in archive order, with their content digests.
    pub files: Vec<ArchiveFile>,
    /// Entries that would be unsafe to extract, as `<why>: <path>` strings:
    /// absolute or traversal paths, links, and special file types. The walk
    /// itself never extracts, so listing them is safe.
    pub unsafe_entries: Vec<String>,
}

/// Verify `archive` hashes to `expected_digest`, refuse any entry unsafe to
/// extract, then unpack it into `dest`.
///
/// The shared core of [`ArtifactStore::extract`] and callers that unpack a
/// producer archive not (yet) in the store — e.g. `ost plugin test
/// --from-package`, which extracts a freshly built dist archive to run
/// discovery against the *shipped* layout. `dest` must be absent or an empty
/// directory. Fails with `ARTIFACT_DIGEST_MISMATCH` on a byte mismatch and
/// `ARTIFACT_UNSAFE_ENTRY` on an absolute/escaping symlink, a `..` path, a
/// hardlink, or a special file (harness §SEC-001) — scanned before a single
/// byte is unpacked.
pub fn extract_archive(archive: &Utf8Path, expected_digest: &str, dest: &Utf8Path) -> Result<()> {
    let mut f = File::open(archive.as_std_path()).map_err(|e| Error::io(archive.to_string(), e))?;
    let (actual, _) =
        digest::sha256_hex_reader(&mut f).map_err(|e| Error::io(archive.to_string(), e))?;
    if actual != expected_digest {
        return Err(Error::coded(
            "ARTIFACT_DIGEST_MISMATCH",
            Category::Validation,
            format!("archive '{archive}' hashes to {actual}, expected {expected_digest}"),
        )
        .with_hint("the archive is corrupt or was modified after it was built — repackage it"));
    }

    if dest.as_std_path().exists() {
        if !dest.as_std_path().is_dir() {
            return Err(Error::usage(format!(
                "extract destination '{dest}' exists but is not a directory"
            )));
        }
        let mut entries =
            std::fs::read_dir(dest.as_std_path()).map_err(|e| Error::io(dest.to_string(), e))?;
        if let Some(entry) = entries.next() {
            entry.map_err(|e| Error::io(dest.to_string(), e))?;
            return Err(Error::usage(format!(
                "refusing to extract into non-empty directory '{dest}'"
            )));
        }
    } else {
        std::fs::create_dir_all(dest.as_std_path()).map_err(|e| Error::io(dest.to_string(), e))?;
    }

    // Pre-extraction safety gate: scan the (digest-verified) archive and refuse
    // before unpacking a byte if any entry is unsafe. A local artifact reaches
    // here without the transport verify gate, so extraction enforces it itself.
    let unsafe_entries = scan_unsafe_entries(archive)?;
    if !unsafe_entries.is_empty() {
        return Err(Error::coded(
            "ARTIFACT_UNSAFE_ENTRY",
            Category::Validation,
            format!(
                "archive '{archive}' contains {} entr{} unsafe to extract: {}",
                unsafe_entries.len(),
                if unsafe_entries.len() == 1 {
                    "y"
                } else {
                    "ies"
                },
                unsafe_entries.join("; "),
            ),
        ));
    }

    let file = File::open(archive.as_std_path()).map_err(|e| Error::io(archive.to_string(), e))?;
    let decoder =
        zstd::stream::read::Decoder::new(file).map_err(|e| Error::io(archive.to_string(), e))?;
    let mut tar = tar::Archive::new(decoder);
    tar.unpack(dest.as_std_path())
        .map_err(|e| Error::io(dest.to_string(), e))?;
    Ok(())
}

/// Decode a `tar.zst` archive and hash every regular file, flagging entries
/// that must never be extracted (pre-extraction safety, transport plan §
/// "Verification order on pull").
pub(crate) fn walk_archive(archive: &Utf8Path) -> Result<ArchiveWalk> {
    let file = File::open(archive.as_std_path()).map_err(|e| Error::io(archive.to_string(), e))?;
    let decoder =
        zstd::stream::read::Decoder::new(file).map_err(|e| Error::io(archive.to_string(), e))?;
    let mut tar = tar::Archive::new(decoder);

    let mut walk = ArchiveWalk::default();
    let mut seen_files = std::collections::HashSet::new();
    let entries = tar
        .entries()
        .map_err(|e| Error::io(archive.to_string(), e))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| Error::io(archive.to_string(), e))?;
        let path = entry
            .path()
            .map_err(|e| Error::io(archive.to_string(), e))?
            .to_string_lossy()
            .replace('\\', "/");

        let entry_type = entry.header().entry_type();
        let executable = entry.header().mode().unwrap_or(0) & 0o111 != 0;
        let link_target = read_link_target(&entry, entry_type, archive)?;
        match classify_entry(&path, entry_type, link_target.as_deref()) {
            EntryClass::Unsafe(reason) => walk.unsafe_entries.push(reason),
            EntryClass::Directory => {}
            EntryClass::Regular => {
                if !seen_files.insert(path.clone()) {
                    walk.unsafe_entries
                        .push(format!("duplicate file path: {path}"));
                    continue;
                }
                let (sha, size) = digest::sha256_hex_reader(&mut entry)
                    .map_err(|e| Error::io(archive.to_string(), e))?;
                walk.files.push(ArchiveFile {
                    path,
                    sha256: sha,
                    size,
                    link_target: None,
                    executable,
                });
            }
            EntryClass::Symlink(target) => {
                if !seen_files.insert(path.clone()) {
                    walk.unsafe_entries
                        .push(format!("duplicate file path: {path}"));
                    continue;
                }
                // A symlink carries no bytes; its identity is its target string,
                // hashed so a tampered target is a manifest mismatch.
                walk.files.push(ArchiveFile {
                    path,
                    sha256: digest::sha256_hex(target.as_bytes()),
                    size: target.len() as u64,
                    link_target: Some(target),
                    executable: false,
                });
            }
        }
    }
    Ok(walk)
}

/// Cheaply scan a `tar.zst` for entries unsafe to extract, **without hashing any
/// file contents**. This is the extract-time safety gate: `extract` needs only
/// the safety verdict, not the per-file digests `walk_archive` computes, and
/// re-hashing every byte of a multi-GB SDK (the unpack pass reads it all again)
/// is wasted work. Classification is shared with `walk_archive` via
/// [`classify_entry`], so the pre-extraction gate can never drift from the walk.
pub(crate) fn scan_unsafe_entries(archive: &Utf8Path) -> Result<Vec<String>> {
    let file = File::open(archive.as_std_path()).map_err(|e| Error::io(archive.to_string(), e))?;
    let decoder =
        zstd::stream::read::Decoder::new(file).map_err(|e| Error::io(archive.to_string(), e))?;
    let mut tar = tar::Archive::new(decoder);

    let mut unsafe_entries = Vec::new();
    let mut seen_files = std::collections::HashSet::new();
    let entries = tar
        .entries()
        .map_err(|e| Error::io(archive.to_string(), e))?;
    for entry in entries {
        let entry = entry.map_err(|e| Error::io(archive.to_string(), e))?;
        let path = entry
            .path()
            .map_err(|e| Error::io(archive.to_string(), e))?
            .to_string_lossy()
            .replace('\\', "/");
        let entry_type = entry.header().entry_type();
        let link_target = read_link_target(&entry, entry_type, archive)?;
        match classify_entry(&path, entry_type, link_target.as_deref()) {
            EntryClass::Unsafe(reason) => unsafe_entries.push(reason),
            EntryClass::Directory => {}
            // A file or safe symlink: only the duplicate check matters here; the
            // entry's bytes are never read, so the reader just skips past them.
            EntryClass::Regular | EntryClass::Symlink(_) => {
                if !seen_files.insert(path.clone()) {
                    unsafe_entries.push(format!("duplicate file path: {path}"));
                }
            }
        }
    }
    Ok(unsafe_entries)
}

/// The safety classification of one tar entry, judged purely from its path,
/// type, and (for a symlink) link target — no contents read. Shared by
/// [`walk_archive`] and [`scan_unsafe_entries`] so the two gates cannot disagree.
enum EntryClass {
    /// A regular file, safe to keep/extract.
    Regular,
    /// A directory: carries no manifest entry and is always safe.
    Directory,
    /// A safe symlink, carrying its validated, normalized in-tree target.
    Symlink(String),
    /// Unsafe to extract; the string is a ready-to-report `<why>: <path>` reason.
    Unsafe(String),
}

/// Classify `path`/`entry_type`/`link_target` (see [`EntryClass`]). A shared-
/// library soname chain is a legitimate symlink, but a symlink can redirect a
/// later write outside the destination, so only a *relative, in-tree* target is
/// kept; hardlinks and special files (device/fifo) have no place in an artifact
/// (harness §SEC-001).
fn classify_entry(path: &str, entry_type: tar::EntryType, link_target: Option<&str>) -> EntryClass {
    if let Some(why) = unsafe_entry_path(path) {
        return EntryClass::Unsafe(format!("{why}: {path}"));
    }
    match entry_type {
        tar::EntryType::Regular => EntryClass::Regular,
        tar::EntryType::Directory => EntryClass::Directory,
        tar::EntryType::Symlink => {
            let target = link_target.unwrap_or_default();
            match unsafe_symlink_target(path, target) {
                Some(why) => EntryClass::Unsafe(format!("{why}: {path}")),
                None => EntryClass::Symlink(target.to_string()),
            }
        }
        other => EntryClass::Unsafe(format!("unsupported entry type {other:?}: {path}")),
    }
}

/// The normalized (forward-slashed) target of a symlink entry, or `None` for a
/// non-symlink. Kept separate from [`classify_entry`] so the latter stays a pure
/// function over already-decoded strings.
fn read_link_target<R: std::io::Read>(
    entry: &tar::Entry<'_, R>,
    entry_type: tar::EntryType,
    archive: &Utf8Path,
) -> Result<Option<String>> {
    if entry_type != tar::EntryType::Symlink {
        return Ok(None);
    }
    Ok(Some(
        entry
            .link_name()
            .map_err(|e| Error::io(archive.to_string(), e))?
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default(),
    ))
}

/// Why an archived path must not be extracted, if any.
fn unsafe_entry_path(path: &str) -> Option<&'static str> {
    if path.is_empty() {
        return Some("empty path");
    }
    if path.starts_with('/') {
        return Some("absolute path");
    }
    let bytes = path.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Some("drive-letter path");
    }
    if path.split('/').any(|c| c == "..") {
        return Some("parent traversal");
    }
    if path.chars().any(char::is_control) {
        return Some("control character in path");
    }
    None
}

/// Why a symlink's target makes it unsafe to extract, if any. Purely lexical: no
/// filesystem access, mirroring [`ost_build::validate_symlink`] on the producer
/// side. `entry_path` is the (already path-validated) archive path of the link.
///
/// Safe means a **relative** target that, resolved against the link's own
/// directory, stays inside the archive root. An absolute target or a `..` that
/// climbs above the root is rejected (harness §SEC-001).
fn unsafe_symlink_target(entry_path: &str, target: &str) -> Option<&'static str> {
    if target.is_empty() {
        return Some("symlink with an empty target");
    }
    if target.chars().any(char::is_control) {
        return Some("symlink with a control character in its target");
    }
    if target.starts_with('/') {
        return Some("symlink with an absolute target");
    }
    let tb = target.as_bytes();
    if tb.len() >= 2 && tb[0].is_ascii_alphabetic() && tb[1] == b':' {
        return Some("symlink with a drive-letter target");
    }
    // Resolve `target` against the link's parent directory; a `..` that pops past
    // the archive root escapes the tree.
    let mut stack: Vec<&str> = entry_path.split('/').filter(|c| !c.is_empty()).collect();
    stack.pop(); // the link's own file name
    for comp in target.split('/').filter(|c| !c.is_empty()) {
        match comp {
            "." => {}
            ".." => {
                if stack.pop().is_none() {
                    return Some("symlink whose target escapes the archive root");
                }
            }
            name => stack.push(name),
        }
    }
    None
}

/// Comparison of hashed archive contents against a producer manifest file list.
#[derive(Debug, Default)]
pub(crate) struct FileComparison {
    pub matched: u64,
    pub mismatched: Vec<String>,
    pub missing: Vec<String>,
    pub extra: Vec<String>,
}

impl FileComparison {
    pub fn passed(&self) -> bool {
        self.mismatched.is_empty() && self.missing.is_empty() && self.extra.is_empty()
    }
}

/// Compare hashed archive entries against the manifest's per-file claims.
pub(crate) fn compare_archive_files(
    actual: &[ArchiveFile],
    expected: &[crate::record::ManifestFile],
) -> FileComparison {
    let mut cmp = FileComparison::default();
    // Formation checks the full archive on every launch. Index paths once
    // instead of scanning thousands of entries for each manifest row.
    let mut by_path = std::collections::HashMap::with_capacity(actual.len());
    for file in actual {
        by_path.entry(file.path.as_str()).or_insert(file);
    }
    let mut seen_expected = std::collections::HashSet::new();
    for want in expected {
        if !seen_expected.insert(want.path.as_str()) {
            cmp.mismatched.push(want.path.clone());
            continue;
        }
        match by_path.get(want.path.as_str()) {
            // A symlink and a regular file whose contents equal the target string
            // hash alike; `link_target` keeps their manifest identities distinct.
            // `executable` is part of the identity too — a runtime tool that lost
            // its `+x` bit is a mismatch, not a silent pass.
            Some(f)
                if f.sha256 == want.sha256
                    && f.size == want.size
                    && f.link_target == want.link_target
                    && f.executable == want.executable =>
            {
                cmp.matched += 1
            }
            Some(_) => cmp.mismatched.push(want.path.clone()),
            None => cmp.missing.push(want.path.clone()),
        }
    }
    let mut seen_actual = std::collections::HashSet::new();
    for f in actual {
        if !seen_actual.insert(f.path.as_str()) || !seen_expected.contains(f.path.as_str()) {
            cmp.extra.push(f.path.clone());
        }
    }
    cmp
}

/// Accept either a dist directory or a direct path to its `manifest.json`.
pub(crate) fn locate_manifest(path: &Utf8Path) -> Result<(Utf8PathBuf, Utf8PathBuf)> {
    if path.as_std_path().is_dir() {
        let manifest = path.join(MANIFEST_FILE);
        if !manifest.as_std_path().is_file() {
            return Err(Error::precondition(format!(
                "'{path}' has no {MANIFEST_FILE} — point at a package output directory \
                 (e.g. dist/<library>/<version>/<target>/ for a library, or \
                 dist/plugins/<name>/<version>/<target>/ for a plugin)"
            )));
        }
        Ok((path.to_owned(), manifest))
    } else if path.file_name() == Some(MANIFEST_FILE) {
        let dir = path
            .parent()
            .ok_or_else(|| Error::usage(format!("'{path}' has no parent directory")))?;
        Ok((dir.to_owned(), path.to_owned()))
    } else {
        Err(Error::usage(format!(
            "'{path}' is neither a package output directory nor a {MANIFEST_FILE}"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::ArtifactKind;

    /// Build a real dist dir (archive + manifest) with ost-build-shaped output.
    fn make_dist(root: &Utf8Path, name: &str, content: &[u8]) -> Utf8PathBuf {
        let dist = root.join(format!("dist-{name}"));
        std::fs::create_dir_all(dist.as_std_path()).unwrap();

        // A tiny tar.zst with one file, hashed the way pack_dir does.
        let archive_name = format!("{name}-0.1.0-target.tar.zst");
        let archive = dist.join(&archive_name);
        let out = File::create(archive.as_std_path()).unwrap();
        let enc = zstd::stream::write::Encoder::new(out, 3)
            .unwrap()
            .auto_finish();
        let mut tar = tar::Builder::new(enc);
        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(&mut header, "lib/payload.bin", content)
            .unwrap();
        tar.finish().unwrap();
        drop(tar);

        let bytes = std::fs::read(archive.as_std_path()).unwrap();
        let manifest = serde_json::json!({
            "schema": 1,
            "kind": "openstrata.plugin-bundle",
            "plugin": { "name": name, "version": "0.1.0", "kind": "usd-fileformat", "license": "Apache-2.0" },
            "target": "cy2026-linux-x86_64-gcc11-py313-usd",
            "archive": archive_name,
            "archive_digest": digest::sha256_hex(&bytes),
            "archive_size": bytes.len(),
            "total_size": content.len(),
            "created_unix": 1_750_000_000,
            "provenance": {
                "profile": "usd",
                "runtime": { "id": "rt", "digest": "sha256:beef" },
                "validation": { "passed": true },
            },
            "files": [
                { "path": "lib/payload.bin", "sha256": digest::sha256_hex(content), "size": content.len() },
            ],
        });
        std::fs::write(
            dist.join(MANIFEST_FILE).as_std_path(),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        dist
    }

    fn add_debug_archive(dist: &Utf8Path, content: &[u8]) -> String {
        let archive_name = "toy-0.1.0-target-debug.tar.zst";
        let archive = dist.join(archive_name);
        let digest = write_archive(&archive, &[Entry::Reg("lib/toy.pdb", content)]);
        let archive_size = std::fs::metadata(archive.as_std_path()).unwrap().len();
        let manifest_path = dist.join(MANIFEST_FILE);
        let mut manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(manifest_path.as_std_path()).unwrap()).unwrap();
        manifest["debug"] = serde_json::json!({
            "archive": archive_name,
            "archive_digest": digest,
            "archive_size": archive_size,
            "total_size": content.len(),
            "files": [
                { "path": "lib/toy.pdb", "sha256": digest::sha256_hex(content), "size": content.len() }
            ],
        });
        std::fs::write(
            manifest_path.as_std_path(),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        archive_name.to_string()
    }

    fn add_evidence(dist: &Utf8Path) {
        let manifest_path = dist.join(MANIFEST_FILE);
        let mut manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(manifest_path.as_std_path()).unwrap()).unwrap();
        manifest["build"] = serde_json::json!({
            "source": { "repository": "owner/repo", "revision": "deadbeef" },
            "dependencies": [{
                "name": "onetbb",
                "version": "2022.1.0",
                "source": {
                    "repository": "github.com/uxlfoundation/oneTBB",
                    "revision": "v2022.1.0"
                }
            }],
            "builder": {
                "id": "https://github.com/owner/repo/.github/workflows/release.yml@refs/tags/v1",
                "identity": {
                    "repository": "owner/repo",
                    "workflow_path": ".github/workflows/release.yml",
                    "git_ref": "refs/tags/v1",
                    "actor": "release-bot",
                    "event": "push"
                }
            }
        });
        crate::generate_evidence(dist, &mut manifest).unwrap();
        std::fs::write(
            manifest_path.as_std_path(),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
    }

    fn make_runtime_verification_dist(root: &Utf8Path) -> Utf8PathBuf {
        let dist = make_dist(root, "runtime", b"runtime bytes");
        let manifest_path = dist.join(MANIFEST_FILE);
        let mut manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(manifest_path.as_std_path()).unwrap()).unwrap();
        manifest["kind"] = serde_json::json!("openstrata.runtime");
        manifest["name"] = serde_json::json!("openstrata-cy2026-usd");
        manifest["version"] = serde_json::json!("26.05");
        manifest["licenses"] = serde_json::json!([]);
        let verification = serde_json::json!({
            "schema": 1,
            "compile": "passed",
            "link": "passed",
            "loader": "not-run",
            "physical_device": "not-run",
            "render": "not-run"
        });
        manifest["openusd_verification"] = verification.clone();
        manifest["provenance"]["runtime_manifest"] = serde_json::json!({
            "openusd_verification": verification,
        });
        std::fs::write(
            manifest_path.as_std_path(),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        dist
    }

    fn tmp_root(tag: &str) -> Utf8PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let mut d = Utf8PathBuf::from_path_buf(std::env::temp_dir()).unwrap();
        d.push(format!("ost-artifact-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(d.as_std_path()).unwrap();
        d
    }

    #[test]
    fn import_list_show_roundtrip() {
        let root = tmp_root("import");
        let store = ArtifactStore::at(root.join("store"));
        let dist = make_dist(&root, "toy", b"plugin bytes");

        let out = store.import(&dist, ArtifactSource::Published).unwrap();
        assert!(!out.already_present);
        assert_eq!(out.record.kind, ArtifactKind::Plugin);
        assert_eq!(out.record.name, "toy");

        // Idempotent by digest.
        let again = store.import(&dist, ArtifactSource::Imported).unwrap();
        assert!(again.already_present);
        // The first entry's provenance wins.
        assert_eq!(again.record.source, ArtifactSource::Published);

        let listed = store.list().unwrap();
        assert_eq!(listed.len(), 1);

        // Resolution by prefix and by full reference.
        let hex = out.record.digest_hex().to_string();
        assert_eq!(store.resolve(&hex[..8]).unwrap().digest, out.record.digest);
        assert_eq!(
            store.resolve(&out.record.digest).unwrap().digest,
            out.record.digest
        );
        assert!(store.resolve("deadbeef").is_err());

        std::fs::remove_dir_all(root.as_std_path()).ok();
    }

    #[test]
    fn import_rejects_a_tampered_archive() {
        let root = tmp_root("tamper");
        let store = ArtifactStore::at(root.join("store"));
        let dist = make_dist(&root, "toy", b"plugin bytes");

        // Flip the archive after the manifest was written.
        let archive = dist.join("toy-0.1.0-target.tar.zst");
        let mut bytes = std::fs::read(archive.as_std_path()).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        std::fs::write(archive.as_std_path(), &bytes).unwrap();

        let err = store
            .import(&dist, ArtifactSource::Imported)
            .expect_err("tampered archive must be refused");
        assert_eq!(err.code(), "ARTIFACT_DIGEST_MISMATCH");
        assert!(store.list().unwrap().is_empty(), "nothing was registered");

        std::fs::remove_dir_all(root.as_std_path()).ok();
    }

    #[test]
    fn import_rejects_a_pathy_archive_filename() {
        let root = tmp_root("pathy-archive");
        let store = ArtifactStore::at(root.join("store"));
        let dist = make_dist(&root, "toy", b"plugin bytes");
        let manifest_path = dist.join(MANIFEST_FILE);
        let mut manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(manifest_path.as_std_path()).unwrap()).unwrap();
        manifest["archive"] = serde_json::json!("../toy-0.1.0-target.tar.zst");
        std::fs::write(
            manifest_path.as_std_path(),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let err = store
            .import(&dist, ArtifactSource::Imported)
            .expect_err("archive path traversal must be refused before opening files");
        assert_eq!(err.code(), "MANIFEST_INVALID");
        assert!(store.list().unwrap().is_empty(), "nothing was registered");

        std::fs::remove_dir_all(root.as_std_path()).ok();
    }

    #[test]
    fn verify_passes_and_catches_store_corruption() {
        let root = tmp_root("verify");
        let store = ArtifactStore::at(root.join("store"));
        let dist = make_dist(&root, "toy", b"plugin bytes");
        let out = store.import(&dist, ArtifactSource::Published).unwrap();

        let report = store.verify(&out.record.digest).unwrap();
        assert!(report.passed(), "fresh import verifies: {report:?}");
        assert_eq!(report.files_matched, 1);

        // Corrupt the stored archive; verify must fail on the digest.
        let stored = store
            .object_dir(out.record.digest_hex())
            .join(&out.record.archive);
        let mut bytes = std::fs::read(stored.as_std_path()).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        std::fs::write(stored.as_std_path(), &bytes).unwrap();

        let report = store.verify(&out.record.digest).unwrap();
        assert!(!report.archive_digest_ok);
        assert!(!report.passed());

        std::fs::remove_dir_all(root.as_std_path()).ok();
    }

    #[test]
    fn extract_unpacks_verified_bytes_and_refuses_corruption() {
        let root = tmp_root("extract");
        let store = ArtifactStore::at(root.join("store"));
        let dist = make_dist(&root, "toy", b"plugin bytes");
        let out = store.import(&dist, ArtifactSource::Published).unwrap();

        let dest = root.join("unpacked");
        let record = store.extract(&out.record.digest, &dest).unwrap();
        assert_eq!(record.digest, out.record.digest);
        let payload = dest.join("lib/payload.bin");
        assert_eq!(
            std::fs::read(payload.as_std_path()).unwrap(),
            b"plugin bytes"
        );
        let err = store
            .extract(&out.record.digest, &dest)
            .expect_err("extract must refuse to merge into an existing tree");
        assert_eq!(err.code(), "INVALID_ARGUMENT");

        // Corrupt the stored archive: extract must refuse before unpacking.
        let stored = store.archive_path(&out.record);
        let mut bytes = std::fs::read(stored.as_std_path()).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        std::fs::write(stored.as_std_path(), &bytes).unwrap();
        let err = store
            .extract(&out.record.digest, &root.join("unpacked2"))
            .expect_err("corrupted store must be refused");
        assert_eq!(err.code(), "ARTIFACT_DIGEST_MISMATCH");

        std::fs::remove_dir_all(root.as_std_path()).ok();
    }

    #[test]
    fn push_guards_store_corruption_before_reaching_the_transport() {
        use crate::reference::RemoteReference;
        use crate::transport::file::FileTransport;

        let root = tmp_root("push-guard");
        let store = ArtifactStore::at(root.join("store"));
        let dist = make_dist(&root, "toy", b"plugin bytes");
        let out = store.import(&dist, ArtifactSource::Published).unwrap();
        let dest = RemoteReference::parse("file:///tmp/whatever").unwrap();

        // A clean store passes the re-hash guard and reaches the transport, which
        // (read-only) refuses — proving the guard let it through.
        let err = crate::transport::push(&FileTransport::new(), &store, &out.record.digest, &dest)
            .expect_err("file backend cannot push");
        assert_eq!(err.code(), "ARTIFACT_PUSH_UNSUPPORTED");

        // Corrupt the stored archive; push must refuse before any transport call.
        let stored = store.archive_path(&out.record);
        let mut bytes = std::fs::read(stored.as_std_path()).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        std::fs::write(stored.as_std_path(), &bytes).unwrap();
        let err = crate::transport::push(&FileTransport::new(), &store, &out.record.digest, &dest)
            .expect_err("corrupted store must not publish");
        assert_eq!(err.code(), "ARTIFACT_DIGEST_MISMATCH");

        std::fs::remove_dir_all(root.as_std_path()).ok();
    }

    #[test]
    fn export_roundtrips_and_refuses_overwrite() {
        let root = tmp_root("export");
        let store = ArtifactStore::at(root.join("store"));
        let dist = make_dist(&root, "toy", b"plugin bytes");
        let out = store.import(&dist, ArtifactSource::Published).unwrap();

        let dest = root.join("handoff");
        let (record, written) = store.export(&out.record.digest, &dest).unwrap();
        assert_eq!(record.digest, out.record.digest);
        assert_eq!(written.len(), 4);
        assert!(dest.join(&record.archive).as_std_path().is_file());
        assert!(dest.join(MANIFEST_FILE).as_std_path().is_file());

        // An exported dist dir is importable again (registry ⇄ CI handoff).
        let store2 = ArtifactStore::at(root.join("store2"));
        let re = store2.import(&dest, ArtifactSource::Imported).unwrap();
        assert_eq!(re.record.digest, record.digest);

        // Second export into the same dir refuses to clobber.
        assert!(store.export(&out.record.digest, &dest).is_err());

        std::fs::remove_dir_all(root.as_std_path()).ok();
    }

    #[test]
    fn debug_sidecar_imports_exports_and_reimports_with_the_main_artifact() {
        let root = tmp_root("debug-roundtrip");
        let store = ArtifactStore::at(root.join("store"));
        let dist = make_dist(&root, "toy", b"plugin bytes");
        let debug_name = add_debug_archive(&dist, b"debug symbols");

        let out = store.import(&dist, ArtifactSource::Published).unwrap();
        let object = store.object_dir(out.record.digest_hex());
        assert!(object.join(&debug_name).as_std_path().is_file());
        let sums = std::fs::read_to_string(object.join("SHA256SUMS").as_std_path()).unwrap();
        assert_eq!(sums.lines().count(), 2);
        assert!(sums.contains(&debug_name));

        // Re-import repairs stores created by an older version that retained
        // the debug metadata but copied only the primary archive.
        std::fs::remove_file(object.join(&debug_name).as_std_path()).unwrap();
        std::fs::write(
            object.join("SHA256SUMS").as_std_path(),
            format!("{}  {}\n", out.record.digest_hex(), out.record.archive),
        )
        .unwrap();
        let repaired = store.import(&dist, ArtifactSource::Imported).unwrap();
        assert!(repaired.already_present);
        assert!(object.join(&debug_name).as_std_path().is_file());
        let sums = std::fs::read_to_string(object.join("SHA256SUMS").as_std_path()).unwrap();
        assert_eq!(sums.lines().count(), 2);

        let dest = root.join("handoff");
        let (_, written) = store.export(&out.record.digest, &dest).unwrap();
        assert_eq!(written.len(), 5);
        assert!(dest.join(&debug_name).as_std_path().is_file());

        let store2 = ArtifactStore::at(root.join("store2"));
        let re = store2.import(&dest, ArtifactSource::Imported).unwrap();
        assert!(store2
            .object_dir(re.record.digest_hex())
            .join(&debug_name)
            .as_std_path()
            .is_file());

        std::fs::remove_dir_all(root.as_std_path()).ok();
    }

    #[test]
    fn evidence_sidecars_import_export_and_reimport_with_the_artifact() {
        let root = tmp_root("evidence-roundtrip");
        let store = ArtifactStore::at(root.join("store"));
        let dist = make_dist(&root, "toy", b"plugin bytes");
        add_evidence(&dist);

        let out = store.import(&dist, ArtifactSource::Published).unwrap();
        assert_eq!(out.record.sbom.as_deref(), Some(SBOM_FILE));
        assert_eq!(out.record.provenance.as_deref(), Some(PROVENANCE_FILE));
        let object = store.object_dir(out.record.digest_hex());
        let (sbom, provenance) = store.evidence(&out.record).unwrap();
        crate::verify_evidence_digest(&object, sbom.as_ref().unwrap()).unwrap();
        crate::verify_evidence_digest(&object, provenance.as_ref().unwrap()).unwrap();
        let sums = std::fs::read_to_string(object.join("SHA256SUMS").as_std_path()).unwrap();
        assert_eq!(sums.lines().count(), 3);

        let dest = root.join("handoff");
        let (_, written) = store.export(&out.record.digest, &dest).unwrap();
        assert_eq!(written.len(), 6);
        assert!(dest.join(SBOM_FILE).as_std_path().is_file());
        assert!(dest.join(PROVENANCE_FILE).as_std_path().is_file());

        let store2 = ArtifactStore::at(root.join("store2"));
        let imported = store2.import(&dest, ArtifactSource::Imported).unwrap();
        assert_eq!(imported.record.sbom_digest, out.record.sbom_digest);
        assert_eq!(
            imported.record.provenance_digest,
            out.record.provenance_digest
        );

        std::fs::remove_dir_all(root.as_std_path()).ok();
    }

    #[test]
    fn evidence_attaches_to_a_digest_already_stored_without_it() {
        // The downstream regression: a machine imported the artifact before
        // evidence existed, then re-imported the same bytes with sidecars. The
        // second import carries a different producer manifest (evidence
        // generation stamps `build` into it), and gating the attach on manifest
        // equality stranded the evidence with no repo-side cause.
        let root = tmp_root("evidence-late-attach");
        let store = ArtifactStore::at(root.join("store"));
        let dist = make_dist(&root, "toy", b"plugin bytes");

        let first = store.import(&dist, ArtifactSource::Imported).unwrap();
        assert!(first.record.sbom.is_none(), "no evidence on the first pass");
        assert!(first.evidence_attached.is_empty());

        add_evidence(&dist);
        let second = store.import(&dist, ArtifactSource::Imported).unwrap();
        assert!(second.already_present, "same bytes, same digest");
        assert_eq!(second.record.digest, first.record.digest);
        assert_eq!(
            second.evidence_attached,
            vec![SBOM_FILE.to_string(), PROVENANCE_FILE.to_string()],
            "sidecars must attach despite the differing producer manifest"
        );
        assert!(second.evidence_skipped.is_empty());
        assert_eq!(second.record.sbom.as_deref(), Some(SBOM_FILE));
        assert_eq!(second.record.provenance.as_deref(), Some(PROVENANCE_FILE));
        assert_eq!(
            second.record.source_identity.as_ref().unwrap().revision,
            "deadbeef",
            "subject-bound provenance enriches a legacy record's missing identity"
        );
        assert_eq!(
            second.record.dependency_identities[0].name, "onetbb",
            "the subject-bound SBOM enriches the exact dependency closure"
        );

        // The attach is durable: re-reading the store sees the evidence, and
        // the sidecars verify against the stored archive.
        let object = store.object_dir(second.record.digest_hex());
        let reread = store.resolve(&second.record.digest).unwrap();
        let (sbom, provenance) = store.evidence(&reread).unwrap();
        crate::verify_evidence_digest(&object, sbom.as_ref().unwrap()).unwrap();
        crate::verify_evidence_digest(&object, provenance.as_ref().unwrap()).unwrap();
        let sums = std::fs::read_to_string(object.join("SHA256SUMS").as_std_path()).unwrap();
        assert_eq!(sums.lines().count(), 3, "SHA256SUMS covers the sidecars");

        // A third import changes nothing and says so rather than staying quiet.
        let third = store.import(&dist, ArtifactSource::Imported).unwrap();
        assert!(third.evidence_attached.is_empty());
        assert_eq!(
            third.evidence_skipped,
            vec![SBOM_FILE.to_string(), PROVENANCE_FILE.to_string()]
        );

        std::fs::remove_dir_all(root.as_std_path()).ok();
    }

    #[test]
    fn provenance_alone_cannot_enrich_dependencies_in_a_differing_manifest() {
        let root = tmp_root("dependency-enrichment-evidence");
        let store = ArtifactStore::at(root.join("store"));
        let dist = make_dist(&root, "toy", b"plugin bytes");
        let first = store.import(&dist, ArtifactSource::Imported).unwrap();

        add_evidence(&dist);
        std::fs::remove_file(dist.join(SBOM_FILE).as_std_path()).unwrap();
        let error = store
            .import(&dist, ArtifactSource::Imported)
            .expect_err("source-only provenance must not bind dependency identities");
        assert_eq!(error.code(), "ARTIFACT_IDENTITY_EVIDENCE_INCOMPLETE");

        let reread = store.resolve(&first.record.digest).unwrap();
        assert!(reread.source_identity.is_none());
        assert!(reread.dependency_identities.is_empty());
        assert!(reread.provenance.is_none());
        std::fs::remove_dir_all(root.as_std_path()).ok();
    }

    #[test]
    fn same_digest_cannot_replace_an_exact_producer_identity() {
        let root = tmp_root("identity-conflict");
        let store = ArtifactStore::at(root.join("store"));
        let dist = make_dist(&root, "toy", b"plugin bytes");
        add_evidence(&dist);
        let first = store.import(&dist, ArtifactSource::Imported).unwrap();
        assert_eq!(
            first.record.source_identity.as_ref().unwrap().revision,
            "deadbeef"
        );

        let manifest_path = dist.join(MANIFEST_FILE);
        let mut manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(manifest_path.as_std_path()).unwrap()).unwrap();
        manifest["build"]["source"]["revision"] = serde_json::json!("substituted");
        crate::generate_evidence(&dist, &mut manifest).unwrap();
        std::fs::write(
            manifest_path.as_std_path(),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let error = store
            .import(&dist, ArtifactSource::Imported)
            .expect_err("one archive digest cannot replace its producer identity");
        assert_eq!(error.code(), "ARTIFACT_IDENTITY_CONFLICT");
        let reread = store.resolve(&first.record.digest).unwrap();
        assert_eq!(
            reread.source_identity.as_ref().unwrap().revision,
            "deadbeef"
        );
        std::fs::remove_dir_all(root.as_std_path()).ok();
    }

    #[test]
    fn same_digest_cannot_replace_openusd_verification_identity() {
        let root = tmp_root("verification-identity-conflict");
        let store = ArtifactStore::at(root.join("store"));
        let dist = make_runtime_verification_dist(&root);
        let first = store.import(&dist, ArtifactSource::Imported).unwrap();
        assert_eq!(
            first.record.openusd_verification.as_ref().unwrap().render,
            ost_platform::OpenUsdVerificationStatus::NotRun
        );

        let manifest_path = dist.join(MANIFEST_FILE);
        let mut manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(manifest_path.as_std_path()).unwrap()).unwrap();
        manifest["openusd_verification"]["render"] = serde_json::json!("passed");
        manifest["provenance"]["runtime_manifest"]["openusd_verification"]["render"] =
            serde_json::json!("passed");
        std::fs::write(
            manifest_path.as_std_path(),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let error = store
            .import(&dist, ArtifactSource::Imported)
            .expect_err("one archive digest cannot replace its verification identity");
        assert_eq!(error.code(), "ARTIFACT_IDENTITY_CONFLICT");
        let reread = store.resolve(&first.record.digest).unwrap();
        assert_eq!(
            reread.openusd_verification.as_ref().unwrap().render,
            ost_platform::OpenUsdVerificationStatus::NotRun
        );
        std::fs::remove_dir_all(root.as_std_path()).ok();
    }

    #[test]
    fn remove_drops_the_record_and_allows_a_fresh_import() {
        let root = tmp_root("artifact-rm");
        let store = ArtifactStore::at(root.join("store"));
        let dist = make_dist(&root, "toy", b"plugin bytes");

        let first = store.import(&dist, ArtifactSource::Imported).unwrap();
        let digest = first.record.digest.clone();
        let object = store.object_dir(first.record.digest_hex());
        assert!(object.as_std_path().is_dir());

        let removed = store.remove(&digest).unwrap();
        assert_eq!(removed.digest, digest);
        assert!(!object.as_std_path().exists(), "object directory is gone");
        assert!(store.list().unwrap().is_empty(), "index entry is gone");
        assert_eq!(
            store.resolve(&digest).unwrap_err().code(),
            "ARTIFACT_NOT_FOUND"
        );

        // Removing something that was never there is a clean precondition
        // error, not a panic or a silent success.
        assert_eq!(
            store.remove(&digest).unwrap_err().code(),
            "ARTIFACT_NOT_FOUND"
        );

        // The point of the reset: the re-import is a first import again, so
        // evidence added since the original import attaches normally.
        add_evidence(&dist);
        let again = store.import(&dist, ArtifactSource::Imported).unwrap();
        assert!(
            !again.already_present,
            "removal made room for a fresh import"
        );
        assert_eq!(again.record.digest, digest);
        assert_eq!(again.record.sbom.as_deref(), Some(SBOM_FILE));
        assert_eq!(
            again.evidence_attached,
            vec![SBOM_FILE.to_string(), PROVENANCE_FILE.to_string()]
        );

        std::fs::remove_dir_all(root.as_std_path()).ok();
    }

    #[test]
    fn import_rejects_an_sbom_that_does_not_bind_the_archive() {
        let root = tmp_root("evidence-tamper");
        let store = ArtifactStore::at(root.join("store"));
        let dist = make_dist(&root, "toy", b"plugin bytes");
        add_evidence(&dist);
        let sbom_path = dist.join(SBOM_FILE);
        let mut sbom: serde_json::Value =
            serde_json::from_slice(&std::fs::read(sbom_path.as_std_path()).unwrap()).unwrap();
        sbom["packages"][0]["checksums"][0]["checksumValue"] = "00".repeat(32).into();
        std::fs::write(
            sbom_path.as_std_path(),
            serde_json::to_string_pretty(&sbom).unwrap(),
        )
        .unwrap();

        let error = store
            .import(&dist, ArtifactSource::Imported)
            .expect_err("an unrelated SBOM must be refused");
        assert_eq!(error.code(), "ARTIFACT_SBOM_SUBJECT_MISMATCH");
        assert!(store.list().unwrap().is_empty());

        std::fs::remove_dir_all(root.as_std_path()).ok();
    }

    #[test]
    fn import_rejects_a_tampered_debug_sidecar() {
        let root = tmp_root("debug-tamper");
        let store = ArtifactStore::at(root.join("store"));
        let dist = make_dist(&root, "toy", b"plugin bytes");
        let debug_name = add_debug_archive(&dist, b"debug symbols");
        std::fs::write(dist.join(debug_name).as_std_path(), b"tampered").unwrap();

        let err = store
            .import(&dist, ArtifactSource::Published)
            .expect_err("tampered debug sidecar must be refused");
        assert_eq!(err.code(), "ARTIFACT_DIGEST_MISMATCH");
        assert!(store.list().unwrap().is_empty());

        std::fs::remove_dir_all(root.as_std_path()).ok();
    }

    /// One tar entry to write into a test archive.
    enum Entry<'a> {
        Reg(&'a str, &'a [u8]),
        /// A regular file packed with the execute bit (mode `0o755`).
        RegExec(&'a str, &'a [u8]),
        Sym(&'a str, &'a str),
    }

    /// Build a `tar.zst` at `archive` from `entries`, returning its digest.
    fn write_archive(archive: &Utf8Path, entries: &[Entry]) -> String {
        let out = File::create(archive.as_std_path()).unwrap();
        let enc = zstd::stream::write::Encoder::new(out, 3)
            .unwrap()
            .auto_finish();
        let mut tar = tar::Builder::new(enc);
        for e in entries {
            match e {
                Entry::Reg(path, bytes) => {
                    let mut h = tar::Header::new_gnu();
                    h.set_size(bytes.len() as u64);
                    h.set_mode(0o644);
                    h.set_cksum();
                    tar.append_data(&mut h, path, *bytes).unwrap();
                }
                Entry::RegExec(path, bytes) => {
                    let mut h = tar::Header::new_gnu();
                    h.set_size(bytes.len() as u64);
                    h.set_mode(0o755);
                    h.set_cksum();
                    tar.append_data(&mut h, path, *bytes).unwrap();
                }
                Entry::Sym(path, target) => {
                    let mut h = tar::Header::new_gnu();
                    h.set_entry_type(tar::EntryType::Symlink);
                    h.set_size(0);
                    h.set_mode(0o777);
                    tar.append_link(&mut h, path, target).unwrap();
                }
            }
        }
        tar.finish().unwrap();
        drop(tar);
        digest::sha256_hex(&std::fs::read(archive.as_std_path()).unwrap())
    }

    #[test]
    fn unsafe_symlink_target_classifies_safe_and_escaping() {
        // A relative, in-tree soname link is safe.
        assert!(unsafe_symlink_target("lib/libFoo.so", "libFoo.so.1").is_none());
        assert!(unsafe_symlink_target("lib/a/b.so", "../c/real.so").is_none());
        // Escapes and absolutes are rejected.
        assert!(unsafe_symlink_target("lib/leak", "/etc/hostname").is_some());
        assert!(unsafe_symlink_target("lib/leak", "../../secret").is_some());
        assert!(unsafe_symlink_target("lib/leak", "C:\\secret").is_some());
        assert!(unsafe_symlink_target("lib/leak", "").is_some());
        assert!(unsafe_symlink_target("lib/leak", "a\nb").is_some());
    }

    #[test]
    fn walk_archive_keeps_safe_symlink_and_flags_escaping() {
        let root = tmp_root("walk-symlink");
        let archive = root.join("a.tar.zst");
        write_archive(
            &archive,
            &[
                Entry::Reg("lib/libFoo.so.1.39.4", b"ELF"),
                Entry::Sym("lib/libFoo.so", "libFoo.so.1.39.4"),
                Entry::Sym("lib/leak", "../../../etc/passwd"),
            ],
        );

        let walk = walk_archive(&archive).unwrap();
        // The real lib and the safe link are hashed files; the escaping link is not.
        let link = walk
            .files
            .iter()
            .find(|f| f.path == "lib/libFoo.so")
            .expect("safe symlink is kept");
        assert_eq!(link.link_target.as_deref(), Some("libFoo.so.1.39.4"));
        assert_eq!(link.sha256, digest::sha256_hex(b"libFoo.so.1.39.4"));
        assert!(!walk.files.iter().any(|f| f.path == "lib/leak"));
        assert_eq!(walk.unsafe_entries.len(), 1);
        assert!(
            walk.unsafe_entries[0].contains("lib/leak"),
            "{:?}",
            walk.unsafe_entries
        );

        std::fs::remove_dir_all(root.as_std_path()).ok();
    }

    #[test]
    fn compare_flags_symlink_vs_regular_type_confusion() {
        // The archive holds a regular file whose bytes equal a target string; the
        // manifest claims a symlink with that target. Equal sha256/size must NOT
        // pass — `link_target` distinguishes them.
        let target = "libFoo.so.1";
        let actual = vec![ArchiveFile {
            path: "lib/x".into(),
            sha256: digest::sha256_hex(target.as_bytes()),
            size: target.len() as u64,
            link_target: None,
            executable: false,
        }];
        let expected = vec![crate::record::ManifestFile {
            path: "lib/x".into(),
            sha256: digest::sha256_hex(target.as_bytes()),
            size: target.len() as u64,
            link_target: Some(target.into()),
            executable: false,
        }];
        let cmp = compare_archive_files(&actual, &expected);
        assert!(!cmp.passed());
        assert_eq!(cmp.mismatched, vec!["lib/x".to_string()]);
    }

    #[test]
    fn walk_reads_executable_bit_and_verify_flags_a_stripped_tool() {
        let root = tmp_root("walk-exec");
        std::fs::create_dir_all(root.as_std_path()).unwrap();
        let archive = root.join("a.tar.zst");
        write_archive(
            &archive,
            &[
                Entry::RegExec("bin/usdcat", b"#!/bin/sh\n"),
                Entry::Reg("lib/data.txt", b"data"),
            ],
        );

        let walk = walk_archive(&archive).unwrap();
        let tool = walk.files.iter().find(|f| f.path == "bin/usdcat").unwrap();
        assert!(tool.executable, "the 0o755 entry is read as executable");
        let data = walk
            .files
            .iter()
            .find(|f| f.path == "lib/data.txt")
            .unwrap();
        assert!(!data.executable, "the 0o644 entry is not executable");

        // A manifest that claims the tool is NOT executable must not verify
        // against an archive whose tool is — the runnable invariant is part of
        // the per-file identity, not just content bytes.
        let expected = vec![
            crate::record::ManifestFile {
                path: "bin/usdcat".into(),
                sha256: tool.sha256.clone(),
                size: tool.size,
                link_target: None,
                executable: false,
            },
            crate::record::ManifestFile {
                path: "lib/data.txt".into(),
                sha256: data.sha256.clone(),
                size: data.size,
                link_target: None,
                executable: false,
            },
        ];
        let cmp = compare_archive_files(&walk.files, &expected);
        assert!(!cmp.passed());
        assert_eq!(cmp.mismatched, vec!["bin/usdcat".to_string()]);

        std::fs::remove_dir_all(root.as_std_path()).ok();
    }

    #[cfg(unix)]
    #[test]
    fn extract_recreates_safe_symlink_and_refuses_escaping() {
        // A dist dir whose archive carries a real lib + a safe soname symlink.
        let root = tmp_root("extract-symlink");
        let dist = root.join("dist");
        std::fs::create_dir_all(dist.as_std_path()).unwrap();
        let archive_name = "sym-0.1.0-target.tar.zst";
        let archive = dist.join(archive_name);
        let target = "libFoo.so.1.39.4";
        let dig = write_archive(
            &archive,
            &[
                Entry::Reg("lib/libFoo.so.1.39.4", b"ELF"),
                Entry::Sym("lib/libFoo.so", target),
            ],
        );
        let archive_bytes = std::fs::read(archive.as_std_path()).unwrap();
        let manifest = serde_json::json!({
            "schema": 1,
            "kind": "openstrata.plugin-bundle",
            "plugin": { "name": "sym", "version": "0.1.0", "kind": "usd-fileformat", "license": "Apache-2.0" },
            "target": "cy2026-linux-x86_64-gcc11-py313-usd",
            "archive": archive_name,
            "archive_digest": dig,
            "archive_size": archive_bytes.len(),
            "total_size": 3 + target.len(),
            "created_unix": 1_750_000_000,
            "provenance": { "profile": "usd", "runtime": { "id": "rt", "digest": "sha256:beef" }, "validation": { "passed": true } },
            "files": [
                { "path": "lib/libFoo.so.1.39.4", "sha256": digest::sha256_hex(b"ELF"), "size": 3 },
                { "path": "lib/libFoo.so", "sha256": digest::sha256_hex(target.as_bytes()), "size": target.len(), "link_target": target },
            ],
        });
        std::fs::write(
            dist.join(MANIFEST_FILE).as_std_path(),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let store = ArtifactStore::at(root.join("store"));
        let out = store.import(&dist, ArtifactSource::Published).unwrap();
        // verify agrees the packed symlink matches its manifest claim.
        assert!(store.verify(&out.record.digest).unwrap().passed());

        // extract recreates the symlink as a symlink, not a copied file.
        let dest = root.join("unpacked");
        store.extract(&out.record.digest, &dest).unwrap();
        let link = dest.join("lib/libFoo.so");
        let meta = std::fs::symlink_metadata(link.as_std_path()).unwrap();
        assert!(
            meta.file_type().is_symlink(),
            "extract must restore the link"
        );
        assert_eq!(
            std::fs::read_link(link.as_std_path()).unwrap(),
            std::path::Path::new("libFoo.so.1.39.4")
        );

        // An escaping symlink smuggled into the stored archive is refused before a
        // byte is unpacked, even though the archive digest matches its manifest.
        let root2 = tmp_root("extract-escape");
        let dist2 = root2.join("dist");
        std::fs::create_dir_all(dist2.as_std_path()).unwrap();
        let archive2 = dist2.join(archive_name);
        let target = "../../../etc/passwd";
        let dig = write_archive(
            &archive2,
            &[Entry::Reg("lib/real", b"x"), Entry::Sym("lib/leak", target)],
        );
        let manifest2 = serde_json::json!({
            "schema": 1,
            "kind": "openstrata.plugin-bundle",
            "plugin": { "name": "sym", "version": "0.1.0", "kind": "usd-fileformat", "license": "Apache-2.0" },
            "target": "cy2026-linux-x86_64-gcc11-py313-usd",
            "archive": archive_name,
            "archive_digest": digest::sha256_hex(&std::fs::read(archive2.as_std_path()).unwrap()),
            "archive_size": std::fs::metadata(archive2.as_std_path()).unwrap().len(),
            "total_size": 1,
            "created_unix": 1_750_000_000,
            "provenance": { "profile": "usd", "runtime": { "id": "rt", "digest": "sha256:beef" }, "validation": { "passed": true } },
            "files": [ { "path": "lib/real", "sha256": digest::sha256_hex(b"x"), "size": 1 } ],
        });
        assert_eq!(dig, manifest2["archive_digest"].as_str().unwrap());
        std::fs::write(
            dist2.join(MANIFEST_FILE).as_std_path(),
            serde_json::to_string_pretty(&manifest2).unwrap(),
        )
        .unwrap();
        let store2 = ArtifactStore::at(root2.join("store"));
        let out2 = store2.import(&dist2, ArtifactSource::Imported).unwrap();
        let err = store2
            .extract(&out2.record.digest, &root2.join("unpacked"))
            .expect_err("an escaping symlink must be refused before unpacking");
        assert!(err.to_string().contains("unsafe to extract"), "{err}");
        assert!(!root2.join("unpacked/lib").as_std_path().exists());

        std::fs::remove_dir_all(root.as_std_path()).ok();
        std::fs::remove_dir_all(root2.as_std_path()).ok();
    }
}
