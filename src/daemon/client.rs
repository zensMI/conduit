use std::path::Path;

use anyhow::Context;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixStream;

/// Connects to the running Conduit Unix domain socket daemon at `socket_path` and bridges
/// `tokio::io::stdin()` / `tokio::io::stdout()` bidirectionally until EOF.
pub async fn attach_stdio(socket_path: &Path) -> anyhow::Result<()> {
    let stream = UnixStream::connect(socket_path).await.with_context(|| {
        format!(
            "failed to connect to Conduit daemon socket at {}",
            socket_path.display()
        )
    })?;

    bridge_streams(tokio::io::stdin(), tokio::io::stdout(), stream).await
}

/// Bidirectionally bridges a client reader/writer pair (such as stdin/stdout or a duplex test
/// stream) with a connected stream (`UnixStream` or duplex socket).
///
/// When `client_read` reaches EOF, the write half of `socket` is shut down while `socket` ->
/// `client_write` continues draining any remaining server responses until the server closes.
pub async fn bridge_streams<R, W, S>(
    mut client_read: R,
    mut client_write: W,
    socket: S,
) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (mut sock_read, mut sock_write) = tokio::io::split(socket);

    let c2s = async {
        let res = tokio::io::copy(&mut client_read, &mut sock_write).await;
        let _ = sock_write.shutdown().await;
        res
    };
    let s2c = async {
        let res = tokio::io::copy(&mut sock_read, &mut client_write).await;
        let _ = client_write.flush().await;
        res
    };

    tokio::pin!(c2s);
    tokio::pin!(s2c);

    let mut c2s_done = false;
    loop {
        if c2s_done {
            s2c.await.context("daemon socket read error")?;
            return Ok(());
        }
        tokio::select! {
            res = &mut c2s => {
                res.context("daemon socket write error")?;
                c2s_done = true;
            }
            res = &mut s2c => {
                res.context("daemon socket read error")?;
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[tokio::test]
    async fn bridge_streams_relays_bidirectionally_and_drains_on_stdin_eof() {
        let (client_in_tx, client_in_rx) = tokio::io::duplex(1024);
        let (client_out_tx, client_out_rx) = tokio::io::duplex(1024);
        let (sock_client, sock_server) = tokio::io::duplex(1024);

        let bridge_handle =
            tokio::spawn(
                async move { bridge_streams(client_in_rx, client_out_tx, sock_client).await },
            );

        let server_handle = tokio::spawn(async move {
            let (r, mut w) = tokio::io::split(sock_server);
            let mut lines = BufReader::new(r).lines();
            while let Some(line) = lines.next_line().await.unwrap() {
                let reply = format!("echo:{line}\n");
                w.write_all(reply.as_bytes()).await.unwrap();
                w.flush().await.unwrap();
            }
        });

        let mut writer = client_in_tx;
        writer.write_all(b"hello\nworld\n").await.unwrap();
        writer.shutdown().await.unwrap();

        let mut reader = BufReader::new(client_out_rx).lines();
        assert_eq!(
            reader.next_line().await.unwrap().as_deref(),
            Some("echo:hello")
        );
        assert_eq!(
            reader.next_line().await.unwrap().as_deref(),
            Some("echo:world")
        );
        assert_eq!(reader.next_line().await.unwrap(), None);

        bridge_handle.await.unwrap().unwrap();
        server_handle.await.unwrap();
    }
}
