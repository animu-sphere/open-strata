// SPDX-License-Identifier: Apache-2.0
//! Optional evidence sidecars carried with an OpenStrata artifact.

use camino::Utf8Path;
use serde::{Deserialize, Serialize};

use ost_core::{digest, Category, Error, Result};
use ost_platform::ResolvedDependencyIdentity;

use crate::{ArtifactPolicy, PublisherIdentity};

pub const SBOM_FILE: &str = "sbom.spdx.json";
pub const PROVENANCE_FILE: &str = "provenance.intoto.jsonl";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceDigest {
    pub path: String,
    pub digest: String,
    pub size: u64,
}

impl EvidenceDigest {
    pub fn from_file(path: &Utf8Path, name: &str) -> Result<Self> {
        let bytes = std::fs::read(path.as_std_path())
            .map_err(|source| Error::io(path.to_string(), source))?;
        Ok(Self {
            path: name.to_string(),
            digest: digest::sha256_hex(&bytes),
            size: bytes.len() as u64,
        })
    }
}

/// Build metadata available on GitHub Actions. All fields are required so a
/// partial environment never produces provenance that looks authoritative.
pub fn github_build_metadata() -> Option<serde_json::Value> {
    let repository = nonempty_env("GITHUB_REPOSITORY")?;
    let revision = nonempty_env("GITHUB_SHA")?;
    let workflow_ref = nonempty_env("GITHUB_WORKFLOW_REF")?;
    let git_ref = nonempty_env("GITHUB_REF")?;
    let actor = nonempty_env("GITHUB_ACTOR")?;
    let event = nonempty_env("GITHUB_EVENT_NAME")?;
    let workflow_path = workflow_ref
        .strip_prefix(&format!("{repository}/"))?
        .split('@')
        .next()?
        .to_string();
    if !workflow_path.starts_with(".github/workflows/") {
        return None;
    }
    let builder_id = format!("https://github.com/{workflow_ref}");
    Some(serde_json::json!({
        "source": {
            "repository": repository,
            "revision": revision,
        },
        "builder": {
            "id": builder_id,
            "identity": {
                "repository": repository,
                "workflow_path": workflow_path,
                "git_ref": git_ref,
                "actor": actor,
                "event": event,
            }
        }
    }))
}

fn nonempty_env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|value| !value.is_empty())
}

/// Parse and validate build metadata supplied by a producer that is not GitHub
/// Actions.
///
/// Provenance was previously reachable only from a GitHub Actions environment,
/// which left every other producer — a build farm, a local release box, GitLab —
/// unable to emit any at all. This accepts the same document
/// [`github_build_metadata`] constructs, from a file.
///
/// The required-fields rule is the same one, and for the same reason: a partial
/// document must never produce provenance that *looks* authoritative. Each
/// required field is checked individually so the refusal names what is missing,
/// rather than rejecting the file as a whole.
pub fn parse_build_metadata(source: &str) -> Result<serde_json::Value> {
    let value: serde_json::Value = serde_json::from_str(source)
        .map_err(|error| Error::parse("build metadata", anyhow::Error::new(error)))?;

    for field in ["source.repository", "source.revision", "builder.id"] {
        let (parent, child) = field.split_once('.').expect("a dotted field path");
        let present = value
            .get(parent)
            .and_then(|value| value.get(child))
            .and_then(|value| value.as_str())
            .is_some_and(|value| !value.is_empty() && value == value.trim());
        if !present {
            return Err(Error::coded(
                "BUILD_METADATA_INCOMPLETE",
                Category::Validation,
                format!("build metadata is missing a non-empty '{field}'"),
            )
            .with_hint(
                "provenance names what produced an artifact; a document missing its source or \
                 builder cannot do that, and partial provenance is worse than none",
            ));
        }
    }

    // The builder's identity is what a verifier checks a signature against, so
    // an empty object here would be a builder that identifies nobody.
    let identity_populated = value
        .get("builder")
        .and_then(|builder| builder.get("identity"))
        .and_then(|identity| identity.as_object())
        .is_some_and(|identity| !identity.is_empty());
    if !identity_populated {
        return Err(Error::coded(
            "BUILD_METADATA_INCOMPLETE",
            Category::Validation,
            "build metadata is missing a non-empty 'builder.identity' object",
        )
        .with_hint(
            "describe the builder concretely — for a self-hosted producer that is typically \
             its host, pipeline and triggering ref",
        ));
    }

    if let Some(dependencies) = value.pointer("/dependencies") {
        validate_build_dependencies(dependencies)?;
    }

    if let Some(dependencies) = value.get("sdk_dependencies") {
        validate_build_dependencies(dependencies)?;
    }
    Ok(value)
}

