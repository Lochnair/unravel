// SPDX-FileCopyrightText: 2026-Present Nils Andreas Svee mailto:contact@lochnair.net (github @Lochnair)
//
// SPDX-License-Identifier: MPL-2.0

//! Glue between ractor actors and the daemon. Every actor is a ractor
//! `Actor` with a message enum, handled in `handle` against its state;
//! callers hold its `ActorRef` directly.
//!
//! ractor actors run until they are stopped, not until their references are
//! gone. The supervisor spawns every worker linked to itself: a handler that
//! fails stops its actor, and the supervisor hears of it through
//! `handle_supervisor_evt`. Inputs from outside the actor system are cast in
//! by tasks the actor starts in `post_start` and aborts in `post_stop`.

use ractor::{Actor, ActorCell, ActorProcessingErr, ActorRef};

use crate::error::ChannelClosed;

/// Spawns `actor` linked to `supervisor`.
pub(crate) async fn spawn_linked<A: Actor>(
    actor: A,
    args: A::Arguments,
    supervisor: ActorCell,
) -> anyhow::Result<ActorRef<A::Msg>> {
    let (actor, _) = A::spawn_linked(None, actor, args, supervisor)
        .await
        .map_err(|error| anyhow::anyhow!("Spawning actor: {error}"))?;
    Ok(actor)
}

/// A handler's error, back as an `anyhow` error. A closed channel stays
/// recognisable as one.
pub(crate) fn error(error: ActorProcessingErr) -> anyhow::Error {
    match error.downcast::<ChannelClosed>() {
        Ok(closed) => anyhow::Error::new(*closed),
        Err(error) => anyhow::Error::from_boxed(error),
    }
}

/// The reply to a `call`, or [`ChannelClosed`] if the actor is gone.
pub(crate) fn reply<T, M>(called: Result<T, ractor::RactorErr<M>>) -> Result<T, ChannelClosed> {
    called.map_err(|_| ChannelClosed)
}
