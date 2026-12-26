//! Owned child handles, bounded private evidence, EOF shutdown and bounded reaping.
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    path::Path,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, ChildStdin},
    task::JoinHandle,
    time::Instant,
};
use tokio_util::sync::CancellationToken;

/// Install before starting any children, including Tor/bootstrap inspectors.
/// Dropping the scope aborts the signal watcher.
pub struct StopSignals {
    pub stop: CancellationToken,
    task: JoinHandle<()>,
}
impl StopSignals {
    pub fn install() -> Result<Self> {
        let stop = CancellationToken::new();
        let signal_stop = stop.clone();
        #[cfg(unix)]
        let task = {
            let mut interrupt =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
            let mut terminate =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
            tokio::spawn(async move {
                tokio::select! {_ = interrupt.recv()=>{}, _ = terminate.recv()=>{}}
                cancel_with_diagnostic(
                    &signal_stop,
                    None,
                    std::io::stderr(),
                    format_args!(
                        "qualification interrupted. Draining owned children and retaining incomplete evidence"
                    ),
                );
            })
        };
        #[cfg(not(unix))]
        let task = tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            signal_stop.cancel();
        });
        Ok(Self { stop, task })
    }
}
impl Drop for StopSignals {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(crate) fn cancel_with_diagnostic(
    stop: &CancellationToken,
    fault: Option<&CancellationToken>,
    writer: impl std::io::Write,
    diagnostic: std::fmt::Arguments<'_>,
) {
    stop.cancel();
    if let Some(fault) = fault {
        fault.cancel();
    }
    write_diagnostic(writer, diagnostic);
}

fn write_diagnostic(mut writer: impl std::io::Write, diagnostic: impl std::fmt::Display) {
    let _ = writeln!(writer, "{diagnostic}");
}

#[derive(Clone, Default, Serialize)]
pub struct Output {
    pub bytes: Vec<u8>,
    pub limit_exceeded: bool,
    pub read_error: bool,
    pub pipe_incomplete: bool,
}
#[derive(Serialize)]
pub struct Evidence {
    pub pid: u32,
    pub exit_code: Option<i32>,
    pub success: bool,
    pub forced_kill: bool,
    pub reason: String,
    pub stdout: Output,
    pub stderr: Output,
}
impl Evidence {
    /// Finite commands must finish before cleanup begins. Long-running
    /// services use a deliberate shutdown reason instead.
    pub fn completed_in_time(&self) -> bool {
        self.reason == "exited" && self.success && !self.forced_kill && self.valid_output()
    }

