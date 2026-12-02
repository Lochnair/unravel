// SPDX-FileCopyrightText: 2026-Present Nils Andreas Svee mailto:contact@lochnair.net (github @Lochnair)
//
// SPDX-License-Identifier: MPL-2.0

//! Glue between kameo actors and the daemon's tasks. Every actor implements
//! kameo's `Actor`, and `Message<M>` once per message it accepts, on its own
//! state; callers hold its `ActorRef` directly.
//!
//! kameo's mailbox has a single queue. Inputs that must overtake queued mail
//! (clock steps, plan changes, flush deadlines) are awaited in the actor's own
//! [`kameo::Actor::next`], ahead of the mailbox, and handled as mail through
//! [`own_mail`].

use std::future::Future;

use kameo::{
    Actor,
    actor::{ActorRef, Spawn, WeakActorRef},
    error::{ActorStopReason, PanicError, SendError},
    mailbox::{self, Signal},
    message::Message,
};

use crate::error::ChannelClosed;

/// Runs `actor` on the current task while `inputs` feeds it. Once the inputs
/// end and drop their references, the actor drains its mailbox and stops. If
/// the actor stops first, its result is the result.
pub(crate) async fn feed<A, F>(
    capacity: usize,
    actor: A,
    inputs: impl FnOnce(ActorRef<A>) -> F,
) -> anyhow::Result<()>
where
    A: Actor<Args = A>,
    F: Future<Output = anyhow::Result<()>>,
{
    let prepared = A::prepare_with_mailbox(mailbox::bounded(capacity));
    let inputs = inputs(prepared.actor_ref().clone());
    let running = prepared.run(actor);
    tokio::pin!(running);
    let fed = tokio::select! {
        biased;
        stopped = &mut running => return outcome(stopped),
        fed = inputs => fed,
    };
    outcome(running.await).and(fed)
}

/// How an actor run on the current task ended.
pub(crate) fn outcome<A>(stopped: Result<(A, ActorStopReason), PanicError>) -> anyhow::Result<()> {
    match stopped {
        Ok((_, reason)) => stop_reason(reason),
        Err(panic) => Err(handler_error(&panic)),
    }
}

/// Only a normal stop is a success. A told handler that returned an error
/// stops its actor as panicked, carrying that error.
pub(crate) fn stop_reason(reason: ActorStopReason) -> anyhow::Result<()> {
    match reason {
        ActorStopReason::Normal => Ok(()),
        ActorStopReason::Panicked(panic) => Err(handler_error(&panic)),
        reason => Err(anyhow::anyhow!("{reason}")),
    }
}

/// The handler's own error, rebuilt, since kameo keeps it shared. A closed
/// channel stays recognisable for signal teardown.
fn handler_error(panic: &PanicError) -> anyhow::Error {
    panic
        .with_downcast_ref(|error: &anyhow::Error| {
            let message = format!("{error:#}");
            if error.chain().any(|cause| cause.is::<ChannelClosed>()) {
                anyhow::Error::new(ChannelClosed).context(message)
            } else {
                anyhow::anyhow!(message)
            }
        })
        .unwrap_or_else(|| anyhow::anyhow!("{panic}"))
}

/// An asked handler's own error, or [`ChannelClosed`] if the actor is gone.
pub(crate) fn reply<T, M>(asked: Result<T, SendError<M, anyhow::Error>>) -> anyhow::Result<T> {
    asked.map_err(|error| match error {
        SendError::HandlerError(error) => error,
        _ => ChannelClosed.into(),
    })
}

/// `message`, delivered to the actor from its own [`kameo::Actor::next`] as
/// if it had told it to itself. `None` once nothing can send it mail.
pub(crate) fn own_mail<A, M>(actor: &WeakActorRef<A>, message: M) -> Option<Signal<A>>
where
    A: Message<M>,
    M: Send + 'static,
{
    Some(Signal::Message {
        message: Box::new(message),
        actor_ref: actor.upgrade()?,
        reply: None,
        sent_within_actor: true,
        message_name: <A as Message<M>>::name(),
    })
}