fn validate_build_dependencies(value: &serde_json::Value) -> Result<()> {
    let values = value.as_array().ok_or_else(|| {
        Error::coded(
            "BUILD_METADATA_DEPENDENCY_INVALID",
            Category::Validation,
            "build metadata 'dependencies' must be an array",
        )
    })?;
    let mut names = std::collections::BTreeSet::new();
    for (index, value) in values.iter().enumerate() {
        let dependency: ResolvedDependencyIdentity = serde_json::from_value(value.clone())
            .map_err(|error| {
                Error::coded(
                    "BUILD_METADATA_DEPENDENCY_INVALID",
                    Category::Validation,
                    format!("build metadata dependency {index} is invalid: {error}"),
                )
            })?;
        if !dependency.is_verified() {
            return Err(Error::coded(
                "BUILD_METADATA_DEPENDENCY_INVALID",
                Category::Validation,
                format!(
                    "build metadata dependency {index} has a blank name, version, repository, or revision"
                ),
            ));
        }
        if !names.insert(dependency.name.clone()) {
            return Err(Error::coded(
                "BUILD_METADATA_DEPENDENCY_INVALID",
                Category::Validation,
                format!(
                    "build metadata dependencies repeat name '{}'",
                    dependency.name
                ),
            ));
        }
    }
    Ok(())
}

/// Generate the deterministic SPDX SBOM and, when complete GitHub build
/// metadata is available, SLSA/in-toto provenance. The artifact archive digest
/// remains the identity; evidence is attached alongside it.
pub fn generate_evidence(
    dist: &Utf8Path,
    manifest: &mut serde_json::Value,
) -> Result<Vec<EvidenceDigest>> {
    std::fs::create_dir_all(dist.as_std_path()).map_err(|e| Error::io(dist.to_string(), e))?;
    // Explicit build metadata wins: a producer that already recorded its
    // source/builder must not have it silently replaced by whatever CI
    // environment this process happens to run inside.
    if manifest.get("build").is_none() {
        if let Some(build) = github_build_metadata() {
            manifest["build"] = build;
        }
    }

    let sbom = spdx_document(manifest)?;
    write_json(&dist.join(SBOM_FILE), &sbom)?;
    let mut evidence = vec![EvidenceDigest::from_file(&dist.join(SBOM_FILE), SBOM_FILE)?];

    let provenance_path = dist.join(PROVENANCE_FILE);
    if manifest.get("build").is_some() {
        let provenance = provenance_statement(manifest)?;
        let line = serde_json::to_string(&provenance)
            .map_err(|source| Error::parse(PROVENANCE_FILE, anyhow::Error::new(source)))?;
        std::fs::write(provenance_path.as_std_path(), format!("{line}\n"))
            .map_err(|source| Error::io(provenance_path.to_string(), source))?;
        evidence.push(EvidenceDigest::from_file(
            &provenance_path,
            PROVENANCE_FILE,
        )?);
    } else if let Err(source) = std::fs::remove_file(provenance_path.as_std_path()) {
        if source.kind() != std::io::ErrorKind::NotFound {
            return Err(Error::io(provenance_path.to_string(), source));
        }
    }
    Ok(evidence)
}

