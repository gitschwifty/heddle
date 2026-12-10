//! Persistent decoder state makes a partial read safe to cancel in select!.
use super::*;

pub(crate) const FRAME_BYTES: usize = 4 * 1024 * 1024;
const QUEUE_BYTES: usize = 16 * 1024 * 1024;
pub(super) const QUEUE_FRAMES: usize = 256;

#[derive(Debug, thiserror::Error)]
#[error("ACP frame byte budget exceeded ({0} bytes)")]
pub(crate) struct FrameOverflow(usize);

pub(crate) struct FrameReader<R> {
    input: R,
    partial: Vec<u8>,
    discarding: bool,
    limit: usize,
}

impl<R: AsyncBufRead + Unpin> FrameReader<R> {
    pub(crate) fn new(input: R, limit: usize) -> Self {
        Self {
            input,
            partial: Vec::new(),
            discarding: false,
            limit,
        }
    }

    pub(crate) async fn next_line(&mut self) -> Result<Option<String>> {
        loop {
            let buf = self.input.fill_buf().await?;
            if buf.is_empty() {
                if self.partial.is_empty() {
                    return Ok(None);
                }
                break;
            }
            let newline = buf.iter().position(|&b| b == b'\n');
            let count = newline.unwrap_or(buf.len());
            let consumed = count + usize::from(newline.is_some());
            if self.discarding {
                self.input.consume(consumed);
                self.discarding = newline.is_none();
                continue;
            }
            if count > self.limit - self.partial.len() {
                self.input.consume(consumed);
                self.partial.clear();
                self.discarding = newline.is_none();
                return Err(FrameOverflow(self.limit).into());
            }
            self.partial.extend_from_slice(&buf[..count]);
            self.input.consume(count + usize::from(newline.is_some()));
            if newline.is_some() {
                break;
            }
        }
        Ok(Some(String::from_utf8(std::mem::take(&mut self.partial))?))
    }
}

#[derive(Clone)]
pub(super) struct Output {
    tx: mpsc::Sender<(Value, tokio::sync::OwnedSemaphorePermit)>,
    bytes: Arc<tokio::sync::Semaphore>,
}
pub(super) struct Frames(mpsc::Receiver<(Value, tokio::sync::OwnedSemaphorePermit)>);

impl Frames {
    pub(super) async fn recv(&mut self) -> Option<Value> {
        self.0.recv().await.map(|(value, _)| value)
    }
    #[cfg(test)]
    pub(super) fn try_recv(&mut self) -> Result<Value, mpsc::error::TryRecvError> {
        self.0.try_recv().map(|(value, _)| value)
    }
}

impl Output {
    pub(super) fn channel() -> (Self, Frames) {
        let (tx, rx) = mpsc::channel(QUEUE_FRAMES);
        (
            Self {
                tx,
                bytes: Arc::new(tokio::sync::Semaphore::new(QUEUE_BYTES)),
            },
            Frames(rx),
        )
    }
    fn frame_size(value: &Value) -> Result<u32> {
        let len = serde_json::to_vec(value)?.len();
        anyhow::ensure!(len <= FRAME_BYTES, "ACP output frame byte budget exceeded");
        Ok(len as u32 + 1)
    }
    pub(super) async fn send_reliable(&self, value: Value) -> Result<()> {
        self.send_reliable_with(value, || {}).await
    }

    pub(super) async fn send_reliable_with(
        &self,
        value: Value,
        on_ready: impl FnOnce(),
    ) -> Result<()> {
        let size = Self::frame_size(&value)?;
        let permit = self.bytes.clone().acquire_many_owned(size).await?;
        let slot = self
            .tx
            .reserve()
            .await
            .map_err(|_| anyhow!("ACP output closed"))?;
        on_ready();
        slot.send((value, permit));
        Ok(())
    }
    pub(super) fn send(&self, value: Value) -> Result<()> {
        let size = Self::frame_size(&value)?;
        let permit = self
            .bytes
            .clone()
            .try_acquire_many_owned(size)
            .map_err(|_| anyhow!("ACP queued output byte budget exceeded"))?;
        self.tx.try_send((value, permit)).map_err(|e| match e {
            mpsc::error::TrySendError::Closed(_) => anyhow!("ACP output closed"),
            mpsc::error::TrySendError::Full(_) => anyhow!("ACP queued frame budget exceeded"),
        })
    }
}
