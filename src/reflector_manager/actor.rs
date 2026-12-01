// SPDX-FileCopyrightText: 2026-Present Nils Andreas Svee mailto:contact@lochnair.net (github @Lochnair)
//
// SPDX-License-Identifier: MPL-2.0

use super::{ReflectorInput, ReflectorInputs, ReflectorManager};
use futures_util::stream;
use rsactor::{Actor, ActorRef, ActorWeak, SpawnOptions};

struct ReflectorActor(ReflectorManager);

impl Actor for ReflectorActor {
    type Args = (ReflectorManager, ReflectorInputs);
    type Error = anyhow::Error;
    type IdleEvent = anyhow::Result<ReflectorInput>;

    async fn on_start((state, inputs): Self::Args, actor: &ActorRef<Self>) -> anyhow::Result<Self> {
        let maintenance = ReflectorInputs::maintenance_timer();
        actor
            .subscribe_idle(stream::unfold(
                (inputs, maintenance),
                |(mut inputs, mut maintenance)| async move {
                    let input = inputs.next(&mut maintenance).await;
                    Some((input, (inputs, maintenance)))
                },
            ))
            .map_err(|error| anyhow::anyhow!("subscribing reflector actor inputs: {error}"))?;
        Ok(Self(state))
    }

    async fn on_idle(&mut self, input: Self::IdleEvent, _: &ActorWeak<Self>) -> anyhow::Result<()> {
        self.0.handle(input?)
    }
}

impl ReflectorManager {
    pub(crate) async fn run(self, inputs: ReflectorInputs) -> anyhow::Result<()> {
        // Dropping the only strong reference on cancellation ends the actor.
        let (_actor, task) = rsactor::spawn_with_options::<ReflectorActor>(
            (self, inputs),
            SpawnOptions::default().with_idle(),
        );
        task.await?.into_result()?;
        anyhow::bail!("reflector actor stopped unexpectedly");
    }
}
