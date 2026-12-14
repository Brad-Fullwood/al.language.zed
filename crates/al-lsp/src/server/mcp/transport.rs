//! The output queue and the limits of the MCP stdio loop.
//!
//! One task owns the output. Everything else hands it whole frames, so a
//! frame is written in full or not at all, whichever call is cancelled. The
//! queue counts bytes: a sender waits while the client has that much unread.

use std::any::Any;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;

/// What one MCP session holds in memory for its client.
#[derive(Debug, Clone, Copy)]
pub(super) struct SessionLimits {
    /// Tool calls that run or wait for a slot. A call over it is refused.
    pub(super) calls: usize,
    /// Bytes of the request lines of those calls. One line is accepted
    /// whatever its size when no other call is admitted.
    pub(super) request_bytes: usize,
    /// Bytes of tool answers the client has not read. A call keeps its slot
    /// until its answer is written.
    pub(super) answer_bytes: usize,
    /// Bytes of every other reply the client has not read. Separate from
    /// `answer_bytes`, so unread tool answers do not stop the loop that
    /// handles cancellations.
    pub(super) reply_bytes: usize,
    /// How long running calls may take to answer after the client closed its
    /// end of the input, and to stop after a failure.
    pub(super) grace: Duration,
}

impl Default for SessionLimits {
    fn default() -> Self {
        Self {
            calls: 256,
            request_bytes: super::MAX_MCP_MESSAGE_SIZE,
            answer_bytes: 64 * 1024 * 1024,
            reply_bytes: 8 * 1024 * 1024,
            grace: Duration::from_secs(2),
        }
    }
}

/// The run slot of a tool call, shared with the blocking work it started.
pub(super) type Slot = Arc<dyn Any + Send + Sync>;

struct QueuedFrame {
    line: Vec<u8>,
    // Both are given back when the frame has been written.
    _room: OwnedSemaphorePermit,
    _slot: Option<Slot>,
}

/// Hands frames to the writer task, within one byte allowance.
pub(super) struct FrameSender {
    frames: mpsc::UnboundedSender<QueuedFrame>,
    room: Arc<Semaphore>,
    allowance: u32,
}

impl Clone for FrameSender {
    fn clone(&self) -> Self {
        Self {
            frames: self.frames.clone(),
            room: Arc::clone(&self.room),
            allowance: self.allowance,
        }
    }
}

impl FrameSender {
    fn new(frames: mpsc::UnboundedSender<QueuedFrame>, bytes: usize) -> Self {
        let allowance = u32::try_from(bytes).unwrap_or(u32::MAX).max(1);
        Self {
            frames,
            room: Arc::new(Semaphore::new(allowance as usize)),
            allowance,
        }
    }

    /// Queue one frame, waiting until the client has read enough. A frame
    /// larger than the allowance waits for an empty queue. Dropping the future
    /// while it waits queues nothing.
    ///
    /// `slot` is released once the frame is written.
    pub(super) async fn send(
        &self,
        frame: &serde_json::Value,
        slot: Option<Slot>,
    ) -> std::io::Result<()> {
        let mut line = frame.to_string().into_bytes();
        line.push(b'\n');
        let bytes = u32::try_from(line.len()).unwrap_or(u32::MAX);
        let room = Arc::clone(&self.room)
            .acquire_many_owned(bytes.min(self.allowance))
            .await
            .map_err(|_| output_closed())?;
        self.frames
            .send(QueuedFrame {
                line,
                _room: room,
                _slot: slot,
            })
            .map_err(|_| output_closed())
    }
}

pub(super) fn output_closed() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::BrokenPipe,
        "the MCP client closed the output",
    )
}

/// The two queues of a session and the task that writes them.
pub(super) struct Output {
    pub(super) answers: FrameSender,
    pub(super) replies: FrameSender,
    /// Ends with the first write error, or with `Ok` once every sender is gone.
    pub(super) writer: JoinHandle<std::io::Result<()>>,
}

/// Start the writer task.
///
/// A failed write is final. The task closes `call_slots` before it gives back
/// the slot of the call whose answer failed, so no waiting call starts.
pub(super) fn start_writer<W>(
    mut out: W,
    limits: &SessionLimits,
    call_slots: Arc<Semaphore>,
) -> Output
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (frames, mut queue) = mpsc::unbounded_channel::<QueuedFrame>();
    let answers = FrameSender::new(frames.clone(), limits.answer_bytes);
    let replies = FrameSender::new(frames, limits.reply_bytes);
    let rooms = [Arc::clone(&answers.room), Arc::clone(&replies.room)];
    let writer = tokio::spawn(async move {
        while let Some(frame) = queue.recv().await {
            let written = async {
                out.write_all(&frame.line).await?;
                out.flush().await
            }
            .await;
            if let Err(error) = written {
                call_slots.close();
                for room in &rooms {
                    room.close();
                }
                return Err(error);
            }
        }
        Ok(())
    });
    Output {
        answers,
        replies,
        writer,
    }
}
