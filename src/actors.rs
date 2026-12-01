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

pub(crate) type Parent = ractor::ActorCell;
tokio::task_local!(pub(crate) static PARENT: Parent);

macro_rules! actor {
    (
        $actor_vis:vis $actor:ident, $vis:vis $handle:ident, $mail:ident for $state:ty;
        tell { $($tv:ident($tm:ty) => $tell:ident;)* }
        ask { $($av:ident($am:ty) -> $ret:ty => $ask:ident;)* }
    ) => {

        enum $mail {
            $($tv($tm, tokio::sync::OwnedSemaphorePermit),)*
            $($av($am, ractor::RpcReplyPort<anyhow::Result<$ret>>, tokio::sync::OwnedSemaphorePermit),)*
        }

        $actor_vis struct $actor;

        impl ractor::Actor for $actor {
            type Msg = $mail;
            type State = $state;
            type Arguments = $state;

            async fn pre_start(&self, _: ractor::ActorRef<$mail>, state: $state)
                -> Result<$state, ractor::ActorProcessingErr>
            {
                Ok(state)
            }

            async fn handle_supervisor_evt(
                &self,
                _: ractor::ActorRef<$mail>,
                _: ractor::SupervisionEvent,
                _: &mut $state,
            ) -> Result<(), ractor::ActorProcessingErr> {
                // The app waits for the worker outcome and performs ordered cleanup.
                Ok(())
            }

            async fn handle(&self, _: ractor::ActorRef<$mail>, message: $mail, state: &mut $state)
                -> Result<(), ractor::ActorProcessingErr>
            {
                match message {
                    $($mail::$tv(message, _slot) => state.$tell(message).await,)*
                    $($mail::$av(message, reply, _slot) => {
                        let _ = reply.send(state.$ask(message).await);
                    })*
                }
                Ok(())
            }
        }

        #[derive(Clone)]
        $vis struct $handle {
            actor: ractor::ActorRef<$mail>,
            // Charge each admitted message until it has been handled or dropped.
            slots: std::sync::Arc<tokio::sync::Semaphore>,
        }

        impl $actor {
            async fn spawn(state: $state, capacity: usize) -> anyhow::Result<($handle, $crate::actors::ActorTask)> {
                use ractor::Actor;
                let (actor, task) = match $crate::actors::PARENT.try_with(Clone::clone) {
                    Ok(parent) => Self::spawn_linked(None, Self, state, parent).await?,
                    Err(_) => <Self as Actor>::spawn(None, Self, state).await?,
                };
                let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(capacity));
                Ok(($handle { actor, slots }, $crate::actors::ActorTask::new(task, |()| Ok(()))))
            }
        }

        impl $handle {
            $(pub(crate) async fn $tell(&self, message: $tm) -> anyhow::Result<()> {
                let slot = self.slots.clone().acquire_owned().await?;
                self.actor.cast($mail::$tv(message, slot)).map_err(|_| $crate::error::ChannelClosed.into())
            })*
            $(pub(crate) async fn $ask(&self, message: $am) -> anyhow::Result<$ret> {
                let slot = self.slots.clone().acquire_owned().await?;
                match self.actor.call(|reply| $mail::$av(message, reply, slot), None).await {
                    Ok(ractor::rpc::CallResult::Success(result)) => result,
                    _ => Err($crate::error::ChannelClosed.into()),
                }
            })*
        }

    };
}
pub(crate) use actor;
