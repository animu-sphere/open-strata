// SPDX-License-Identifier: Apache-2.0
//! Compare installed files with their verified archive entries.

use camino::Utf8Path;
use ost_artifact::ManifestFile;
use ost_core::{digest, Error, Result};
use std::fs;

pub(super) fn observed_file(
    path: &Utf8Path,
    relative: String,
    expected_executable: bool,
) -> Result<ManifestFile> {
    let metadata = fs::symlink_metadata(path).map_err(|e| Error::io(path.to_string(), e))?;
    let (sha256, size, link_target) = if metadata.file_type().is_symlink() {
        let target = fs::read_link(path).map_err(|e| Error::io(path.to_string(), e))?;
        let target = target
            .to_str()
            .ok_or_else(|| Error::validation(format!("non-UTF8 symlink at {path}")))?
            .to_owned();
        (
            digest::sha256_hex(target.as_bytes()),
            target.len() as u64,
            Some(target),
        )
    } else {
        let mut file = fs::File::open(path).map_err(|e| Error::io(path.to_string(), e))?;
        let (digest, size) =
            digest::sha256_hex_reader(&mut file).map_err(|e| Error::io(path.to_string(), e))?;
        (digest, size, None)
    };
    // NTFS does not retain the Unix executable bit; archive verification has
    // already checked it, and exports restore it from the locked file contract.
    #[cfg(not(unix))]
    let executable = expected_executable;
    #[cfg(unix)]
    let executable = {
        use std::os::unix::fs::PermissionsExt;
        let _ = expected_executable;
        link_target.is_none() && metadata.permissions().mode() & 0o111 != 0
    };
    Ok(ManifestFile {
        path: relative,
        sha256,
        size,
        link_target,
        executable,
    })
}
