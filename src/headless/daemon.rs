//! A single headless child shared by local Unix-socket attachments.
use crate::acp::framing::{FrameReader, FRAME_BYTES};
use anyhow::{anyhow, ensure, Context, Result};
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt},
    path::PathBuf,
    process::Stdio,
    sync::Arc,
};
use tokio::{
    io::{AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    process::Command,
    sync::{broadcast, mpsc, Semaphore},
    task::JoinSet,
};

fn directory() -> Result<PathBuf> {
    let root = crate::config::paths::get_heddle_home().join("daemon");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&root)?;
    let meta = fs::symlink_metadata(&root)?;
    ensure!(
        meta.is_dir()
            && meta.uid() == rustix::process::getuid().as_raw()
            && meta.mode() & 0o077 == 0,
        "daemon directory must be private and owned by the current user"
    );
    Ok(root)
}

pub(crate) async fn run(attach: bool) -> Result<()> {
    let dir = directory()?;
    let socket = dir.join("headless.sock");
    if attach {
        let (mut r, mut w) = UnixStream::connect(socket)
            .await
            .context("connect to heddle daemon")?
            .into_split();
        let upload = async {
            tokio::io::copy(&mut tokio::io::stdin(), &mut w).await?;
            // Keep the read-only attachment alive even with stdin redirected from EOF.
            // Dropping the process closes both halves of the socket.
            std::future::pending::<std::io::Result<()>>().await
        };
        let mut stdout = tokio::io::stdout();
        tokio::select! {
            res = upload => res?,
            res = tokio::io::copy(&mut r,&mut stdout) => { res?; }
        }
        return Ok(());
    }
    let lock = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join("owner.lock"))?;
    lock.try_lock()
        .context("another heddle daemon holds the worker lock")?;
    if let Ok(meta) = fs::symlink_metadata(&socket) {
        ensure!(
            meta.file_type().is_socket(),
            "daemon socket path is occupied"
        );
        fs::remove_file(&socket)?;
    }
    let listener = UnixListener::bind(&socket)?;
    let mut child = Command::new(std::env::current_exe()?)
        .arg("--daemon-worker")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut pipe = child.stdin.take().context("missing worker stdin")?;
    let mut frames = FrameReader::new(
        BufReader::new(child.stdout.take().context("missing worker stdout")?),
        FRAME_BYTES,
    );
    let (input, mut requests) = mpsc::channel::<String>(16);
    let (events, _) = broadcast::channel::<Arc<String>>(16);
    let controller = Arc::new(Semaphore::new(1));
    let mut clients = JoinSet::new();
    let writer = async {
        while let Some(line) = requests.recv().await {
            pipe.write_all(line.as_bytes()).await?;
            pipe.write_all(b"\n").await?;
            pipe.flush().await?;
        }
        Ok::<(), std::io::Error>(())
    };
    tokio::pin!(writer);
    loop {
        tokio::select! {
            result = &mut writer => { result?; break; }
            line = frames.next_line() => match line? {
                Some(mut line) => { line.push('\n'); let _ = events.send(Arc::new(line)); }
                None => break,
            },
            Some(done) = clients.join_next(), if !clients.is_empty() => {
                if !matches!(done, Ok(Ok(()))) { tracing::debug!("daemon attachment disconnected"); }
            }
            incoming = listener.accept() => {
                let (mut stream,_) = incoming?;
                if clients.len() >= 32 {
                    let _ = stream.try_write(b"{\"type\":\"error\",\"message\":\"attachment budget exceeded\"}\n");
                    continue;
                }
                let rx = events.subscribe();
                let tx = input.clone();
                let controller = controller.clone();
                clients.spawn(async move {
                    let result = serve_client(&mut stream,rx,tx,controller).await;
                    if let Err(e) = &result {
                        let error = serde_json::json!({"type":"error","message":crate::secret_io::redact(e.to_string())});
                        let _ = stream.write_all(format!("{error}\n").as_bytes()).await;
                    }
                    result
                });
            }
        }
    }
    drop(events);
    let drain = async { while clients.join_next().await.is_some() {} };
    if tokio::time::timeout(std::time::Duration::from_secs(5), drain)
        .await
        .is_err()
    {
        anyhow::bail!("daemon attachment drain timed out");
    }
    let status = child.wait().await?;
    ensure!(status.success(), "headless worker exited with {status}");
    Ok(())
}

async fn serve_client(
    socket: &mut UnixStream,
    mut events: broadcast::Receiver<Arc<String>>,
    input: mpsc::Sender<String>,
    controller: Arc<Semaphore>,
) -> Result<()> {
    let (reader, mut writer) = socket.split();
    let mut reader = FrameReader::new(BufReader::new(reader), FRAME_BYTES);
    let mut lease = None;
    loop {
        tokio::select! {
            line = reader.next_line() => {
                let Some(line) = line? else { return Ok(()) };
                if lease.is_none() {
                    lease = Some(controller.clone().try_acquire_owned().map_err(|_|anyhow!("another attachment controls this session"))?);
                }
                input.try_send(line).map_err(|_|anyhow!("worker input closed or queued frame budget exceeded"))?;
            }
            frame = events.recv() => match frame {
                Ok(frame) => writer.write_all(frame.as_bytes()).await?,
                Err(broadcast::error::RecvError::Closed) => return Ok(()),
                Err(broadcast::error::RecvError::Lagged(n)) => anyhow::bail!("attachment output budget exceeded by {n} frames"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncBufReadExt;

    #[tokio::test]
    async fn attachments_share_one_worker_input_and_both_receive_output() {
        let (events, _) = broadcast::channel(4);
        let (input, mut worker) = mpsc::channel(4);
        let controller = Arc::new(Semaphore::new(1));
        let mut peers = Vec::new();
        for _ in 0..2 {
            let (peer, mut server) = UnixStream::pair().unwrap();
            let (input, events, controller) =
                (input.clone(), events.subscribe(), controller.clone());
            tokio::spawn(async move { serve_client(&mut server, events, input, controller).await });
            peers.push(BufReader::new(peer));
        }
        peers[0].get_mut().write_all(b"request\n").await.unwrap();
        assert_eq!(worker.recv().await.as_deref(), Some("request"));
        events.send(Arc::new("response\n".to_owned())).unwrap();
        for peer in &mut peers {
            let mut line = String::new();
            peer.read_line(&mut line).await.unwrap();
            assert_eq!(line, "response\n");
        }
    }
}