fn spdx_document(manifest: &serde_json::Value) -> Result<serde_json::Value> {
    let digest = manifest_str(manifest, "archive_digest")?;
    let digest_hex = digest.strip_prefix("sha256:").unwrap_or(&digest);
    let name = manifest
        .pointer("/plugin/name")
        .or_else(|| manifest.get("name"))
        .and_then(|value| value.as_str())
        .unwrap_or("openstrata-artifact");
    let version = manifest
        .pointer("/plugin/version")
        .or_else(|| manifest.get("version"))
        .and_then(|value| value.as_str())
        .unwrap_or("unknown");
    let licenses = manifest
        .pointer("/plugin/license")
        .and_then(|value| value.as_str())
        .map(str::to_string)
        .or_else(|| {
            manifest
                .get("licenses")
                .and_then(|value| value.as_array())
                .map(|values| {
                    values
                        .iter()
                        .filter_map(|value| value.as_str())
                        .collect::<Vec<_>>()
                        .join(" AND ")
                })
        })
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "NOASSERTION".to_string());

    let files = manifest
        .get("files")
        .and_then(|value| value.as_array())
        .cloned()
        .unwrap_or_default();
    let spdx_files = files
        .iter()
        .enumerate()
        .filter_map(|(index, file)| {
            let path = file.get("path")?.as_str()?;
            let sha = file.get("sha256")?.as_str()?;
            Some(serde_json::json!({
                "SPDXID": format!("SPDXRef-File-{index:06}"),
                "fileName": path,
                "checksums": [{
                    "algorithm": "SHA256",
                    "checksumValue": sha.strip_prefix("sha256:").unwrap_or(sha),
                }],
                "licenseConcluded": "NOASSERTION",
                "copyrightText": "NOASSERTION",
            }))
        })
        .collect::<Vec<_>>();
    let relationships = spdx_files
        .iter()
        .filter_map(|file| file.get("SPDXID").and_then(|value| value.as_str()))
        .map(|id| {
            serde_json::json!({
                "spdxElementId": "SPDXRef-Package",
                "relationshipType": "CONTAINS",
                "relatedSpdxElement": id,
            })
        })
        .collect::<Vec<_>>();
    // Keep SDK inputs distinct from the managed build_usd.py closure,
    // which is independently checked against the runtime manifest.
    let dependency_packages = [("dependencies", "Dependency"), ("sdk_dependencies", "SDK")]
        .into_iter()
        .flat_map(|(key, kind)| {
            manifest["build"][key]
                .as_array()
                .into_iter()
                .flatten()
                .map(move |dependency| (kind, dependency))
        })
        .enumerate()
        .map(|(index, (kind, dependency))| {
            let license = dependency["name"]
                .as_str()
                .and_then(|name| manifest["package_licenses"][name].as_str())
                .unwrap_or("NOASSERTION");
            let mut package = serde_json::json!({
                "name": dependency["name"],
                "SPDXID": format!("SPDXRef-{kind}-{index:06}"),
                "versionInfo": dependency["version"],
                "downloadLocation": dependency["source"]["repository"],
                "filesAnalyzed": false,
                "licenseConcluded": "NOASSERTION",
                "licenseDeclared": license,
                "copyrightText": "NOASSERTION",
                "sourceInfo": format!(
                    "revision {}",
                    dependency["source"]["revision"].as_str().unwrap_or("unknown")
                ),
            });
            if let Some(digest) = dependency["archive_digest"]
                .as_str()
                .and_then(|value| value.strip_prefix("sha256:"))
            {
                package["checksums"] = serde_json::json!([{
                    "algorithm": "SHA256",
                    "checksumValue": digest,
                }]);
            }
            package
        })
        .collect::<Vec<_>>();
    let dependency_relationships = dependency_packages
        .iter()
        .filter_map(|package| {
            package
                .get("SPDXID")
                .and_then(|value| value.as_str())
                .map(|id| {
                    serde_json::json!({
                        "spdxElementId": "SPDXRef-Package",
                        "relationshipType": "DEPENDS_ON",
                        "relatedSpdxElement": id,
                    })
                })
        })
        .collect::<Vec<_>>();
    let mut packages = vec![serde_json::json!({
        "name": name,
        "SPDXID": "SPDXRef-Package",
        "versionInfo": version,
        "downloadLocation": "NOASSERTION",
        "filesAnalyzed": true,
        "licenseConcluded": "NOASSERTION",
        "licenseDeclared": licenses,
        "copyrightText": "NOASSERTION",
        "checksums": [{
            "algorithm": "SHA256",
            "checksumValue": digest_hex,
        }],
    })];
    packages.extend(dependency_packages);
    let mut relationships = relationships;
    relationships.extend(dependency_relationships);

    let mut document = serde_json::json!({
        "spdxVersion": "SPDX-2.3",
        "dataLicense": "CC0-1.0",
        "SPDXID": "SPDXRef-DOCUMENT",
        "name": format!("{name}-{version}"),
        "documentNamespace": format!("https://openstrata.dev/spdx/{digest_hex}"),
        "creationInfo": {
            "created": "1970-01-01T00:00:00Z",
            "creators": [format!("Tool: ost-{}", env!("CARGO_PKG_VERSION"))],
            "comment": "Timestamp is fixed for deterministic OpenStrata evidence; producer time remains in manifest.json.",
        },
        "packages": packages,
        "files": spdx_files,
        "relationships": relationships,
    });
    if let Some(extracted) = manifest.get("extracted_licenses") {
        document["hasExtractedLicensingInfos"] = extracted.clone();
    }
    Ok(document)
}

