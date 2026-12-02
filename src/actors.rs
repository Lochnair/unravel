// SPDX-FileCopyrightText: 2026-Present Nils Andreas Svee mailto:contact@lochnair.net (github @Lochnair)
//
// SPDX-License-Identifier: MPL-2.0

//! A small actor runtime on tokio channels. An actor is a state struct that
//! implements [`Message`] once per message it accepts; callers reach it
//! through an [`ActorRef`]. Each actor has two queues, and takes priority
//! mail before normal mail.
//!
//! State that only matters at its latest value, such as clock steps or traffic
//! rates, belongs in a `watch` the actor reads when it handles a message, not
//! in the mailbox.

use std::{future::Future, marker::PhantomData, pin::Pin};

use tokio::{
    sync::{
        mpsc::{self, error::TrySendError},
        oneshot,
    },
    task::JoinHandle,
};

use crate::error::ChannelClosed;

pub(crate) trait Actor: Send + Sized + 'static {
    /// Runs once the mailbox has closed and drained, or after a handler for
    /// a told message failed.
    fn stopped(&mut self) -> impl Future<Output = anyhow::Result<()>> + Send {
        async { Ok(()) }
    }
}

/// The queue a message waits in. Priority mail overtakes normal mail sent
/// before it, so only put messages there whose order against normal mail
/// doesn't matter.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lane {
    Normal,
    Priority,
}

pub(crate) trait Message<M: Send + 'static>: Actor {
    type Reply: Send + 'static;
    const LANE: Lane = Lane::Normal;

    fn handle(&mut self, message: M) -> impl Future<Output = Self::Reply> + Send;
}

/// The reply of a told message. Nobody reads it, so an error stops the actor.
pub(crate) trait Outcome {
    fn into_result(self) -> anyhow::Result<()>;
}

impl Outcome for () {
    fn into_result(self) -> anyhow::Result<()> {
        Ok(())
    }
}

impl<T> Outcome for anyhow::Result<T> {
    fn into_result(self) -> anyhow::Result<()> {
        self.map(drop)
    }
}

type Handling<'a> = Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>>;
type Letter<A> = Box<dyn Envelope<A>>;

trait Envelope<A>: Send {
    fn deliver<'a>(self: Box<Self>, actor: &'a mut A) -> Handling<'a>;
}

struct Tell<M>(M);

impl<A, M> Envelope<A> for Tell<M>
where
    A: Message<M>,
    A::Reply: Outcome,
    M: Send + 'static,
{
    fn deliver<'a>(self: Box<Self>, actor: &'a mut A) -> Handling<'a> {
        let Tell(message) = *self;
        Box::pin(async move { actor.handle(message).await.into_result() })
    }
}

struct Ask<M, R>(M, oneshot::Sender<R>);

impl<A, M, R> Envelope<A> for Ask<M, R>
where
    A: Message<M, Reply = R>,
    M: Send + 'static,
    R: Send + 'static,
{
    fn deliver<'a>(self: Box<Self>, actor: &'a mut A) -> Handling<'a> {
        let Ask(message, reply) = *self;
        Box::pin(async move {
            // An asker that gave up doesn't concern the actor.
            let _ = reply.send(actor.handle(message).await);
            Ok(())
        })
    }
}

pub(crate) struct ActorRef<A> {
    normal: mpsc::Sender<Letter<A>>,
    priority: mpsc::Sender<Letter<A>>,
}

impl<A> Clone for ActorRef<A> {
    fn clone(&self) -> Self {
        Self {
            normal: self.normal.clone(),
            priority: self.priority.clone(),
        }
    }
}

impl<A: Actor> ActorRef<A> {
    fn lane<M: Send + 'static>(&self) -> &mpsc::Sender<Letter<A>>
    where
        A: Message<M>,
    {
        match <A as Message<M>>::LANE {
            Lane::Normal => &self.normal,
            Lane::Priority => &self.priority,
        }
    }

    /// Queues `message`, waiting for room.
    pub(crate) async fn tell<M: Send + 'static>(&self, message: M) -> Result<(), ChannelClosed>
    where
        A: Message<M>,
        <A as Message<M>>::Reply: Outcome,
    {
        self.lane::<M>()
            .send(Box::new(Tell(message)))
            .await
            .map_err(|_| ChannelClosed)
    }

    /// Queues `message` if there's room now.
    pub(crate) fn try_tell<M: Send + 'static>(&self, message: M) -> Result<(), TrySendError<()>>
    where
        A: Message<M>,
        <A as Message<M>>::Reply: Outcome,
    {
        self.lane::<M>()
            .try_send(Box::new(Tell(message)))
            .map_err(|error| match error {
                TrySendError::Full(_) => TrySendError::Full(()),
                TrySendError::Closed(_) => TrySendError::Closed(()),
            })
    }

