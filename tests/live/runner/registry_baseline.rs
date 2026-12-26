use super::*;
use std::collections::BTreeMap;
pub(super) fn capture(state: &Path, treasury: &str) -> Result<(files::Ownership, Value)> {
    let owner = files::lock(&state.join("owner.lock"))?;
    let mut snapshot = serde_json::to_value(x402_treazury::rotation::store::qualification_state_owned(state, &owner, x402_treazury::rotation::store::ExpectedIdentity::MustMatch(treasury))?)?;

    let mut hashes = BTreeMap::new();
    let mut locks = vec![];
    legacy(state, state, 0, &mut hashes, &mut locks)?;
    snapshot["legacy_file_hashes"] = serde_json::to_value(hashes)?;
    snapshot["meaning"] = json!("immutable historical baseline, not new spending authority");
    Ok((owner, snapshot))
}
fn record_baseline_file(
    root: &Path,
    path: &Path,
    hashes: &mut BTreeMap<String, String>,
) -> Result<()> {
    ensure!(hashes.len() < 256, "baseline exceeds 256 evidence files");
    hashes.insert(
        path.strip_prefix(root)?.to_string_lossy().into_owned(),
        files::hash_private(path)?,
    );
    // Journals affect a SQLite baseline too; never treat the main file hash as complete.
    if path.extension().is_some_and(|x| x == "sqlite") {
        for suffix in ["-wal", "-shm", "-journal"] {
            let sidecar = PathBuf::from(format!("{}{suffix}", path.display()));
            if sidecar.try_exists()? || sidecar.is_symlink() {
                ensure!(
                    hashes.len() < 256,
                    "baseline exceeds 256 evidence files including SQLite sidecars"
                );
                hashes.insert(
                    sidecar.strip_prefix(root)?.to_string_lossy().into_owned(),
                    files::hash_private(&sidecar)?,
                );
            }
        }
    }
    Ok(())
}

fn legacy(
    root: &Path,
    dir: &Path,
    depth: usize,
    hashes: &mut BTreeMap<String, String>,
    locks: &mut Vec<files::Ownership>,
) -> Result<()> {
    ensure!(depth <= 8, "baseline directory traversal exceeds depth 8");
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path == root.join("live-integration") {
            continue;
        }
        let metadata = std::fs::symlink_metadata(&path)?;
        ensure!(
            !metadata.file_type().is_symlink(),
            "baseline refuses symlink: {}",
            path.display()
        );
        if metadata.is_dir() {
            files::directory(&path)?;
            let owner = path.join("owner.lock");
            if owner.try_exists()? {
                locks.push(files::lock(&owner)?);
            }
            legacy(root, &path, depth + 1, hashes, locks)?;
        } else if path
            .extension()
            .is_some_and(|x| matches!(x.to_str(), Some("sqlite" | "json" | "jsonl" | "toml")))
        {
            record_baseline_file(root, &path, hashes)?;
        }
    }
    Ok(())
}
