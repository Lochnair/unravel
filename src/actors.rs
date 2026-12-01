// SPDX-FileCopyrightText: 2026-Present Nils Andreas Svee mailto:contact@lochnair.net (github @Lochnair)
//
// SPDX-License-Identifier: MPL-2.0

//! Mailbox and task wiring. Each worker declares its concrete message protocol
//! beside its state and handlers.

use std::{future::Future, pin::Pin};
use tokio::task::{AbortHandle, JoinHandle};

/// Owns the actor task while an I/O subscription is feeding its mailbox.
pub(crate) struct ActorTask {
    abort: AbortHandle,
    finished: Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>>,
}

impl ActorTask {
    pub(crate) fn new<T: Send + 'static>(
        task: JoinHandle<T>,
        outcome: impl FnOnce(T) -> anyhow::Result<()> + Send + 'static,
    ) -> Self {
        Self {
            abort: task.abort_handle(),
            finished: Box::pin(async move { outcome(task.await?) }),
        }
    }

    pub(crate) async fn wait(&mut self) -> anyhow::Result<()> {
        self.finished.as_mut().await
    }

    pub(crate) async fn drive(
        mut self,
        inputs: impl Future<Output = anyhow::Result<()>>,
    ) -> anyhow::Result<()> {
        tokio::select! {
            biased;
            result = inputs => result,
            stopped = self.wait() => {
                stopped?;
                anyhow::bail!("actor exited while its inputs were open")
            }
        }
    }
}

impl Drop for ActorTask {
    fn drop(&mut self) {
        self.abort.abort();
    }
}

/// Asynchronous worker errors are reported to the owner without adding a reply
/// to each data-plane message.
pub(crate) struct ActorFault(Option<tokio::sync::oneshot::Sender<anyhow::Error>>);

impl ActorFault {
    pub(crate) fn channel() -> (Self, tokio::sync::oneshot::Receiver<anyhow::Error>) {
        let (send, recv) = tokio::sync::oneshot::channel();
        (Self(Some(send)), recv)
    }

    pub(crate) fn report(&mut self, result: anyhow::Result<()>) {
        if let Err(error) = result
            && let Some(send) = self.0.take()
        {
            let _ = send.send(error);
        }
    }
}

macro_rules! actor {
    (
        $vis:vis $actor:ident, $handle:ident, $mail:ident for $state:ty;
        tell { $($tv:ident($tm:ty) => $tell:ident;)* }
        ask { $($av:ident($am:ty) -> $ret:ty => $ask:ident;)* }
    ) => {

        enum $mail {
            $($tv($tm),)*
            $($av($am, tokio::sync::oneshot::Sender<anyhow::Result<$ret>>),)*
        }

        #[derive(Clone)]
        $vis struct $handle(tokio::sync::mpsc::Sender<$mail>);

        struct $actor;
        impl $actor {
            async fn spawn(mut state: $state, capacity: usize) -> anyhow::Result<($handle, $crate::actors::ActorTask)> {
                let (sender, mut receiver) = tokio::sync::mpsc::channel(capacity);
                let task = tokio::spawn(async move {
                    while let Some(message) = receiver.recv().await {
                        match message {
                            $($mail::$tv(message) => state.$tell(message).await,)*
                            $($mail::$av(message, reply) => {
                                let _ = reply.send(state.$ask(message).await);
                            })*
                        }
                    }
                });
                Ok(($handle(sender), $crate::actors::ActorTask::new(task, |()| Ok(()))))
            }
        }

        impl $handle {
            $(pub(crate) async fn $tell(&self, message: $tm) -> anyhow::Result<()> {
                self.0.send($mail::$tv(message)).await.map_err(|_| $crate::error::ChannelClosed.into())
            })*
            $(pub(crate) async fn $ask(&self, message: $am) -> anyhow::Result<$ret> {
                let (reply, received) = tokio::sync::oneshot::channel();
                self.0.send($mail::$av(message, reply)).await.map_err(|_| $crate::error::ChannelClosed)?;
                received.await.map_err(|_| $crate::error::ChannelClosed)?
            })*
        }

    };
}
pub(crate) use actor;
