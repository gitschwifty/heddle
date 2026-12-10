//! A single headless child shared by local Unix-socket attachments.
use crate::acp::framing::{FrameReader, FRAME_BYTES};
use anyhow::{anyhow, ensure, Context, Result};
use std::{
    fs,
    io::Read,
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt},
    path::PathBuf,
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    process::Command,
    signal::unix::{signal, SignalKind},
    sync::{broadcast, mpsc, Semaphore},
    task::JoinSet,
};

const QUEUED_FRAMES: usize = 16;
const MAX_ATTACHMENTS: usize = 32;
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

struct SocketPath(PathBuf);

impl Drop for SocketPath {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_file(&self.0) {
            tracing::warn!(%error, "could not remove heddle daemon socket");
        }
    }
}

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
        // Tokio stdin holds its runtime open until a blocking terminal read
        // returns. This CLI thread can exit as soon as the server disconnects.
        let (input, mut blocks) = mpsc::channel::<std::io::Result<Vec<u8>>>(1);
        std::thread::Builder::new()
            .name("heddle-attach-stdin".into())
            .spawn(move || {
                let mut stdin = std::io::stdin().lock();
                let mut bytes = [0; 8192];
                loop {
                    match stdin.read(&mut bytes) {
                        Ok(0) => break,
                        Ok(n) if input.blocking_send(Ok(bytes[..n].to_vec())).is_ok() => {}
                        Ok(_) => break,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(e) => {
                            let _ = input.blocking_send(Err(e));
                            break;
                        }
                    }
                }
            })?;
        let upload = async {
            while let Some(block) = blocks.recv().await {
                w.write_all(&block?).await?;
            }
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
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    if let Ok(meta) = fs::symlink_metadata(&socket) {
        ensure!(
            meta.file_type().is_socket(),
            "daemon socket path is occupied"
        );
        fs::remove_file(&socket)?;
    }
    let listener = UnixListener::bind(&socket)?;
    let _socket = SocketPath(socket);
    let mut child = Command::new(std::env::current_exe()?)
        .arg("--daemon-worker")
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut pipe = child.stdin.take().context("missing worker stdin")?;
    let mut frames = FrameReader::new(
        BufReader::new(child.stdout.take().context("missing worker stdout")?),
        FRAME_BYTES,
    );
    let (input, mut requests) = mpsc::channel::<String>(QUEUED_FRAMES);
    let (events, _) = broadcast::channel::<Arc<String>>(QUEUED_FRAMES);
    let controller = Arc::new(Semaphore::new(1));
    let mut clients = JoinSet::new();
    let result: Result<bool> = async {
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
                _ = interrupt.recv() => break Ok(true),
                _ = terminate.recv() => break Ok(true),
                result = &mut writer => {
                    // A graceful worker shutdown can close stdin before we
                    // receive its final stdout frame.
                    match result {
                        Ok(()) => break Ok(true),
                        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => break Ok(true),
                        Err(e) => break Err(e.into()),
                    }
                }
                line = frames.next_line() => match line? {
                    Some(line) => broadcast_line(&events, line),
                    None => break Ok(false),
                },
                Some(done) = clients.join_next(), if !clients.is_empty() => {
                    if !matches!(done, Ok(Ok(()))) { tracing::debug!("daemon attachment disconnected"); }
                }
                incoming = listener.accept() => {
                    let (mut stream,_) = incoming?;
                    if clients.len() >= MAX_ATTACHMENTS {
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
    }.await;
    drop(listener);
    drop(pipe);
    drop(requests);
    let drain = async {
        let drained: Result<()> = async {
            if result? {
                while let Some(line) = frames.next_line().await? {
                    broadcast_line(&events, line);
                }
            }
            Ok(())
        }
        .await;
        if let Err(e) = &drained {
            let error = serde_json::json!({"type":"error","message":crate::secret_io::redact(format!("{e:#}"))});
            broadcast_line(&events, error.to_string());
        }
        drop(events);
        while clients.join_next().await.is_some() {}
        drained?;
        let status = child.wait().await?;
        ensure!(status.success(), "headless worker exited with {status}");
        Ok(())
    };
    match tokio::time::timeout(SHUTDOWN_TIMEOUT, drain).await {
        Ok(Ok(())) => Ok(()),
        result => {
            clients.shutdown().await;
            if child.try_wait()?.is_none() {
                child.kill().await?;
            }
            result.context("headless worker or attachment shutdown timed out")?
        }
    }
}

fn broadcast_line(events: &broadcast::Sender<Arc<String>>, mut line: String) {
    line.push('\n');
    let _ = events.send(Arc::new(line));
}

async fn serve_client(
    socket: &mut UnixStream,
    mut events: broadcast::Receiver<Arc<String>>,
    input: mpsc::Sender<String>,
    controller: Arc<Semaphore>,
) -> Result<()> {
    let (reader, mut writer) = socket.split();
    let mut reader = FrameReader::new(BufReader::new(reader), FRAME_BYTES);
    let upload = async {
        let mut lease = None;
        while let Some(line) = reader.next_line().await? {
            if lease.is_none() {
                lease = Some(
                    controller
                        .clone()
                        .try_acquire_owned()
                        .map_err(|_| anyhow!("another attachment controls this session"))?,
                );
            }
            input.try_send(line).map_err(|e| match e {
                mpsc::error::TrySendError::Full(_) => {
                    anyhow!("worker queued input frame budget exceeded")
                }
                mpsc::error::TrySendError::Closed(_) => anyhow!("worker input closed"),
            })?;
        }
        Ok(())
    };
    // Keep write progress outside the selected future so an input error can
    // finish an in-flight frame before the caller writes its error frame.
    let mut pending = None::<(Arc<String>, usize)>;
    let download = async {
        loop {
            if pending.is_none() {
                match events.recv().await {
                    Ok(frame) => pending = Some((frame, 0)),
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        anyhow::bail!("attachment output budget exceeded by {n} frames")
                    }
                }
            }
            if let Some((frame, written)) = &mut pending {
                let count = writer.write(&frame.as_bytes()[*written..]).await?;
                ensure!(count != 0, "attachment output closed");
                *written += count;
                if *written == frame.len() {
                    pending = None;
                }
            }
        }
    };
    let result = tokio::select! {
        result = upload => result,
        result = download => return result,
    };
    if result.is_err() {
        if let Some((frame, written)) = pending {
            writer.write_all(&frame.as_bytes()[written..]).await?;
        }
    }
    result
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

    #[tokio::test]
    async fn reconnect_can_cancel_original_turn_and_releases_its_lease_on_overflow() {
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let (events, _) = broadcast::channel(1);
            let (input, mut worker) = mpsc::channel(1);
            let controller = Arc::new(Semaphore::new(1));
            let connect = || {
                let (peer, mut server) = UnixStream::pair().unwrap();
                let (rx, input, controller) =
                    (events.subscribe(), input.clone(), controller.clone());
                let task =
                    tokio::spawn(
                        async move { serve_client(&mut server, rx, input, controller).await },
                    );
                (peer, task)
            };
            let (mut first, first_task) = connect();
            first
                .write_all(b"{\"type\":\"send\",\"id\":\"turn\",\"message\":\"hello\"}\n")
                .await
                .unwrap();
            assert!(worker.recv().await.unwrap().contains("\"id\":\"turn\""));
            // Requests must keep flowing even if the controller has stopped
            // reading an outbound frame that fills its socket buffer.
            events
                .send(Arc::new("x".repeat(FRAME_BYTES) + "\n"))
                .unwrap();
            first.readable().await.unwrap();
            first
                .write_all(b"{\"type\":\"status\",\"id\":\"check\"}\n")
                .await
                .unwrap();
            assert!(worker.recv().await.unwrap().contains("\"id\":\"check\""));
            drop(first);
            let _ = first_task.await.unwrap();
            assert_eq!(controller.available_permits(), 1);

            let (mut second, second_task) = connect();
            let cancel = "{\"type\":\"cancel\",\"id\":\"stop\",\"target_id\":\"turn\"}";
            second
                .write_all(format!("{cancel}\n").as_bytes())
                .await
                .unwrap();
            assert_eq!(worker.recv().await.as_deref(), Some(cancel));
            let mut second = BufReader::new(second);
            events.send(Arc::new("cancelled\n".to_owned())).unwrap();
            let mut line = String::new();
            second.read_line(&mut line).await.unwrap();
            assert_eq!(line, "cancelled\n");

            events.send(Arc::new("one\n".to_owned())).unwrap();
            events.send(Arc::new("two\n".to_owned())).unwrap();
            assert!(second_task
                .await
                .unwrap()
                .unwrap_err()
                .to_string()
                .contains("attachment output budget"));
            assert_eq!(controller.available_permits(), 1);
        })
        .await
        .unwrap();
    }
}
