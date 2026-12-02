// SPDX-FileCopyrightText: 2026-Present Nils Andreas Svee mailto:contact@lochnair.net (github @Lochnair)
//
// SPDX-License-Identifier: MPL-2.0

//! Glue between rsactor actors and the daemon's tasks. Every actor implements
//! rsactor's `Actor`, and `Message<T>` once per message other actors send it,
//! on its own state; callers hold its `ActorRef` directly.
//!
//! Inputs from outside the actor system (timers, watches, the measurement
//! broadcast) are idle streams the actor subscribes to and handles in
//! `on_idle`. An error there stops the actor as `FailurePhase::OnIdle`, after
//! its `on_stop` has run. The streams hold no reference to the actor, so they
//! never keep it alive.

use std::{future::Future, time::Duration};

use futures::FutureExt;
use rsactor::{Actor, ActorRef, ActorResult, Message};
use tokio::task::JoinHandle;

/// How long a priority message may wait for the actor to take it.
pub(crate) const PRIORITY_TIMEOUT: Duration = Duration::from_secs(10);

/// Queues `message` if `actor` has room for it now. rsactor has no try-tell;
/// a tell polled once is one, as dropping a waiting send drops its message.
pub(crate) fn try_tell<A, M>(actor: &ActorRef<A>, message: M) -> bool
where
    A: Message<M>,
    M: Send + 'static,
{
    // Outside tokio's cooperative budget, the poll only fails on a full mailbox.
    tokio::task::unconstrained(actor.tell(message))
        .now_or_never()
        .is_some_and(|told| told.is_ok())
}

/// Waits for `actor` to stop, or for `until`. In the second case, drops the
/// last strong reference so the actor runs `on_stop` and stops, then waits
/// for that.
pub(crate) async fn run_until<A>(
    actor: ActorRef<A>,
    mut task: JoinHandle<ActorResult<A>>,
    until: impl Future<Output = anyhow::Result<()>>,
) -> anyhow::Result<()>
where
    A: Actor<Error = anyhow::Error>,
{
    let until = tokio::select! {
        biased;
        stopped = &mut task => return outcome(stopped),
        until = until => until,
    };
    drop(actor);
    outcome(task.await).and(until)
}

/// How an actor's task ended.
pub(crate) fn outcome<A>(
    stopped: Result<ActorResult<A>, tokio::task::JoinError>,
) -> anyhow::Result<()>
where
    A: Actor<Error = anyhow::Error>,
{
    stopped?.into_result().map(drop)
}

/// Feeds `inputs` to `actor`'s `on_idle`.
pub(crate) fn subscribe<A, S>(actor: &ActorRef<A>, inputs: S) -> anyhow::Result<()>
where
    A: Actor,
    S: futures::Stream<Item = A::IdleEvent> + Send + 'static,
{
    actor
        .subscribe_idle(inputs)
        .map_err(|error| anyhow::anyhow!("Subscribing actor inputs: {}", error.into_parts().0))
}