    pub fn valid_output(&self) -> bool {
        [&self.stdout, &self.stderr]
            .iter()
            .all(|o| !o.limit_exceeded && !o.read_error && !o.pipe_incomplete)
    }
}

// Metadata only: captured child output may contain credentials or wallet data.
fn output_diagnostic(output: &Output, collector_finished: bool) -> String {
    format!(
        "captured_bytes={} limit_exceeded={} read_error={} pipe_incomplete={} collector_finished={collector_finished}",
        output.bytes.len(),
        output.limit_exceeded,
        output.read_error,
        output.pipe_incomplete
    )
}
pub struct Process {
    child: Child,
    stdin: Option<ChildStdin>,
    pid: u32,
    pub fault: CancellationToken,
    output: [(Arc<Mutex<Output>>, JoinHandle<()>); 2],
}

/// Own a process across a cancellable restart/drain await. The cleanup task is
/// retained here, so dropping a waiter does not drop (and kill) the owned child.
/// The supervisor must await `finish_shutdown` outside its cancellation select.
pub struct ProcessSlot {
    running: Option<Process>,
    draining: Option<JoinHandle<Result<Evidence>>>,
}
impl ProcessSlot {
    pub fn new(process: Process) -> Self {
        Self {
            running: Some(process),
            draining: None,
        }
    }
    pub fn running(&mut self) -> Result<&mut Process> {
        self.running
            .as_mut()
            .context("application is draining or stopped; dispatch refused")
    }
    pub fn begin_shutdown(&mut self, reason: &str, cleanup: Duration) -> Result<()> {
        ensure!(
            !cleanup.is_zero() && cleanup <= Duration::from_secs(86400),
            "invalid child cleanup deadline"
        );
        if self.draining.is_some() {
            return Ok(()); // retain the original reason, deadline and child handle
        }
        let process = self.running.take().context("application already stopped")?;
        let reason = reason.to_owned();
        self.draining = Some(tokio::spawn(async move {
            process.shutdown(&reason, cleanup).await
        }));
        Ok(())
    }
    pub async fn finish_shutdown(&mut self) -> Result<Evidence> {
        let result = self
            .draining
            .as_mut()
            .context("application shutdown not started")?
            .await;
        self.draining.take();
        if let Err(error) = &result {
            diagnostic!(
                "child cleanup owner failed: cancelled={} panicked={}; accepted work must remain uncertain",
                error.is_cancelled(),
                error.is_panic()
            );
        }
        result.context("application cleanup task failed")?
    }
}
impl Process {
    #[cfg(test)]
    pub(crate) fn pid(&self) -> u32 {
        self.pid
    }
    pub fn launch_confined(
        binary: &Path,
        args: &[String],
        env: &BTreeMap<String, String>,
        cwd: &Path,
        limit: usize,
        profile: Option<&str>,
        window: (&CancellationToken, Option<Instant>),
    ) -> Result<Self> {
        if let Some(profile) = profile {
            ensure!(
                cfg!(target_os = "macos"),
                "macOS confinement is unavailable on this platform"
            );
            let mut wrapped = vec![
                "-p".into(),
                profile.into(),
                binary.to_str().context("binary path must be UTF8")?.into(),
            ];
            wrapped.extend_from_slice(args);
            Self::launch(
                Path::new("/usr/bin/sandbox-exec"),
                &wrapped,
                env,
                cwd,
                limit,
                window,
            )
        } else {
            Self::launch(binary, args, env, cwd, limit, window)
        }
    }
    pub fn launch(
        binary: &Path,
        args: &[String],
        env: &BTreeMap<String, String>,
        cwd: &Path,
        limit: usize,
        (stop, deadline): (&CancellationToken, Option<Instant>),
    ) -> Result<Self> {
        ensure!(
            (1..=super::files::CATALOG_BYTES).contains(&limit),
            "child output limit must be 1..{} bytes per stream",
            super::files::CATALOG_BYTES
        );
        let mut command = tokio::process::Command::new(binary);
        command
            .args(args)
            .env_clear()
            .envs(env)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if stop.is_cancelled() {
            return Err(crate::execution::incomplete("child launch cancelled"));
        }
        if deadline.is_some_and(|end| Instant::now() >= end) {
            return Err(crate::execution::incomplete("child launch deadline exceeded"));
        }
        let mut child = command.spawn().context("cannot start pinned child")?;
        let pid = child.id().context("child PID missing")?;
        let stdin = child.stdin.take();
        let fault = CancellationToken::new();
        let out = capture(
            child.stdout.take().context("child stdout missing")?,
            limit,
            "stdout",
            fault.clone(),
            stop.clone(),
        );
        let err = capture(
            child.stderr.take().context("child stderr missing")?,
            limit,
            "stderr",
            fault.clone(),
            stop.clone(),
        );
        Ok(Self {
            child,
            stdin,
            pid,
            fault,
            output: [out, err],
        })
    }
    pub fn exited(&mut self) -> Result<bool> {
        Ok(self.child.try_wait()?.is_some())
    }
    pub async fn wait(
        self,
        timeout: Duration,
        cleanup: Duration,
        stop: CancellationToken,
    ) -> Result<Evidence> {
        self.wait_until(Instant::now() + timeout, cleanup, stop)
            .await
    }
    pub async fn wait_with_input(
        mut self,
        input: &[u8],
        timeout: Duration,
        cleanup: Duration,
        stop: CancellationToken,
    ) -> Result<Evidence> {
        use tokio::io::AsyncWriteExt;
        enum InputOutcome {
            Sent,
            BrokenPipe,
            Failed(anyhow::Error),
        }
        let deadline = Instant::now() + timeout;
        let mut pipe = self.stdin.take().context("observer input pipe missing")?;
        let sent = tokio::select! {
            biased;
            _ = self.fault.cancelled() => InputOutcome::Failed(anyhow::anyhow!("observer output failure")),
            _ = stop.cancelled() => InputOutcome::Failed(anyhow::anyhow!("observer cancelled")),
            _ = tokio::time::sleep_until(deadline) => InputOutcome::Failed(anyhow::anyhow!("observer deadline reached")),
            result = pipe.write_all(input) => match result {
                Ok(()) => InputOutcome::Sent,
                Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {
                    InputOutcome::BrokenPipe
                }
                Err(error) => InputOutcome::Failed(anyhow::Error::new(error).context("observer input failed")),
            },
        };
        drop(pipe);
        match sent {
            InputOutcome::Sent => self.wait_until(deadline, cleanup, stop).await,
            // Return captured diagnostics when the child exits before reading stdin;
            // `reason == "input_failure"` still makes `completed_in_time()` false.
            InputOutcome::BrokenPipe => self.shutdown("input_failure", cleanup).await,
            InputOutcome::Failed(error) => {
                self.shutdown("input_failure", cleanup).await?;
                Err(error)
            }
        }
    }

