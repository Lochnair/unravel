// SPDX-FileCopyrightText: 2026-Present Nils Andreas Svee mailto:contact@lochnair.net (github @Lochnair)
//
// SPDX-License-Identifier: MPL-2.0

use super::{ReflectorInput, ReflectorInputs, ReflectorManager};
use ractor::{Actor, ActorProcessingErr, ActorRef, RpcReplyPort, rpc::CallResult};

struct ReflectorActor;

enum Message {
    Input(ReflectorInput, RpcReplyPort<anyhow::Result<()>>),
}

impl Actor for ReflectorActor {
    type Msg = Message;
    type State = ReflectorManager;
    type Arguments = ReflectorManager;

    async fn pre_start(
        &self,
        _: ActorRef<Message>,
        state: ReflectorManager,
    ) -> Result<Self::State, ActorProcessingErr> {
        Ok(state)
    }

    async fn handle(
        &self,
        _: ActorRef<Message>,
        Message::Input(input, reply): Message,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        // The caller may be shutting down and have dropped the reply port.
        let _ = reply.send(state.handle(input));
        Ok(())
    }
}

struct StopOnDrop(ActorRef<Message>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.kill();
    }
}

impl ReflectorManager {
    pub(crate) async fn run(self, mut inputs: ReflectorInputs) -> anyhow::Result<()> {
        let (actor, mut task) = ReflectorActor::spawn(None, ReflectorActor, self).await?;
        let actor = StopOnDrop(actor);
        let mut maintenance = ReflectorInputs::maintenance_timer();

        let result = tokio::select! {
            stopped = &mut task => {
                stopped?;
                anyhow::bail!("reflector actor stopped unexpectedly");
            }
            result = async {
                loop {
                    let input = inputs.next(&mut maintenance).await?;
                    // Wait for each reply so the unbounded mailbox has at most one input.
                    match actor.0.call(|reply| Message::Input(input, reply), None).await? {
                        CallResult::Success(result) => result?,
                        other => anyhow::bail!("reflector actor did not reply: {other:?}"),
                    }
                }
            } => result,
        };

        actor.0.stop(None);
        task.await?;
        result
    }
}
