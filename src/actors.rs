// SPDX-FileCopyrightText: 2026-Present Nils Andreas Svee mailto:contact@lochnair.net (github @Lochnair)
//
// SPDX-License-Identifier: MPL-2.0

//! Mailbox and task wiring. Each worker declares its concrete message protocol
//! beside its state and handlers.

use std::{future::Future, pin::Pin};
use tokio::task::JoinHandle;

/// Owns the actor task while an I/O subscription is feeding its mailbox.
pub(crate) struct ActorTask {
    cancel: Option<Box<dyn FnOnce() + Send>>,
    finished: Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>>,
}

impl ActorTask {
    pub(crate) fn new<T: Send + 'static>(
        task: JoinHandle<T>,
        outcome: impl FnOnce(T) -> anyhow::Result<()> + Send + 'static,
    ) -> Self {
        let abort = task.abort_handle();
        Self::watch(async move { outcome(task.await?) }, move || abort.abort())
    }

    pub(crate) fn watch(
        finished: impl Future<Output = anyhow::Result<()>> + Send + 'static,
        cancel: impl FnOnce() + Send + 'static,
    ) -> Self {
        Self {
            cancel: Some(Box::new(cancel)),
            finished: Box::pin(finished),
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
        if let Some(cancel) = self.cancel.take() {
            cancel();
        }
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

pub(crate) type Parent = kameo::actor::ActorRef<crate::app::SupervisorActor>;
tokio::task_local!(pub(crate) static PARENT: Parent);

macro_rules! actor {
    (
        $actor_vis:vis $actor:ident, $vis:vis $handle:ident, $mail:ident for $state:ty;
        tell { $($tv:ident($tm:ty) => $tell:ident;)* }
        ask { $($av:ident($am:ty) -> $ret:ty => $ask:ident;)* }
    ) => {

        $actor_vis struct $actor($state);

        impl kameo::Actor for $actor {
            type Args = $state;
            type Error = std::convert::Infallible;

            async fn on_start(state: $state, _: kameo::actor::ActorRef<Self>) -> Result<Self, Self::Error> {
                Ok(Self(state))
            }

            async fn on_link_died(
                &mut self,
                _: kameo::actor::WeakActorRef<Self>,
                _: kameo::actor::ActorId,
                _: kameo::error::ActorStopReason,
            ) -> Result<std::ops::ControlFlow<kameo::error::ActorStopReason>, Self::Error> {
                // The app uses the worker's terminal result to coordinate cleanup.
                Ok(std::ops::ControlFlow::Continue(()))
            }
        }

        $(impl kameo::message::Message<$tm> for $actor {
            type Reply = ();
            async fn handle(&mut self, message: $tm, _: &mut kameo::message::Context<Self, ()>) {
                self.0.$tell(message).await;
            }
        })*

        $(impl kameo::message::Message<$am> for $actor {
            type Reply = anyhow::Result<$ret>;
            async fn handle(&mut self, message: $am, _: &mut kameo::message::Context<Self, Self::Reply>) -> Self::Reply {
                self.0.$ask(message).await
            }
        })*

        #[derive(Clone)]
        $vis struct $handle(kameo::actor::ActorRef<$actor>);

        impl $actor {
            async fn spawn(state: $state, capacity: usize) -> anyhow::Result<($handle, $crate::actors::ActorTask)> {
                use kameo::actor::Spawn;
                if let Ok(parent) = $crate::actors::PARENT.try_with(Clone::clone) {
                    let state = std::sync::Mutex::new(Some(state));
                    let reference = Self::supervise_with(&parent, move || {
                        state.lock().expect("actor state mutex poisoned").take()
                            .expect("a child with RestartPolicy::Never starts once")
                    })
                    .restart_policy(kameo::supervision::RestartPolicy::Never)
                    .spawn_with_mailbox(kameo::mailbox::bounded(capacity)).await;
                    let running = reference.clone();
                    let cancel = reference.clone();
                    let task = $crate::actors::ActorTask::watch(async move {
                        let reason = running.wait_for_shutdown_result().await
                            .map_err(|error| anyhow::anyhow!("{error}"))?;
                        anyhow::ensure!(reason.is_normal(), "{reason}");
                        Ok(())
                    }, move || cancel.kill());
                    return Ok(($handle(reference), task));
                }
                let prepared = Self::prepare_with_mailbox(kameo::mailbox::bounded(capacity));
                let reference = prepared.actor_ref().clone();
                let task = prepared.spawn(state);
                Ok(($handle(reference), $crate::actors::ActorTask::new(task, |result| {
                    let (_, reason) = result.map_err(|error| anyhow::anyhow!("{error}"))?;
                    anyhow::ensure!(reason.is_normal(), "{reason}");
                    Ok(())
                })))
            }
        }

        impl $handle {
            $(pub(crate) async fn $tell(&self, message: $tm) -> anyhow::Result<()> {
                self.0.tell(message).await.map_err(|_| $crate::error::ChannelClosed.into())
            })*
            $(pub(crate) async fn $ask(&self, message: $am) -> anyhow::Result<$ret> {
                match self.0.ask(message).await {
                    Ok(reply) => Ok(reply),
                    Err(kameo::error::SendError::HandlerError(error)) => Err(error),
                    Err(_) => Err($crate::error::ChannelClosed.into()),
                }
            })*
        }

    };
}
pub(crate) use actor;