fn provenance_statement(manifest: &serde_json::Value) -> Result<serde_json::Value> {
    let archive = manifest_str(manifest, "archive")?;
    let digest = manifest_str(manifest, "archive_digest")?;
    let digest_hex = digest.strip_prefix("sha256:").unwrap_or(&digest);
    let build = manifest
        .get("build")
        .cloned()
        .ok_or_else(|| Error::validation("cannot generate provenance without build metadata"))?;
    let mut statement = serde_json::json!({
        "_type": "https://in-toto.io/Statement/v1",
        "subject": [{
            "name": archive,
            "digest": { "sha256": digest_hex },
        }],
        "predicateType": "https://slsa.dev/provenance/v1",
        "predicate": {
            "buildDefinition": {
                "buildType": "https://openstrata.dev/build/v1",
                "externalParameters": {
                    "source": build["source"],
                },
            },
            "runDetails": {
                "builder": build["builder"],
            },
        },
    });
    if manifest.get("kind").and_then(|v| v.as_str()) == Some(crate::COMPOSED_RUNTIME_KIND) {
        statement["predicate"]["buildDefinition"]["buildType"] =
            "https://openstrata.dev/runtime/compose/v1".into();
        statement["predicate"]["buildDefinition"]["externalParameters"]["runtime_digest"] =
            manifest["composition"]["runtime_digest"].clone();
        statement["predicate"]["buildDefinition"]["resolvedDependencies"] =
            composition_materials(manifest);
    }
    Ok(statement)
}

fn composition_materials(manifest: &serde_json::Value) -> serde_json::Value {
    serde_json::Value::Array(manifest.pointer("/build/dependencies").and_then(|v| v.as_array())
        .into_iter().flatten().map(|dependency| serde_json::json!({
            "name": dependency["name"],
            "uri": format!("urn:openstrata:artifact:{}", dependency["archive_digest"].as_str().unwrap_or_default()),
            "digest": {"sha256": dependency["archive_digest"].as_str().unwrap_or_default().strip_prefix("sha256:").unwrap_or_default()},
        })).collect())
}

fn manifest_str(manifest: &serde_json::Value, field: &str) -> Result<String> {
    manifest
        .get(field)
        .and_then(|value| value.as_str())
        .map(str::to_string)
        .ok_or_else(|| Error::validation(format!("producer manifest is missing '{field}'")))
}

fn write_json(path: &Utf8Path, value: &serde_json::Value) -> Result<()> {
    let json = serde_json::to_string_pretty(value)
        .map_err(|source| Error::parse(path.to_string(), anyhow::Error::new(source)))?;
    std::fs::write(path.as_std_path(), format!("{json}\n"))
        .map_err(|source| Error::io(path.to_string(), source))
}

/// Reconstruct an evidence descriptor from an artifact record's optional
/// path/digest/size triple. All three fields must be present together and the
/// path must be the fixed sidecar name; anything else fails closed.
pub(crate) fn record_evidence(
    path: Option<&str>,
    digest: Option<&str>,
    size: Option<u64>,
    label: &str,
    expected_path: &str,
) -> Result<Option<EvidenceDigest>> {
    match (path, digest, size) {
        (None, None, None) => Ok(None),
        (Some(path), Some(digest), Some(size)) if path == expected_path => {
            Ok(Some(EvidenceDigest {
                path: path.to_string(),
                digest: digest.to_string(),
                size,
            }))
        }
        (Some(path), Some(_), Some(_)) => Err(Error::coded(
            "ARTIFACT_EVIDENCE_INVALID",
            Category::Validation,
            format!("artifact record {label} path must be '{expected_path}', got '{path}'"),
        )),
        _ => Err(Error::coded(
            "ARTIFACT_EVIDENCE_INVALID",
            Category::Validation,
            format!("artifact record has incomplete {label} path/digest/size metadata"),
        )),
    }
}

pub fn verify_evidence_digest(root: &Utf8Path, evidence: &EvidenceDigest) -> Result<()> {
    let path = root.join(&evidence.path);
    let actual = EvidenceDigest::from_file(&path, &evidence.path)?;
    if actual.digest != evidence.digest || actual.size != evidence.size {
        return Err(Error::coded(
            "ARTIFACT_EVIDENCE_DIGEST_MISMATCH",
            Category::Validation,
            format!(
                "evidence '{}' hashes to {} ({} bytes), expected {} ({} bytes)",
                evidence.path, actual.digest, actual.size, evidence.digest, evidence.size
            ),
        ));
    }
    Ok(())
}

