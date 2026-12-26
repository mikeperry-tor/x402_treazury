//! One command at a time, with a continuously drained bounded event stream.
use super::audit;
use sha2::{Digest, Sha256};
use x402_treazury::private_fs::FileIdentity;

pub struct Observed {
    pub lines: Vec<String>,
    pub digest: String,
}
use crate::files;
use anyhow::{Context, Result, ensure};
use std::{path::Path, time::Duration};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::tcp::OwnedWriteHalf,
    sync::mpsc,
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
const LINE: usize = 1024 * 1024;
pub struct Control {
    log: (std::path::PathBuf, FileIdentity),
    writer: OwnedWriteHalf,
    replies: mpsc::Receiver<Vec<String>>,
    reader: JoinHandle<Result<(std::fs::File, Observed)>>,
    pub fault: CancellationToken,
    closing: CancellationToken,
    stop: CancellationToken,
}
impl Control {
    pub async fn connect(
        address: std::net::SocketAddr,
        cookie: &[u8],
        path: &Path,
        stop: CancellationToken,
    ) -> Result<Self> {
        ensure!(
            cookie.len() == 32,
            "Tor control cookie must have exactly 32 bytes"
        );
        let stream = x402_treazury::network::local_control(address, Duration::from_secs(5)).await?;
        let (read, writer) = stream.into_split();
        let file = files::create_file(path)?;
        let log = (path.to_owned(), FileIdentity::of(&file)?);
        let (send, replies) = mpsc::channel(1);
        let fault = CancellationToken::new();
        let closing = CancellationToken::new();
        let failed = fault.clone();
        let closing_reader = closing.clone();
        let supervisor = stop.clone();
        let reader = tokio::spawn(async move {
            let result = observe(BufReader::new(read), file, send, &closing_reader).await;
            if let Err(error) = &result {
                // A bootstrap failure can drop the handle before finish runs.
                // Only the outer diagnostic is safe to print.
                crate::process::cancel_with_diagnostic(
                    &supervisor,
                    Some(&failed),
                    std::io::stderr(),
                    format_args!("Tor control evidence incomplete. {error}"),
                );
            }
            result
        });
        let mut control = Self {
            log,
            writer,
            replies,
            reader,
            fault,
            closing,
            stop,
        };
        let auth = format!("AUTHENTICATE {}", alloy_primitives::hex::encode(cookie));
        control.command(&auth).await?;
        Ok(control)
    }
    pub async fn command(&mut self, command: &str) -> Result<Vec<String>> {
        ensure!(
            command.len() <= 4096 && !command.contains(['\r', '\n']),
            "invalid/oversized Tor control command (4096-byte limit)"
        );
        ensure!(!self.fault.is_cancelled(), "Tor control observer failed");
        let result = tokio::time::timeout(Duration::from_secs(10), async {
            self.writer.write_all(command.as_bytes()).await?;
            self.writer.write_all(b"\r\n").await?;
            let reply = self
                .replies
                .recv()
                .await
                .context("Tor control connection ended before reply")?;
            ensure!(
                reply.last().is_some_and(|s| s.starts_with("250 ")),
                "Tor rejected a control command"
            );
            Ok::<_, anyhow::Error>(reply)
        })
        .await
        .context("Tor control command exceeded 10-second deadline")
        .and_then(|r| r);
        if result.is_err() && !(self.closing.is_cancelled() && command == "SIGNAL SHUTDOWN") {
            self.fault.cancel();
            self.stop.cancel();
        }
        result
    }
    /// Set only when deliberately stopping our owned Tor after live observations.
    pub fn expect_shutdown(&self) {
        self.closing.cancel();
    }
    pub async fn finish(mut self) -> Result<Observed> {
        self.closing.cancel();
        if let Err(error) = self.writer.shutdown().await
            && !matches!(
                error.kind(),
                std::io::ErrorKind::NotConnected | std::io::ErrorKind::BrokenPipe
            )
        {
            return Err(error.into());
        }
        let (file, events) = tokio::time::timeout(Duration::from_secs(5), &mut self.reader)
            .await
            .context("Tor control reader exceeded 5-second cleanup deadline")???;
        x402_treazury::private_fs::validate_file(&file)?;
        ensure!(
            FileIdentity::at(&self.log.0)? == self.log.1,
            "Tor log was replaced"
        );
        ensure!(
            files::hash_from(file)? == events.digest,
            "retained Tor log differs from observed events"
        );
        Ok(events)
    }
}
impl Drop for Control {
    fn drop(&mut self) {
        self.reader.abort();
    }
}
async fn line<R: AsyncBufRead + Unpin>(reader: &mut R) -> Result<Option<String>> {
    let mut bytes = Vec::new();
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            ensure!(bytes.is_empty(), "Tor control EOF inside a line");
            return Ok(None);
        }
        let end = chunk.iter().position(|b| *b == b'\n').map(|p| p + 1);
        let n = end.unwrap_or(chunk.len());
        ensure!(
            n <= LINE.saturating_sub(bytes.len()),
            "Tor control line exceeds {LINE}-byte limit"
        );
        bytes.extend_from_slice(&chunk[..n]);
        reader.consume(n);
        if end.is_some() {
            ensure!(bytes.ends_with(b"\r\n"), "Tor control line lacks CRLF");
            bytes.truncate(bytes.len() - 2);
            return Ok(Some(
                String::from_utf8(bytes).context("Tor control line is not UTF8")?,
            ));
        }
    }
}
async fn observe<R: AsyncBufRead + Unpin>(
    mut reader: R,
    mut file: std::fs::File,
    replies: mpsc::Sender<Vec<String>>,
    closing: &CancellationToken,
) -> Result<(std::fs::File, Observed)> {
    let mut lines = Vec::new();
    let mut bytes = 0usize;
    use std::io::{Seek, Write};
    let mut hash = Sha256::new();
    let mut reply = Vec::new();
    let mut reply_bytes = 0usize;
    let mut data = false;
    while let Some(text) = line(&mut reader).await? {
        if data {
            if text == "." {
                data = false;
                continue;
            }
            reply_bytes = reply_bytes
                .checked_add(text.len())
                .context("Tor reply length overflow")?;
            ensure!(
                reply_bytes <= files::DOCUMENT_BYTES,
                "Tor reply exceeds {}-byte limit",
                files::DOCUMENT_BYTES
            );
            reply.push(text.strip_prefix('.').unwrap_or(&text).to_owned());
            continue;
        }
        ensure!(
            text.len() >= 4 && text.as_bytes()[..3].iter().all(u8::is_ascii_digit),
            "invalid Tor control reply prefix"
        );
        let separator = text.as_bytes()[3];
        ensure!(
            b" -+".contains(&separator),
            "invalid Tor control reply separator"
        );
        if text.starts_with("650") {
            ensure!(
                separator == b' ',
                "unsupported multiline Tor event; evidence rejected"
            );
            let _ = audit::fields(&text)?;
            ensure!(
                lines.len() < 100000,
                "Tor observer exceeds 100000-event limit"
            );
            ensure!(
                text.len() < files::DOCUMENT_BYTES.saturating_sub(bytes),
                "Tor event evidence exceeds {}-byte limit",
                files::DOCUMENT_BYTES
            );
            file.write_all(text.as_bytes())?;
            file.write_all(b"\n")?;
            hash.update(text.as_bytes());
            hash.update(b"\n");
            file.sync_data()?;
            bytes += text.len() + 1;
            lines.push(text);
            continue;
        }
        reply_bytes = reply_bytes
            .checked_add(text.len())
            .context("Tor reply length overflow")?;
        ensure!(
            reply_bytes <= files::DOCUMENT_BYTES,
            "Tor reply exceeds {}-byte limit",
            files::DOCUMENT_BYTES
        );
        reply.push(text);
        data = separator == b'+';
        if separator == b' ' {
            replies.try_send(std::mem::take(&mut reply)).context(
                "unexpected/unconsumed Tor control reply; refusing ambiguous command evidence",
            )?;
            reply_bytes = 0;
        }
    }
    ensure!(closing.is_cancelled(), "unexpected Tor control EOF");
    ensure!(reply.is_empty() && !data, "Tor control EOF inside a reply");
    file.flush()?;
    file.sync_all()?;
    file.rewind()?;

    ensure!(
        file.metadata()?.len() == bytes as u64,
        "Tor log length changed"
    );
    Ok((
        file,
        Observed {
            lines,
            digest: alloy_primitives::hex::encode(hash.finalize()),
        },
    ))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn fragmented_lines_and_limits_are_not_silently_truncated() {
        let mut input = BufReader::new(&b"250 OK\r\n"[..]);
        assert_eq!(line(&mut input).await.unwrap(), Some("250 OK".into()));
        for bytes in [
            b"partial".to_vec(),
            b"250 OK\n".to_vec(),
            vec![b'x'; LINE + 1],
        ] {
            assert!(line(&mut BufReader::new(bytes.as_slice())).await.is_err());
        }
    }
    #[tokio::test]
    async fn multiline_replies_preserve_interleaved_events() {
        let tmp = tempfile::tempdir().unwrap();
        let closing = CancellationToken::new();
        let (sender, _) = mpsc::channel(1);
        assert!(
            observe(
                BufReader::new(&b""[..]),
                files::create_file(&tmp.path().join("early")).unwrap(),
                sender,
                &closing
            )
            .await
            .is_err()
        );
        closing.cancel();
        let (tx, mut rx) = mpsc::channel(1);
        let bytes = b"250+key=\r\n..escaped\r\n.\r\n650 CIRC 7 BUILT\r\n250 OK\r\n";
        let (_, events) = observe(
            BufReader::new(&bytes[..]),
            files::create_file(&tmp.path().join("events")).unwrap(),
            tx,
            &closing,
        )
        .await
        .unwrap();
        assert_eq!(
            rx.recv().await.unwrap(),
            vec!["250+key=", ".escaped", "250 OK"]
        );
        assert_eq!(events.lines, vec!["650 CIRC 7 BUILT"]);
    }
}