    pub async fn wait_until(
        mut self,
        deadline: Instant,
        cleanup: Duration,
        stop: CancellationToken,
    ) -> Result<Evidence> {
        let reason = tokio::select! {
            biased;
            _ = self.fault.cancelled() => "output_failure",
            _ = stop.cancelled() => "cancelled",
            _ = tokio::time::sleep_until(deadline) => "deadline",
            result = self.child.wait() => {
                result?;
                if Instant::now() < deadline { "exited" } else { "deadline" }
            },
        };
        self.shutdown(reason, cleanup).await
    }
    pub async fn shutdown(self, reason: &str, cleanup: Duration) -> Result<Evidence> {
        self.shutdown_with_writer(reason, cleanup, std::io::stderr())
            .await
    }

    async fn shutdown_with_writer(
        mut self,
        reason: &str,
        cleanup: Duration,
        mut writer: impl std::io::Write,
    ) -> Result<Evidence> {
        ensure!(
            !cleanup.is_zero() && cleanup <= Duration::from_secs(86400),
            "invalid child cleanup deadline"
        );
        // EOF is the production child's normal drain request. Never signal an arbitrary stored PID.
        let eof_requested = self.stdin.take().is_some();
        let started = Instant::now();
        let deadline = started + cleanup;
        let mut diagnostics = Vec::new();
        let mut forced = false;
        let status = match tokio::time::timeout_at(deadline, self.child.wait()).await {
            Ok(status) => status?,
            Err(_) => {
                // Probe only this owned handle. A deadline still records forced
                // abandonment even if exit races this diagnostic observation.
                let (child_state, observed_exit_code, os_error) = match self.child.try_wait() {
                    Ok(Some(status)) => ("exited", status.code(), None),
                    Ok(None) => ("running", None, None),
                    Err(error) => ("wait_error", None, error.raw_os_error()),
                };
                diagnostics.push(format!(
                    "child cleanup deadline exceeded; terminating owned child; accepted work must remain uncertain; pid={} elapsed_ms={} cleanup_ms={} eof_requested={eof_requested} child_state={child_state} observed_exit_code={observed_exit_code:?} os_error={os_error:?}",
                    self.pid,
                    started.elapsed().as_millis(),
                    cleanup.as_millis()
                ));
                for (label, (output, task)) in ["stdout", "stderr"].into_iter().zip(&self.output) {
                    diagnostics.push(format!(
                        "child cleanup snapshot: pid={} stream={label} {}",
                        self.pid,
                        output_diagnostic(
                            &output.lock().expect("capture lock"),
                            task.is_finished()
                        )
                    ));
                }
                forced = true;
                self.child.start_kill()?;
                tokio::time::timeout(Duration::from_secs(5), self.child.wait())
                    .await
                    .context("owned child could not be reaped within 5 seconds")??
            }
        };
        for (label, (output, task)) in ["stdout", "stderr"].into_iter().zip(&mut self.output) {
            match tokio::time::timeout_at(deadline, &mut *task).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    diagnostics.push(format!(
                        "child output collector failed; evidence is incomplete; pid={} stream={label} cancelled={} panicked={}",
                        self.pid,
                        error.is_cancelled(),
                        error.is_panic()
                    ));
                    output.lock().expect("capture lock").read_error = true;
                }
                Err(_) => {
                    diagnostics.push(format!(
                        "child output pipe remained open at cleanup deadline; evidence is incomplete; pid={} stream={label} elapsed_ms={} cleanup_ms={} child_success={} exit_code={:?} forced_kill={forced} {}",
                        self.pid,
                        started.elapsed().as_millis(),
                        cleanup.as_millis(),
                        status.success(),
                        status.code(),
                        output_diagnostic(
                            &output.lock().expect("capture lock"),
                            task.is_finished()
                        )
                    ));
                    output.lock().expect("capture lock").pipe_incomplete = true;
                    task.abort();
                }
            }
        }
        let stdout = self.output[0].0.lock().expect("capture lock").clone();
        let stderr = self.output[1].0.lock().expect("capture lock").clone();
        for message in diagnostics {
            write_diagnostic(&mut writer, message);
        }
        Ok(Evidence {
            pid: self.pid,
            exit_code: status.code(),
            success: status.success(),
            forced_kill: forced,
            reason: reason.into(),
            stdout,
            stderr,
        })
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        // Last-resort cancellation path; callers must use shutdown to allow transaction drain.
        // Child::kill_on_drop is tied to its unreaped handle, not a persisted/reusable PID.
        self.stdin.take();
        for (_, task) in &self.output {
            task.abort();
        }
    }
}
fn capture<R: AsyncRead + Unpin + Send + 'static>(
    mut pipe: R,
    limit: usize,
    label: &'static str,
    fault: CancellationToken,
    stop: CancellationToken,
) -> (Arc<Mutex<Output>>, JoinHandle<()>) {
    let output = Arc::new(Mutex::new(Output::default()));
    let saved = output.clone();
    let task = tokio::spawn(async move {
        let mut buffer = [0; 8192];
        loop {
            match pipe.read(&mut buffer).await {
                Ok(0) => break,
                Ok(n) => {
                    let mut state = saved.lock().expect("capture lock");
                    let keep = n.min(limit.saturating_sub(state.bytes.len()));
                    state.bytes.extend_from_slice(&buffer[..keep]);
                    if keep < n && !state.limit_exceeded {
                        state.limit_exceeded = true;
                        drop(state);
                        cancel_with_diagnostic(
                            &stop,
                            Some(&fault),
                            std::io::stderr(),
                            format_args!(
                                "child {label} exceeded configured {limit}-byte capture limit. Output is incomplete. Stopping child"
                            ),
                        );
                    }
                    // Continue draining after visible failure until shutdown closes the child.
                }
                Err(_) => {
                    saved.lock().expect("capture lock").read_error = true;
                    cancel_with_diagnostic(
                        &stop,
                        Some(&fault),
                        std::io::stderr(),
                        format_args!("child {label} capture failed. Output evidence is incomplete"),
                    );
                    break;
                }
            }
        }
    });
    (output, task)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn failed_diagnostic_cannot_prevent_stop_or_fault() {
        struct Broken<'a>(&'a CancellationToken, Option<&'a CancellationToken>, bool);
        impl std::io::Write for Broken<'_> {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                assert!(self.0.is_cancelled());
                assert!(self.1.is_none_or(CancellationToken::is_cancelled));
                self.2 = true;
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        for fault in [None, Some(CancellationToken::new())] {
            let stop = CancellationToken::new();
            let mut broken = Broken(&stop, fault.as_ref(), false);
            cancel_with_diagnostic(&stop, fault.as_ref(), &mut broken, format_args!("fixture"));
            assert!(broken.2);
        }
    }
    #[tokio::test]
    async fn cancelled_or_expired_launch_never_starts_the_child() {
        let dir = tempfile::tempdir().unwrap();
        for cancel in [false, true] {
            let stop = CancellationToken::new();
            if cancel {
                stop.cancel();
            }
            let deadline = (!cancel).then(Instant::now);
            let child = Process::launch_confined(
                Path::new("/bin/sh"),
                &["-c".into(), "touch unexpected".into()],
                &BTreeMap::new(),
                dir.path(),
                1024,
                None,
                (&stop, deadline),
            );
            assert!(child.is_err());
            assert!(!dir.path().join("unexpected").exists());
        }
    }
    #[tokio::test]
    async fn private_input_closes_at_eof_and_cancellation_reaps_a_blocked_writer() {
        let dir = tempfile::tempdir().unwrap();
        for cancel in [false, true] {
            let stop = CancellationToken::new();
            let child = Process::launch(
                Path::new("/bin/sh"),
                &[
                    "-c".into(),
                    if cancel {
                        "exec sleep 30"
                    } else {
                        "cat >/dev/null"
                    }
                    .into(),
                ],
                &BTreeMap::new(),
                dir.path(),
                1024,
                (&stop, None),
            )
            .unwrap();
            let pid = child.pid();
            let input = vec![b'x'; 4 * 1024 * 1024];
            let wait = child.wait_with_input(
                &input,
                Duration::from_secs(5),
                Duration::from_secs(1),
                stop.clone(),
            );
            tokio::pin!(wait);
            if cancel {
                tokio::select! {
                    _ = &mut wait => panic!("non-reading child accepted all input"),
                    _ = tokio::time::sleep(Duration::from_millis(50)) => stop.cancel(),
                }
            }
            let result = wait.await;
            if cancel {
                assert!(result.is_err());
                #[cfg(unix)]
                {
                    // The child must already have been reaped by the supervisor.
                    assert_eq!(
                        unsafe { libc::waitpid(pid as i32, std::ptr::null_mut(), libc::WNOHANG) },
                        -1
                    );
                    assert_eq!(
                        std::io::Error::last_os_error().raw_os_error(),
                        Some(libc::ECHILD)
                    );
                }
            } else {
                let evidence = result.unwrap();
                assert!(evidence.completed_in_time());
                assert!(evidence.stdout.bytes.is_empty() && evidence.stderr.bytes.is_empty());
            }
        }
    }
    #[test]
    fn cleanup_diagnostics_include_metadata_without_child_prose() {
        let output = Output {
            bytes: b"private-child-output".to_vec(),
            limit_exceeded: true,
            read_error: true,
            pipe_incomplete: false,
        };
        assert_eq!(
            output_diagnostic(&output, false),
            "captured_bytes=20 limit_exceeded=true read_error=true pipe_incomplete=false collector_finished=false"
        );
    }
    async fn shell(script: &str, limit: usize, timeout: Duration) -> Evidence {
        let dir = tempfile::tempdir().unwrap();
        let child = Process::launch(
            Path::new("/bin/sh"),
            &["-c".into(), script.into()],
            &BTreeMap::new(),
            dir.path(),
            limit,
            (&CancellationToken::new(), None),
        )
        .unwrap();
        child
            .wait(
                timeout,
                Duration::from_millis(200),
                CancellationToken::new(),
            )
            .await
            .unwrap()
    }
    #[tokio::test]
    async fn late_wait_does_not_restart_the_inspection_budget() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let stop = CancellationToken::new();
        let mut child = Process::launch(
            Path::new("/bin/sh"),
            &["-c".into(), "exit 0".into()],
            &BTreeMap::new(),
            dir.path(),
            128,
            (&stop, None),
        )?;
        let deadline = Instant::now();
        while !child.exited()? {
            tokio::task::yield_now().await;
        }
        let evidence = child
            .wait_until(deadline, Duration::from_secs(2), stop)
            .await?;
        assert!(evidence.success);
        assert_eq!(evidence.reason, "deadline");
        assert!(!evidence.completed_in_time());
        Ok(())
    }

    #[tokio::test]
    async fn bounded_output_and_minimal_environment_are_explicit() {
        let e = shell(
            "printf '%s' \"${EVM_PRIVATE_KEY-unset}\"",
            128,
            Duration::from_secs(2),
        )
        .await;
        assert_eq!(e.stdout.bytes, b"unset");
        assert!(e.completed_in_time());
        // The child can exit successfully only after cleanup closes stdin.
        let late = shell("read line || exit 0", 128, Duration::ZERO).await;
        assert_eq!(late.reason, "deadline");
        assert!(late.success);
        assert!(!late.completed_in_time());
        let e = shell("printf '123456789'", 4, Duration::from_secs(2)).await;
        assert_eq!(e.stdout.bytes, b"1234");
        assert!(e.stdout.limit_exceeded);
        assert!(!e.valid_output());
    }
    #[tokio::test]
    async fn forced_cleanup_survives_broken_diagnostics() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let child = Process::launch(
            Path::new("/bin/sleep"),
            &["5".into()],
            &BTreeMap::new(),
            dir.path(),
            128,
            (&CancellationToken::new(), None),
        )?;
        struct Broken(Arc<Mutex<Output>>, bool);
        impl std::io::Write for Broken {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                assert!(self.0.try_lock().is_ok());
                self.1 = true;
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut writer = Broken(child.output[0].0.clone(), false);
        let evidence = child
            .shutdown_with_writer("deadline", Duration::from_millis(50), &mut writer)
            .await?;
        assert!(writer.1 && evidence.forced_kill && !evidence.success);
        Ok(())
    }

    #[tokio::test]
    async fn deadline_and_inherited_output_pipes_cannot_hang_supervision() {
        let e = shell("exec /bin/sleep 5", 128, Duration::from_millis(20)).await;
        assert!(e.forced_kill);
        assert_eq!(e.reason, "deadline");
        let e = shell("/bin/sleep 1 & exit 0", 128, Duration::from_secs(2)).await;
        assert!(e.stdout.pipe_incomplete || e.stderr.pipe_incomplete);
    }
    #[tokio::test]
    async fn cancelled_drain_wait_preserves_child_cleanup_and_original_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let process = Process::launch(
            Path::new("/bin/sh"),
            &[
                "-c".into(),
                "while read line; do :; done; /bin/sleep 0.1; printf drained".into(),
            ],
            &BTreeMap::new(),
            dir.path(),
            1024,
            (&CancellationToken::new(), None),
        )
        .unwrap();
        let mut slot = ProcessSlot::new(process);
        assert!(slot.begin_shutdown("invalid", Duration::ZERO).is_err());
        assert!(slot.running().is_ok());
        slot.begin_shutdown("restart_checkpoint", Duration::from_secs(3))
            .unwrap();
        assert!(slot.running().is_err());
        assert!(
            tokio::time::timeout(Duration::from_millis(10), slot.finish_shutdown())
                .await
                .is_err()
        );
        // A cancellation cleanup path must join the same task, not shorten its
        // deadline or start another shutdown against a recorded PID.
        slot.begin_shutdown("cancelled", Duration::from_millis(1))
            .unwrap();
        let evidence = slot.finish_shutdown().await.unwrap();
        assert!(evidence.success && !evidence.forced_kill && evidence.valid_output());
        assert_eq!(evidence.reason, "restart_checkpoint");
        assert_eq!(evidence.stdout.bytes, b"drained");
        assert!(slot.running().is_err());
        assert!(slot.finish_shutdown().await.is_err());
        assert!(
            slot.begin_shutdown("again", Duration::from_secs(1))
                .is_err()
        );
    }

    #[tokio::test]
    async fn early_broken_pipe_preserves_observer_diagnostics_and_stays_incomplete() {
        let dir = tempfile::tempdir().unwrap();
        let process = Process::launch(
            Path::new("/bin/sh"),
            &["-c".into(), "printf 'early failure' >&2; exit 2".into()],
            &BTreeMap::new(),
            dir.path(),
            1024,
            (&CancellationToken::new(), None),
        )
        .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let payload = vec![b'x'; 256 * 1024];
        let evidence = process
            .wait_with_input(
                &payload,
                Duration::from_secs(2),
                Duration::from_secs(2),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(evidence.reason, "input_failure");
        assert!(!evidence.completed_in_time());
        assert_eq!(evidence.exit_code, Some(2));
        assert_eq!(evidence.stderr.bytes, b"early failure");
    }
}
