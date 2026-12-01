// SPDX-FileCopyrightText: 2026-Present Nils Andreas Svee mailto:contact@lochnair.net (github @Lochnair)
//
// SPDX-License-Identifier: MPL-2.0

use super::{ReflectorInput, ReflectorInputs, ReflectorManager};
use kameo::{
    Actor,
    actor::{ActorRef, Spawn},
    error::SendError,
    mailbox,
    message::{Context, Message},
};
use std::convert::Infallible;

impl Actor for ReflectorManager {
    type Args = Self;
    type Error = Infallible;

    async fn on_start(state: Self, _: ActorRef<Self>) -> Result<Self, Infallible> {
        Ok(state)
    }
}

impl Message<ReflectorInput> for ReflectorManager {
    type Reply = anyhow::Result<()>;

    async fn handle(
        &mut self,
        input: ReflectorInput,
        _: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        self.handle(input)
    }
}

impl ReflectorManager {
    pub(crate) async fn run(self, mut inputs: ReflectorInputs) -> anyhow::Result<()> {
        let prepared = Self::prepare_with_mailbox(mailbox::bounded(1));
        let actor = prepared.actor_ref().clone();
        let mut maintenance = ReflectorInputs::maintenance_timer();

        // Poll the actor in this worker so dropping the worker also drops the actor.
        tokio::select! {
            stopped = prepared.run(self) => {
                let (_, reason) = stopped.map_err(|error| anyhow::anyhow!("starting reflector actor: {error}"))?;
                anyhow::bail!("reflector actor stopped unexpectedly: {reason:?}");
            }
            result = async {
                loop {
                    let input = inputs.next(&mut maintenance).await?;
                    match actor.ask(input).await {
                        Ok(()) => {}
                        Err(SendError::HandlerError(error)) => return Err(error),
                        Err(error) => anyhow::bail!("sending reflector actor input: {error}"),
                    }
                }
            } => result,
        }
    }
}
