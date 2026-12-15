//! Local repository identity shared by linked worktrees.
use sha2::{Digest, Sha256};
use std::path::Path;

pub fn key(path: &Path) -> std::io::Result<String> {
    let path = path.canonicalize()?;
    // Resolve gitfiles without running a subprocess for every imported project.
    for dir in path.ancestors() {
        let marker = dir.join(".git");
        if !marker.try_exists()? {
            continue;
        }
        let git = if marker.is_dir() {
            marker
        } else {
            let file = std::fs::read_to_string(marker)?;
            dir.join(file.trim_end().strip_prefix("gitdir: ").ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid gitfile")
            })?)
        };
        let common = if git.join("commondir").try_exists()? {
            git.join(std::fs::read_to_string(git.join("commondir"))?.trim_end())
        } else {
            git
        };
        return Ok(hash(&common.canonicalize()?));
    }
    Ok(hash(&path))
}

fn hash(path: &Path) -> String {
    format!("{:x}", Sha256::digest(path.as_os_str().as_encoded_bytes()))
}