#[cfg(test)]
mod socket_tests {
    use super::*;
    #[tokio::test]
    async fn authenticated_control_keeps_events_separate_and_closes_cleanly() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut read = BufReader::new(read);
            assert_eq!(
                line(&mut read).await.unwrap().unwrap(),
                format!("AUTHENTICATE {}", "01".repeat(32))
            );
            write.write_all(b"250 OK\r\n").await.unwrap();
            assert_eq!(line(&mut read).await.unwrap().unwrap(), "GETINFO test");
            write.write_all(b"650 STREAM 1 NEW 0 provider.example:443 SOCKS_USERNAME=u SOCKS_PASSWORD=p\r\n250-test=value\r\n250 OK\r\n").await.unwrap();
            assert!(line(&mut read).await.unwrap().is_none());
        });
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("events");
        let mut client = Control::connect(address, &[1; 32], &path, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            client.command("GETINFO test").await.unwrap(),
            vec!["250-test=value", "250 OK"]
        );
        client.expect_shutdown();
        let events = client.finish().await.unwrap();
        assert_eq!(events.lines.len(), 1);
        server.await.unwrap();
        let raw = std::fs::read_to_string(path).unwrap();
        assert!(raw.starts_with("650 STREAM"));
        assert!(!raw.contains("AUTHENTICATE"));
    }
    #[tokio::test]
    async fn unsolicited_replies_invalidate_control_evidence() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut read = BufReader::new(read);
            let _ = line(&mut read).await.unwrap();
            write.write_all(b"250 OK\r\n250 OK\r\n").await.unwrap();
        });
        let tmp = tempfile::tempdir().unwrap();
        let stop = CancellationToken::new();
        let mut client =
            Control::connect(address, &[1; 32], &tmp.path().join("events"), stop.clone())
                .await
                .unwrap();
        tokio::time::timeout(Duration::from_secs(2), client.fault.cancelled())
            .await
            .unwrap();
        assert!(stop.is_cancelled());
        assert!(client.command("GETINFO test").await.is_err());
        assert!(client.finish().await.is_err());
        server.await.unwrap();
    }
}