    /// Room for one `M` if there's some now, so the message is only built
    /// when it can be sent.
    pub(crate) fn try_reserve<M: Send + 'static>(&self) -> Option<Slot<'_, A, M>>
    where
        A: Message<M>,
        <A as Message<M>>::Reply: Outcome,
    {
        Some(Slot {
            permit: self.lane::<M>().try_reserve().ok()?,
            message: PhantomData,
        })
    }

    /// A reference that doesn't keep the actor alive, for its own timers.
    pub(crate) fn downgrade(&self) -> WeakActorRef<A> {
        WeakActorRef {
            normal: self.normal.downgrade(),
            priority: self.priority.downgrade(),
        }
    }

    /// Queues `message` and waits for the actor's reply.
    pub(crate) async fn ask<M: Send + 'static>(
        &self,
        message: M,
    ) -> Result<<A as Message<M>>::Reply, ChannelClosed>
    where
        A: Message<M>,
    {
        let (reply, replied) = oneshot::channel();
        self.lane::<M>()
            .send(Box::new(Ask(message, reply)))
            .await
            .map_err(|_| ChannelClosed)?;
        replied.await.map_err(|_| ChannelClosed)
    }
}

pub(crate) struct Slot<'a, A, M> {
    permit: mpsc::Permit<'a, Letter<A>>,
    message: PhantomData<fn(M)>,
}

impl<A, M> Slot<'_, A, M>
where
    A: Message<M>,
    A::Reply: Outcome,
    M: Send + 'static,
{
    pub(crate) fn tell(self, message: M) {
        self.permit.send(Box::new(Tell(message)));
    }
}

pub(crate) struct WeakActorRef<A> {
    normal: mpsc::WeakSender<Letter<A>>,
    priority: mpsc::WeakSender<Letter<A>>,
}

impl<A> WeakActorRef<A> {
    /// The actor, unless every [`ActorRef`] is gone.
    pub(crate) fn upgrade(&self) -> Option<ActorRef<A>> {
        Some(ActorRef {
            normal: self.normal.upgrade()?,
            priority: self.priority.upgrade()?,
        })
    }
}

/// The receiving end of an actor's queues. Creating it before the actor lets
/// senders be handed out first.
pub(crate) struct Mailbox<A> {
    normal: mpsc::Receiver<Letter<A>>,
    priority: mpsc::Receiver<Letter<A>>,
    weak: WeakActorRef<A>,
}

pub(crate) fn mailbox<A: Actor>(capacity: usize) -> (ActorRef<A>, Mailbox<A>) {
    let (normal, normal_rx) = mpsc::channel(capacity);
    let (priority, priority_rx) = mpsc::channel(capacity);
    let actor_ref = ActorRef { normal, priority };
    let weak = actor_ref.downgrade();
    (
        actor_ref,
        Mailbox {
            normal: normal_rx,
            priority: priority_rx,
            weak,
        },
    )
}

impl<A: Actor> Mailbox<A> {
    /// A reference to this mailbox's actor that doesn't keep it alive.
    pub(crate) fn downgrade(&self) -> WeakActorRef<A> {
        WeakActorRef {
            normal: self.weak.normal.clone(),
            priority: self.weak.priority.clone(),
        }
    }

    /// Whether every [`ActorRef`] is gone.
    pub(crate) fn is_closed(&self) -> bool {
        self.normal.is_closed()
    }

    /// Handles mail until every [`ActorRef`] is gone, or a told message fails.
    pub(crate) async fn run(mut self, mut actor: A) -> anyhow::Result<()> {
        let handled: anyhow::Result<()> = async {
            loop {
                let letter = tokio::select! {
                    biased;
                    Some(letter) = self.priority.recv() => letter,
                    Some(letter) = self.normal.recv() => letter,
                    else => return Ok(()),
                };
                letter.deliver(&mut actor).await?;
            }
        }
        .await;
        let stopped = actor.stopped().await;
        handled.and(stopped)
    }

    /// Handles mail while `inputs` feeds it, on the current task. Once the
    /// inputs end and drop their references, the actor drains its mailbox and
    /// stops. If the actor stops first, its result is the result: an inputs
    /// future holding only a [`WeakActorRef`] doesn't keep it running.
    pub(crate) async fn feed(
        self,
        actor: A,
        inputs: impl Future<Output = anyhow::Result<()>>,
    ) -> anyhow::Result<()> {
        let running = self.run(actor);
        tokio::pin!(running);
        let fed = tokio::select! {
            biased;
            stopped = &mut running => return stopped,
            fed = inputs => fed,
        };
        let stopped = running.await;
        stopped.and(fed)
    }
}

/// Runs `actor` on its own task.
pub(crate) fn spawn<A: Actor>(
    actor: A,
    capacity: usize,
) -> (ActorRef<A>, JoinHandle<anyhow::Result<()>>) {
    let (actor_ref, mailbox) = mailbox(capacity);
    (actor_ref, tokio::spawn(mailbox.run(actor)))
}