pub fn verify_sbom(
    path: &Utf8Path,
    artifact_digest: &str,
    dependencies: &[ResolvedDependencyIdentity],
) -> Result<()> {
    let document: serde_json::Value = serde_json::from_slice(
        &std::fs::read(path.as_std_path()).map_err(|source| Error::io(path.to_string(), source))?,
    )
    .map_err(|source| {
        Error::coded(
            "ARTIFACT_SBOM_INVALID",
            Category::Validation,
            format!("{SBOM_FILE} is not valid JSON: {source}"),
        )
    })?;
    if document.get("spdxVersion").and_then(|v| v.as_str()) != Some("SPDX-2.3") {
        return Err(Error::coded(
            "ARTIFACT_SBOM_INVALID",
            Category::Validation,
            format!("{SBOM_FILE} must be an SPDX-2.3 JSON document"),
        ));
    }
    let expected = artifact_digest
        .strip_prefix("sha256:")
        .unwrap_or(artifact_digest);
    let subject_matches = document
        .get("packages")
        .and_then(|value| value.as_array())
        .into_iter()
        .flatten()
        .flat_map(|package| {
            package
                .get("checksums")
                .and_then(|value| value.as_array())
                .into_iter()
                .flatten()
        })
        .any(|checksum| {
            checksum.get("algorithm").and_then(|v| v.as_str()) == Some("SHA256")
                && checksum.get("checksumValue").and_then(|v| v.as_str()) == Some(expected)
        });
    if !subject_matches {
        return Err(Error::coded(
            "ARTIFACT_SBOM_SUBJECT_MISMATCH",
            Category::Validation,
            format!("{SBOM_FILE} does not identify artifact digest {artifact_digest}"),
        ));
    }
    if !dependencies.is_empty() {
        let packages = document
            .get("packages")
            .and_then(|value| value.as_array())
            .expect("subject matching already required a package array");
        let declared = packages
            .iter()
            .filter(|package| {
                package
                    .get("SPDXID")
                    .and_then(|value| value.as_str())
                    .is_some_and(|id| id.starts_with("SPDXRef-Dependency-"))
            })
            .collect::<Vec<_>>();
        let matches = |dependency: &ResolvedDependencyIdentity| {
            let expected_source = format!("revision {}", dependency.source.revision);
            declared.iter().any(|package| {
                let archive_matches = dependency.archive_digest.as_deref().is_none_or(|digest| {
                    let expected = digest.strip_prefix("sha256:").unwrap_or(digest);
                    package
                        .get("checksums")
                        .and_then(|value| value.as_array())
                        .into_iter()
                        .flatten()
                        .any(|checksum| {
                            checksum.get("algorithm").and_then(|value| value.as_str())
                                == Some("SHA256")
                                && checksum
                                    .get("checksumValue")
                                    .and_then(|value| value.as_str())
                                    == Some(expected)
                        })
                });
                package.get("name").and_then(|value| value.as_str())
                    == Some(dependency.name.as_str())
                    && package.get("versionInfo").and_then(|value| value.as_str())
                        == Some(dependency.version.as_str())
                    && package
                        .get("downloadLocation")
                        .and_then(|value| value.as_str())
                        == Some(dependency.source.repository.as_str())
                    && package.get("sourceInfo").and_then(|value| value.as_str())
                        == Some(expected_source.as_str())
                    && archive_matches
            })
        };
        if declared.len() != dependencies.len() || dependencies.iter().any(|value| !matches(value))
        {
            return Err(Error::coded(
                "ARTIFACT_SBOM_DEPENDENCY_MISMATCH",
                Category::Validation,
                format!(
                    "{SBOM_FILE} dependency packages do not match the artifact's {} exact dependency identit{}",
                    dependencies.len(),
                    if dependencies.len() == 1 { "y" } else { "ies" }
                ),
            ));
        }
    }
    Ok(())
}

