//! macOS profile with positive and denied local egress controls.
use crate::{files, process::Process};
use anyhow::{Context, Result, ensure};
use std::{collections::BTreeMap, path::Path, time::Duration};
use tokio_util::sync::CancellationToken;
pub fn profile(socks: u16, mcp: &[u16]) -> Result<String> {
    x402_treazury::qualification::contract::confinement_ports(socks, mcp.iter().copied())?;
    let mut result = format!(
        "(version 1)\n(allow default)\n(deny network*)\n(allow network-outbound (remote tcp \"localhost:{socks}\"))\n"
    );
    for port in mcp {
        result.push_str(&format!("(allow network-bind (local tcp \"localhost:{port}\"))\n(allow network-inbound (local tcp \"localhost:{port}\"))\n"));
    }
    Ok(result)
}
pub async fn qualify(runner: &Path, profile: &str, evidence: &Path) -> Result<serde_json::Value> {
    let signals = crate::process::StopSignals::install()?;
    qualify_with_cancel(runner, profile, evidence, signals.stop.clone(), None).await
}
pub async fn qualify_with_cancel(
    runner: &Path,
    profile: &str,
    evidence: &Path,
    stop: CancellationToken,
    deadline: Option<tokio::time::Instant>,
) -> Result<serde_json::Value> {
    ensure!(
        cfg!(target_os = "macos") && Path::new("/usr/bin/sandbox-exec").is_file(),
        "required macOS confinement is unavailable; refusing proxy-only qualification"
    );
    let probes = x402_treazury::network::QualificationProbes::start().await?;
    let mut args = vec!["egress-probe".into()];
    for (name, address) in &probes.addresses {
        args.push(format!("--{name}"));
        args.push(address.to_string());
    }
    for (label, confinement) in [("positive", None), ("denied", Some(profile))] {
        let process = Process::launch_confined(
            runner,
            &args,
            &BTreeMap::new(),
            evidence,
            65536,
            confinement,
            (&stop, deadline),
        )?;
        let output = process
            .wait(
                deadline.map_or(Duration::from_secs(15), |end| {
                    end.saturating_duration_since(tokio::time::Instant::now())
                        .min(Duration::from_secs(15))
                }),
                Duration::from_secs(5),
                stop.clone(),
            )
            .await?;
        files::publish(
            &evidence.join(format!("egress-{label}.stdout")),
            &output.stdout.bytes,
        )?;
        files::publish(
            &evidence.join(format!("egress-{label}.stderr")),
            &output.stderr.bytes,
        )?;
        files::publish(
            &evidence.join(format!("egress-{label}.process.json")),
            &serde_json::to_vec_pretty(&output)?,
        )?;
        if stop.is_cancelled() {
            return Err(crate::execution::incomplete("confinement probe cancelled"));
        }
        if deadline.is_some_and(|end| tokio::time::Instant::now() >= end) {
            return Err(crate::execution::incomplete(
                "confinement probe deadline exceeded",
            ));
        }
        ensure!(
            output.completed_in_time(),
            "{label} egress probe failed or lost output evidence"
        );
        let values: serde_json::Value = x402_treazury::config_io::parse_json(&output.stdout.bytes)?;
        ensure!(
            values
                .as_object()
                .context("probe result must be object")?
                .len()
                == 4,
            "missing/unexpected confinement probe outcomes"
        );
        for name in probes.addresses.keys() {
            ensure!(
                if label == "positive" {
                    values[name]["reached"] == true && values[name]["denied"] == false
                } else {
                    values[name]["reached"] == false && values[name]["denied"] == true
                },
                "{label} egress probe {name} did not establish the required outcome"
            );
        }
        // Yield until positive TCP accepts are observed; this is a bounded local
        // handshake check, not a proxy-connect failure used as proof of confinement.
        let until = tokio::time::Instant::now() + Duration::from_secs(1);
        while probes.counts().contains(&0) && tokio::time::Instant::now() < until {
            tokio::select! {
                _ = stop.cancelled() => return Err(crate::execution::incomplete("probe cancelled")),
                _ = tokio::time::sleep_until(deadline.unwrap_or(until).min(until)) => break,
                _ = tokio::time::sleep(Duration::from_millis(10)) => {}
            }
        }
        if stop.is_cancelled() {
            return Err(crate::execution::incomplete("probe cancelled"));
        }
        if deadline.is_some_and(|end| tokio::time::Instant::now() >= end) {
            return Err(crate::execution::incomplete(
                "confinement probe deadline exceeded",
            ));
        }
        ensure!(
            probes.counts() == [1, 1, 1, 1],
            "forbidden traffic reached local control listeners or positive controls were incomplete"
        );
    }
    let result = serde_json::json!({"status":"qualified","backend":"macos_sandbox_exec","positive_counts":probes.counts(),"denied_tcp_ipv4":true,"denied_tcp_ipv6":true,"denied_udp_ipv4":true,"denied_udp_ipv6":true,"inbound_mcp":"requires successful confined application startup and MCP exchange"});
    files::publish(
        &evidence.join("confinement.json"),
        &serde_json::to_vec_pretty(&result)?,
    )?;
    Ok(result)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn expired_outage_cannot_run_even_the_positive_probe() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let result = qualify_with_cancel(
            Path::new("/usr/bin/true"),
            &profile(19050, &[18000])?,
            dir.path(),
            CancellationToken::new(),
            Some(tokio::time::Instant::now()),
        )
        .await;
        assert!(crate::execution::is_incomplete(&result.unwrap_err()));
        assert!(std::fs::read_dir(dir.path())?.next().is_none());

        // Cancellation arriving while a probe process is running must also
        // classify as incomplete (exit 3) rather than a fatal error (exit 4).
        let probe = dir.path().join("slow-probe.sh");
        std::fs::write(&probe, "#!/bin/sh\nexec sleep 5\n")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o700))?;
        }
        let evidence = dir.path().join("cancelled-evidence");
        files::create_dir(&evidence)?;
        let stop = CancellationToken::new();
        let cancel = stop.clone();
        let stopper = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel.cancel();
        });
        let cancelled = qualify_with_cancel(
            &probe,
            &profile(19050, &[18000])?,
            &evidence,
            stop,
            Some(tokio::time::Instant::now() + Duration::from_secs(10)),
        )
        .await;
        stopper.await?;
        assert!(crate::execution::is_incomplete(&cancelled.unwrap_err()));
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn confined_launch_uses_the_generated_profile_after_evidence_changes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let text = profile(19050, &[18000])?;
        let evidence = dir.path().join("evidence");
        files::create_dir(&evidence)?;
        let path = evidence.join("client.sb");
        files::publish(&path, text.as_bytes())?;
        std::fs::write(&path, "invalid profile")?;
        for (policy, success) in [(text.as_str(), true), ("invalid profile", false)] {
            let child = Process::launch_confined(
                Path::new("/usr/bin/true"),
                &[],
                &BTreeMap::new(),
                &evidence,
                files::DOCUMENT_BYTES,
                Some(policy),
                (&CancellationToken::new(), None),
            )?;
            let result = child
                .wait(
                    Duration::from_secs(15),
                    Duration::from_secs(5),
                    CancellationToken::new(),
                )
                .await?;
            assert_eq!(result.reason, "exited");
            assert_eq!(result.success, success);
        }
        Ok(())
    }

    #[test]
    fn profile_only_allows_socks_egress_and_declared_inbound_ports() {
        let text = profile(19050, &[18000, 18001]).unwrap();
        assert_eq!(text.matches("network-outbound").count(), 1);
        assert!(text.contains("(deny network*)"));
        assert!(text.contains("(remote tcp \"localhost:19050\")"));
        assert!(text.contains("(local tcp \"localhost:18000\")"));
        assert!(!text.contains("network-outbound (remote tcp \"localhost:18000"));
        assert!(profile(0, &[]).is_err());
        assert!(profile(19050, &[19050]).is_err());
        assert!(profile(19050, &[18000, 18000]).is_err());
    }
}
