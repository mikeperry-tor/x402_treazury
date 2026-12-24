use super::{
    files,
    manifest::Manifest,
    planner::{self, Plan},
    registry::Pins,
};
use anyhow::{Context, Result, ensure};
use std::{path::Path, process::Command};
pub struct Inputs {
    pub plan: Plan,
    pub pins: Pins,
    pub deployment: x402_treazury::deployment::MetaConfig,
}

pub async fn prepare_direct(input: &Manifest, state: &Path) -> Result<()> {
    let signals = crate::process::StopSignals::install()?;
    let mut registry = crate::registry::Registry::open(state, false)?;
    let inputs = collect(input, state).await?;
    let (plan, pins) =
        collect_catalogs_confined(input, inputs, None, signals.stop.clone()).await?;
    registry.prepare_with_stop(&plan, &pins, &signals.stop)?;
    let report = registry.report(Some(&input.run_id), crate::execution::now()?)?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

/// No executable is launched, no catalog/network/secret is read.
pub async fn collect(manifest: &Manifest, state: &Path) -> Result<Inputs> {
    let loaded =
        x402_treazury::deployment::Deployment::qualification_inputs(&manifest.deployment).await?;
    let plan = planner::compile(manifest, &loaded)?;
    let (deployment, config) = loaded.into_parts();
    let configured = &deployment
        .treasury
        .as_ref()
        .context("preparation requires an existing treasury state reference")?
        .state_dir;
    ensure!(
        configured.canonicalize()? == state.canonicalize()?,
        "registry state does not match deployment treasury path"
    );
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
    let revision = git(repo, &["rev-parse", "HEAD"])?;
    let dirty = git(repo, &["status", "--porcelain", "--untracked-files=normal"])?;
    let pins = Pins {
        binary_sha256: files::Executable::load(&manifest.binary)?.digest,
        cargo_lock_sha256: files::hash_file(&repo.join("Cargo.lock"))?,
        source_revision: String::from_utf8(revision)?.trim().to_owned(),
        source_dirty: !dirty.is_empty(),
        resolved_config: config,
        qualification: "configuration_only".into(),
        catalogs: None,
    };
    Ok(Inputs { plan, pins, deployment })
}

fn git(repo: &Path, args: &[&str]) -> Result<Vec<u8>> {
    use std::io::Read;
    use std::process::Stdio;
    let mut child = Command::new("git")
        .args(args)
        .current_dir(repo)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut out = Vec::new();
    let read = child
        .stdout
        .take()
        .context("missing git stdout")?
        .take(files::DOCUMENT_BYTES as u64 + 1)
        .read_to_end(&mut out);
    if read.is_err() || out.len() > files::DOCUMENT_BYTES {
        let _ = child.kill();
        let _ = child.wait();
        read?;
        anyhow::bail!("git evidence exceeds {} byte limit", files::DOCUMENT_BYTES);
    }
    ensure!(child.wait()?.success(), "cannot record checkout evidence");
    Ok(out)
}

#[path = "preparation_catalogs.rs"]
mod catalogs;
pub use catalogs::{VerifiedBundle, CatalogPins, collect_catalogs_confined};
#[cfg(test)]
pub use catalogs::collect_catalogs;
