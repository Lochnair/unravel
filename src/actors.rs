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
        $vis:vis $actor:ident, $handle:ident, $mail:ident for $state:ty $(, priority = $priority:literal)?;
        tell { $($tv:ident($tm:ty) => $tell:ident;)* }
        ask { $($av:ident($am:ty) -> $ret:ty => $ask:ident $(with $timeout:expr)?;)* }
    ) => {

        struct $actor($state);

        impl rsactor::Actor for $actor {
            type Args = $state;
            type Error = std::convert::Infallible;
            type IdleEvent = ();

            async fn on_start(state: $state, _: &rsactor::ActorRef<Self>) -> Result<Self, Self::Error> {
                Ok(Self(state))
            }
        }

        $(impl rsactor::Message<$tm> for $actor {
            type Reply = ();
            async fn handle(&mut self, message: $tm, _: &rsactor::ActorRef<Self>) {
                self.0.$tell(message).await;
            }
        })*

        $(impl rsactor::Message<$am> for $actor {
            type Reply = anyhow::Result<$ret>;
            async fn handle(&mut self, message: $am, _: &rsactor::ActorRef<Self>) -> Self::Reply {
                self.0.$ask(message).await
            }
        })*

        #[derive(Clone)]
        $vis struct $handle(rsactor::ActorRef<$actor>);

        impl $actor {
            async fn spawn(state: $state, capacity: usize) -> anyhow::Result<($handle, $crate::actors::ActorTask)> {
                let options = rsactor::SpawnOptions::new().mailbox_capacity(capacity);
                $(let options = if $priority { options.with_priority() } else { options };)?
                let (reference, task) = rsactor::spawn_with_options::<Self>(state, options);
                Ok(($handle(reference), $crate::actors::ActorTask::new(task, |result| {
                    result.into_result()?;
                    Ok(())
                })))
            }
        }

        impl $handle {
            $(pub(crate) async fn $tell(&self, message: $tm) -> anyhow::Result<()> {
                self.0.tell(message).await.map_err(|_| $crate::error::ChannelClosed.into())
            })*
            $(pub(crate) async fn $ask(&self, message: $am) -> anyhow::Result<$ret> {
                $crate::actors::request!(self.0, message $(, $timeout)?)?
            })*
        }

    };
}
pub(crate) use actor;

macro_rules! request {
    ($actor:expr, $message:expr, $timeout:expr) => {
        $actor
            .ask_priority($message, $timeout)
            .await
            .map_err(anyhow::Error::from)
    };
    ($actor:expr, $message:expr) => {
        $actor
            .ask($message)
            .await
            .map_err(|_| $crate::error::ChannelClosed)
    };
}
pub(crate) use request;