pub fn verify_provenance(
    path: &Utf8Path,
    manifest: &serde_json::Value,
    artifact_digest: &str,
    policy: Option<&ArtifactPolicy>,
) -> Result<Option<String>> {
    let source = std::fs::read_to_string(path.as_std_path())
        .map_err(|error| Error::io(path.to_string(), error))?;
    let statements = source
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str::<serde_json::Value>(line).map_err(|error| {
                Error::coded(
                    "ARTIFACT_PROVENANCE_INVALID",
                    Category::Validation,
                    format!("{PROVENANCE_FILE} contains invalid JSONL: {error}"),
                )
            })
        })
        .collect::<Result<Vec<_>>>()?;
    if statements.is_empty() {
        return Err(Error::coded(
            "ARTIFACT_PROVENANCE_INVALID",
            Category::Validation,
            format!("{PROVENANCE_FILE} contains no statements"),
        ));
    }
    let expected = artifact_digest
        .strip_prefix("sha256:")
        .unwrap_or(artifact_digest);
    let statement = statements
        .iter()
        .find(|statement| {
            statement
                .get("subject")
                .and_then(|value| value.as_array())
                .into_iter()
                .flatten()
                .any(|subject| {
                    subject.pointer("/digest/sha256").and_then(|v| v.as_str()) == Some(expected)
                })
        })
        .ok_or_else(|| {
            Error::coded(
                "ARTIFACT_PROVENANCE_SUBJECT_MISMATCH",
                Category::Validation,
                format!(
                    "{PROVENANCE_FILE} has no subject matching artifact digest {artifact_digest}"
                ),
            )
        })?;

    let required_source =
        |document: &serde_json::Value, pointer: &str, description: &str| -> Result<String> {
            document
                .pointer(pointer)
                .and_then(|value| value.as_str())
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .ok_or_else(|| {
                    Error::coded(
                        "ARTIFACT_PROVENANCE_SOURCE_MISMATCH",
                        Category::Validation,
                        format!("missing {description}"),
                    )
                })
        };
    if manifest.get("kind").and_then(|v| v.as_str()) == Some(crate::COMPOSED_RUNTIME_KIND)
        && (statement.pointer("/predicate/buildDefinition/resolvedDependencies")
            != Some(&composition_materials(manifest))
            || statement.pointer("/predicate/buildDefinition/externalParameters/runtime_digest")
                != manifest.pointer("/composition/runtime_digest"))
    {
        return Err(Error::coded(
            "ARTIFACT_PROVENANCE_SOURCE_MISMATCH",
            Category::Validation,
            "composition provenance does not bind the runtime identity and exact input artifacts",
        ));
    }
    let build_repository = required_source(
        manifest,
        "/build/source/repository",
        "manifest build.source.repository",
    )?;
    let build_revision = required_source(
        manifest,
        "/build/source/revision",
        "manifest build.source.revision",
    )?;
    let attested_repository = required_source(
        statement,
        "/predicate/buildDefinition/externalParameters/source/repository",
        "provenance source repository",
    )?;
    let attested_revision = required_source(
        statement,
        "/predicate/buildDefinition/externalParameters/source/revision",
        "provenance source revision",
    )?;
    if build_repository != attested_repository || build_revision != attested_revision {
        return Err(Error::coded(
            "ARTIFACT_PROVENANCE_SOURCE_MISMATCH",
            Category::Validation,
            "provenance source repository/revision does not match manifest build metadata",
        ));
    }

    let Some(policy) = policy else {
        return Ok(None);
    };
    let identity: PublisherIdentity = serde_json::from_value(
        statement
            .pointer("/predicate/runDetails/builder/identity")
            .cloned()
            .ok_or_else(|| {
                Error::coded(
                    "ARTIFACT_PROVENANCE_BUILDER_UNTRUSTED",
                    Category::Validation,
                    "provenance builder carries no publisher identity",
                )
            })?,
    )
    .map_err(|error| {
        Error::coded(
            "ARTIFACT_PROVENANCE_BUILDER_UNTRUSTED",
            Category::Validation,
            format!("provenance publisher identity is invalid: {error}"),
        )
    })?;
    let matched = policy
        .allowed_publishers
        .iter()
        .find(|publisher| publisher.matches(&identity))
        .ok_or_else(|| {
            Error::coded(
                "ARTIFACT_PROVENANCE_BUILDER_UNTRUSTED",
                Category::Validation,
                "provenance builder identity matches no allowed publisher policy",
            )
        })?;
    Ok(Some(matched.id.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AllowedPublisher, TrustLevel};

    /// A complete document from a producer that is not GitHub Actions.
    const SELF_HOSTED: &str = r#"{
      "source": { "repository": "git.example.com/team/renderer", "revision": "9f1c2a" },
      "builder": {
        "id": "https://build.example.com/pipelines/release",
        "identity": { "host": "builder-07", "pipeline": "release", "git_ref": "refs/tags/v2.1.0" }
      }
    }"#;

    #[test]
    fn self_hosted_build_metadata_is_accepted() {
        let value = parse_build_metadata(SELF_HOSTED).expect("a complete document is accepted");
        assert_eq!(
            value["source"]["repository"],
            "git.example.com/team/renderer"
        );
        assert_eq!(value["builder"]["identity"]["host"], "builder-07");
    }

    /// Partial provenance is worse than none: it looks authoritative while
    /// naming nothing. Each missing field must be refused by name.
    #[test]
    fn incomplete_build_metadata_is_refused_by_field() {
        for (missing, document) in [
            (
                "source.revision",
                r#"{"source":{"repository":"a/b"},"builder":{"id":"x","identity":{"host":"h"}}}"#,
            ),
            (
                "source.repository",
                r#"{"source":{"revision":"abc"},"builder":{"id":"x","identity":{"host":"h"}}}"#,
            ),
            (
                "builder.id",
                r#"{"source":{"repository":"a/b","revision":"abc"},"builder":{"identity":{"host":"h"}}}"#,
            ),
        ] {
            let error =
                parse_build_metadata(document).expect_err("an incomplete document must be refused");
            assert_eq!(error.code(), "BUILD_METADATA_INCOMPLETE");
            assert!(
                error.to_string().contains(missing),
                "the refusal must name the missing field '{missing}': {error}"
            );
        }
    }

    /// An empty value is not a value — a blank revision would produce provenance
    /// pointing at no commit at all.
    #[test]
    fn blank_build_metadata_fields_are_refused() {
        let document = r#"{"source":{"repository":"a/b","revision":"   "},"builder":{"id":"x","identity":{"host":"h"}}}"#;
        let error = parse_build_metadata(document).expect_err("a blank field is not a value");
        assert!(error.to_string().contains("source.revision"), "{error}");
    }

    /// A builder that identifies nobody cannot be verified against anything.
    #[test]
    fn empty_builder_identity_is_refused() {
        let document = r#"{"source":{"repository":"a/b","revision":"abc"},"builder":{"id":"x","identity":{}}}"#;
        let error = parse_build_metadata(document).expect_err("an empty identity is refused");
        assert_eq!(error.code(), "BUILD_METADATA_INCOMPLETE");
        assert!(error.to_string().contains("builder.identity"), "{error}");
    }

    #[test]
    fn build_metadata_dependencies_require_exact_unique_identities() {
        let mut value: serde_json::Value = serde_json::from_str(SELF_HOSTED).unwrap();
        value["dependencies"] = serde_json::json!([{
            "name": "onetbb",
            "version": "2022.1.0",
            "source": {
                "repository": "github.com/uxlfoundation/oneTBB",
                "revision": "v2022.1.0"
            }
        }]);
        parse_build_metadata(&serde_json::to_string(&value).unwrap()).unwrap();

        value["dependencies"][0]["source"]["revision"] = serde_json::json!("");
        let error = parse_build_metadata(&serde_json::to_string(&value).unwrap()).unwrap_err();
        assert_eq!(error.code(), "BUILD_METADATA_DEPENDENCY_INVALID");
        assert!(error.to_string().contains("blank"), "{error}");

        value["dependencies"] = serde_json::json!([
            {
                "name": "onetbb",
                "version": "2022.1.0",
                "source": { "repository": "oneTBB", "revision": "a" }
            },
            {
                "name": "onetbb",
                "version": "2022.2.0",
                "source": { "repository": "oneTBB", "revision": "b" }
            }
        ]);
        let error = parse_build_metadata(&serde_json::to_string(&value).unwrap()).unwrap_err();
        assert!(
            error.to_string().contains("repeat name 'onetbb'"),
            "{error}"
        );
    }

    /// Supplied metadata has to reach the provenance statement, or the flag
    /// would validate a document it then ignored.
    #[test]
    fn supplied_metadata_produces_provenance() {
        let mut manifest = manifest();
        manifest["build"] = parse_build_metadata(SELF_HOSTED).unwrap();
        let statement = provenance_statement(&manifest).expect("provenance is generated");
        assert_eq!(
            statement["predicate"]["buildDefinition"]["externalParameters"]["source"]["revision"],
            "9f1c2a"
        );
        assert_eq!(
            statement["predicate"]["runDetails"]["builder"]["id"],
            "https://build.example.com/pipelines/release"
        );
    }

    fn manifest() -> serde_json::Value {
        serde_json::json!({
            "schema": 1,
            "name": "toy",
            "version": "1.0.0",
            "archive": "toy.tar.zst",
            "archive_digest": format!("sha256:{}", "ab".repeat(32)),
            "files": [{ "path": "lib/toy.so", "sha256": format!("sha256:{}", "cd".repeat(32)), "size": 3 }],
            "build": {
                "source": { "repository": "owner/repo", "revision": "deadbeef" },
                "dependencies": [{
                    "name": "onetbb",
                    "version": "2022.1.0",
                    "source": {
                        "repository": "github.com/uxlfoundation/oneTBB",
                        "revision": "v2022.1.0"
                    },
                    "archive_digest": format!("sha256:{}", "ef".repeat(32))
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
            }
        })
    }

    #[test]
    fn sdk_licenses_are_declared_separately_from_managed_build_dependencies() {
        let mut input = manifest();
        input["build"]["sdk_dependencies"] = serde_json::json!([{
            "name": "shaderc", "version": "abc123",
            "source": {"repository":"https://github.com/google/shaderc", "revision":"abc123"}
        }]);
        input["package_licenses"] = serde_json::json!({"shaderc":"LicenseRef-example"});
        input["extracted_licenses"] =
            serde_json::json!([{"licenseId":"LicenseRef-example", "extractedText":"terms"}]);
        let document = spdx_document(&input).unwrap();
        assert_eq!(document["packages"][1]["licenseDeclared"], "NOASSERTION");
        let sdk = &document["packages"][2];
        assert_eq!(sdk["SPDXID"], "SPDXRef-SDK-000001");
        assert_eq!(sdk["versionInfo"], "abc123");
        assert_eq!(
            sdk["licenseDeclared"],
            document["hasExtractedLicensingInfos"][0]["licenseId"]
        );
    }

    #[test]
    fn generated_evidence_binds_sbom_and_provenance_to_the_archive() {
        let root = camino::Utf8PathBuf::from_path_buf(std::env::temp_dir())
            .unwrap()
            .join(format!("ost-evidence-{}", std::process::id()));
        std::fs::create_dir_all(root.as_std_path()).unwrap();
        let mut manifest = manifest();
        let evidence = generate_evidence(&root, &mut manifest).unwrap();
        assert_eq!(evidence.len(), 2);
        let dependencies = manifest["build"]["dependencies"]
            .as_array()
            .unwrap()
            .iter()
            .cloned()
            .map(serde_json::from_value)
            .collect::<std::result::Result<Vec<ResolvedDependencyIdentity>, _>>()
            .unwrap();
        verify_sbom(
            &root.join(SBOM_FILE),
            manifest["archive_digest"].as_str().unwrap(),
            &dependencies,
        )
        .unwrap();
        verify_provenance(
            &root.join(PROVENANCE_FILE),
            &manifest,
            manifest["archive_digest"].as_str().unwrap(),
            None,
        )
        .unwrap();
        let mut sbom: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.join(SBOM_FILE).as_std_path()).unwrap())
                .unwrap();
        assert!(sbom["packages"].as_array().unwrap().iter().any(|package| {
            package["name"] == "onetbb"
                && package["versionInfo"] == "2022.1.0"
                && package["sourceInfo"] == "revision v2022.1.0"
                && package["checksums"][0]["algorithm"] == "SHA256"
                && package["checksums"][0]["checksumValue"] == "ef".repeat(32)
        }));
        assert!(sbom["relationships"]
            .as_array()
            .unwrap()
            .iter()
            .any(|relationship| relationship["relationshipType"] == "DEPENDS_ON"));
        sbom["packages"][1]["checksums"][0]["checksumValue"] = serde_json::json!("00".repeat(32));
        write_json(&root.join(SBOM_FILE), &sbom).unwrap();
        let error = verify_sbom(
            &root.join(SBOM_FILE),
            manifest["archive_digest"].as_str().unwrap(),
            &dependencies,
        )
        .unwrap_err();
        assert_eq!(error.code(), "ARTIFACT_SBOM_DEPENDENCY_MISMATCH");
        std::fs::remove_dir_all(root.as_std_path()).ok();
    }

    #[test]
    fn provenance_requires_the_manifest_source_and_an_allowed_builder() {
        let root = camino::Utf8PathBuf::from_path_buf(std::env::temp_dir())
            .unwrap()
            .join(format!("ost-provenance-policy-{}", std::process::id()));
        std::fs::create_dir_all(root.as_std_path()).unwrap();
        let mut manifest = manifest();
        generate_evidence(&root, &mut manifest).unwrap();
        let policy = ArtifactPolicy {
            schema: 1,
            minimum_trust: TrustLevel::Local,
            protected_namespaces: Vec::new(),
            allowed_publishers: vec![AllowedPublisher {
                id: "release".into(),
                trust: TrustLevel::Trusted,
                repository: "owner/repo".into(),
                workflow_path: ".github/workflows/release.yml".into(),
                git_refs: vec!["refs/tags/*".into()],
                actors: vec!["release-bot".into()],
                events: vec!["push".into()],
            }],
        };
        let digest = manifest["archive_digest"].as_str().unwrap();
        assert_eq!(
            verify_provenance(
                &root.join(PROVENANCE_FILE),
                &manifest,
                digest,
                Some(&policy),
            )
            .unwrap()
            .as_deref(),
            Some("release")
        );

        let mut wrong_builder = policy.clone();
        wrong_builder.allowed_publishers[0].repository = "someone/else".into();
        let error = verify_provenance(
            &root.join(PROVENANCE_FILE),
            &manifest,
            digest,
            Some(&wrong_builder),
        )
        .expect_err("an unapproved builder must be refused");
        assert_eq!(error.code(), "ARTIFACT_PROVENANCE_BUILDER_UNTRUSTED");

        let mut wrong_source = manifest.clone();
        wrong_source["build"]["source"]["revision"] = "different".into();
        let error = verify_provenance(&root.join(PROVENANCE_FILE), &wrong_source, digest, None)
            .expect_err("provenance for a different revision must be refused");
        assert_eq!(error.code(), "ARTIFACT_PROVENANCE_SOURCE_MISMATCH");

        std::fs::remove_dir_all(root.as_std_path()).ok();
    }
}
