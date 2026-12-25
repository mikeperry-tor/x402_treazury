//! Keep a blocked stdin read out of Tokio's shutdown-joined blocking pool.
use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
};
use tokio::{
    io::{AsyncRead, ReadBuf},
    sync::mpsc,
};

pub fn transport() -> io::Result<(Input, tokio::io::Stdout)> {
    let (send, receive) = mpsc::channel(2);
    // A pipe may stay open after SIGTERM. This non-financial input thread has
    // bounded buffering and does not delay process exit after accepted work has
    // drained. It exits on EOF or the next read after the receiver closes.
    std::thread::Builder::new()
        .name("mcp-stdin".into())
        .spawn(move || {
            if let Err(error) = forward(io::stdin().lock(), &send) {
                let _ = send.blocking_send(Err(error));
            }
        })?;
    Ok((
        Input {
            receive,
            bytes: Vec::new(),
            position: 0,
        },
        tokio::io::stdout(),
    ))
}

fn forward(
    mut input: impl io::BufRead,
    send: &mpsc::Sender<io::Result<Vec<u8>>>,
) -> io::Result<()> {
    use io::{BufRead, Read};
    use rmcp::transport::async_rw::DEFAULT_MAX_LINE_LENGTH as LIMIT;
    let mut line = Vec::new();
    while !send.is_closed() {
        line.clear();
        let n = (&mut input)
            .take(LIMIT as u64)
            .read_until(b'\n', &mut line)?;
        if !line.ends_with(b"\n") {
            if n < LIMIT {
                break;
            }
            tracing::warn!(limit_bytes = LIMIT, "Discarding oversized MCP input line");
            input.skip_until(b'\n')?;
            continue;
        }
        // Match rmcp's optional single UTF-8 BOM and syntax error handling.
        let json = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&line);
        let frame = match x402_treazury::validate_mcp_message(json) {
            Ok(()) => line.as_slice(),
            Err(error) if error.is_data() => b"{}\n",
            Err(_) => continue,
        };
        for chunk in frame.chunks(8192) {
            if send.blocking_send(Ok(chunk.to_vec())).is_err() {
                return Ok(());
            }
        }
    }
    Ok(())
}

pub struct Input {
    receive: mpsc::Receiver<io::Result<Vec<u8>>>,
    bytes: Vec<u8>,
    position: usize,
}
impl AsyncRead for Input {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buffer.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        if self.position == self.bytes.len() {
            match self.receive.poll_recv(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Ready(Some(Err(e))) => return Poll::Ready(Err(e)),
                Poll::Ready(Some(Ok(bytes))) => {
                    self.bytes = bytes;
                    self.position = 0;
                }
            }
        }
        let n = buffer.remaining().min(self.bytes.len() - self.position);
        buffer.put_slice(&self.bytes[self.position..self.position + n]);
        self.position += n;
        Poll::Ready(Ok(()))
    }
}
