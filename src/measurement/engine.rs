// SPDX-FileCopyrightText: 2026-Present Nils Andreas Svee mailto:contact@lochnair.net (github @Lochnair)
//
// SPDX-License-Identifier: MPL-2.0

#[cfg(feature = "irtt")]
use super::irtt::IrttDriver;
use super::{
    icmp::IcmpDriver,
    model::{MeasurementEvent, MeasurementTarget},
    plan::{AppliedState, AppliedTarget, MeasurementPlan},
    publisher::MeasurementPublisher,
    scheduler::ProbeScheduler,
};
use crate::{
    error::ChannelClosed, metrics::MetricsSender, settings::NetworkSettings, time::ClockStep,
};
use log::{trace, warn};
use std::{
    collections::HashSet,
    future::{Future, poll_fn},
    pin::Pin,
    task::{Context, Poll},
    time::Instant,
};
use tokio::sync::{broadcast, watch};

/// The sole task that owns protocol execution and all probe scheduling.
pub struct MeasurementEngine {
    scheduler: ProbeScheduler,
    icmp: IcmpDriver,
    #[cfg(feature = "irtt")]
    irtt: IrttDriver,
    plan: MeasurementPlan,
    desired: watch::Receiver<MeasurementPlan>,
    applied: watch::Sender<AppliedState>,
    publisher: MeasurementPublisher,
    stop: watch::Receiver<bool>,
    /// Scratch for each pass's due and withdrawn targets, kept for capacity.
    due: Vec<MeasurementTarget>,
    withdrawn: Vec<MeasurementTarget>,
    timer: Pin<Box<tokio::time::Sleep>>,
    rejected_revision: Option<u64>,
    clock_steps: watch::Receiver<Option<ClockStep>>,
}

impl MeasurementEngine {
    pub fn new(
        settings: &NetworkSettings,
        desired: watch::Receiver<MeasurementPlan>,
        applied: watch::Sender<AppliedState>,
        measurements: broadcast::Sender<MeasurementEvent>,
        stop: watch::Receiver<bool>,
        clock_steps: watch::Receiver<Option<ClockStep>>,
        metrics: MetricsSender,
    ) -> anyhow::Result<Self> {
        let initial = desired.borrow().clone();
        initial.validate()?;
        let mut engine = Self {
            scheduler: ProbeScheduler::new(Instant::now()),
            icmp: IcmpDriver::new(settings)?,
            #[cfg(feature = "irtt")]
            irtt: IrttDriver::new(settings),
            plan: MeasurementPlan {
                revision: 0,
                active_interval: initial.active_interval,
                assignments: Vec::new(),
            },
            desired,
            applied,
            publisher: MeasurementPublisher::new(measurements, metrics),
            stop,
            due: Vec::new(),
            withdrawn: Vec::new(),
            timer: Box::pin(tokio::time::sleep(std::time::Duration::ZERO)),
            rejected_revision: None,
            clock_steps,
        };
        engine.apply(initial)?;
        Ok(engine)
    }

    fn apply(&mut self, plan: MeasurementPlan) -> anyhow::Result<()> {
        plan.validate()?;
        anyhow::ensure!(
            plan.revision >= self.plan.revision,
            "measurement plan revision went backwards"
        );
        anyhow::ensure!(
            plan.revision != self.plan.revision || plan == self.plan,
            "measurement plan changed without a new revision"
        );
        for target in self.scheduler.reconcile(&plan.assignments, Instant::now()) {
            self.discard(&target);
        }
        let targets = plan.assignments.iter().map(|a| a.target.clone()).collect();
        self.icmp.retain(&targets);
        self.publisher.integrity.retain(&targets);
        #[cfg(feature = "irtt")]
        self.irtt.reconcile(
            &plan
                .assignments
                .iter()
                .filter(|a| matches!(a.target, MeasurementTarget::Irtt { .. }))
                .map(|a| a.target.clone())
                .collect::<Vec<_>>(),
            plan.active_interval,
        );
        self.plan = plan;
        self.rejected_revision = None;
        self.publish_status();
        Ok(())
    }

    fn discard(&mut self, target: &MeasurementTarget) {
        self.icmp.discard(target);
        #[cfg(feature = "irtt")]
        self.irtt.discard(target);
    }

    fn is_ready(&self, target: &MeasurementTarget) -> bool {
        match target {
            MeasurementTarget::IcmpEcho { .. } | MeasurementTarget::IcmpTimestamps { .. } => {
                self.icmp.is_ready(target)
            }
            #[cfg(feature = "irtt")]
            MeasurementTarget::Irtt { .. } => self.irtt.is_ready(target),
            #[cfg(not(feature = "irtt"))]
            MeasurementTarget::Irtt { .. } => false,
        }
    }

    /// Whether the published state already says what a new one would.
    fn status_published(&self) -> bool {
        let current = self.applied.borrow();
        current.revision == self.plan.revision
            && current.rejected_revision == self.rejected_revision
            && current.targets.len() == self.plan.assignments.len()
            && current
                .targets
                .iter()
                .zip(&self.plan.assignments)
                .all(|(published, assignment)| {
                    published.assignment == *assignment
                        && published.ready == self.is_ready(&assignment.target)
                })
    }

    fn publish_status(&self) {
        // Runs on every engine wakeup; build a new state only when it differs.
        if self.status_published() {
            return;
        }
        let targets = self
            .plan
            .assignments
            .iter()
            .map(|assignment| AppliedTarget {
                assignment: assignment.clone(),
                ready: self.is_ready(&assignment.target),
            })
            .collect();
        let state = AppliedState {
            revision: self.plan.revision,
            targets,
            rejected_revision: self.rejected_revision,
        };
        self.applied.send_if_modified(|current| {
            if *current == state {
                false
            } else {
                *current = state;
                true
            }
        });
    }

    fn poll_progress(&mut self, cx: &mut Context<'_>) -> Poll<anyhow::Result<()>> {
        self.sync_clock()?;
        let now = Instant::now();
        let mut completions = Vec::new();
        self.icmp.poll_receive(cx, now, &mut completions)?;
        #[cfg(feature = "irtt")]
        self.irtt.poll_maintenance(cx, now, &mut completions);
        let mut due = std::mem::take(&mut self.due);
        self.scheduler
            .opportunities(now, &mut due, &mut self.withdrawn);
        while let Some(target) = self.withdrawn.pop() {
            self.discard(&target);
        }
        for target in due.drain(..) {
            match &target {
                MeasurementTarget::IcmpEcho { .. } | MeasurementTarget::IcmpTimestamps { .. } => {
                    match self.icmp.poll_send(&target, cx) {
                        Poll::Ready(Some(accepted_at)) => {
                            self.scheduler.committed(&target, accepted_at);
                            trace!("Probe accepted: {target:?}");
                        }
                        Poll::Ready(None) => self.scheduler.withdraw(&target),
                        Poll::Pending => {}
                    }
                }
                #[cfg(feature = "irtt")]
                MeasurementTarget::Irtt { .. } => {
                    if let Poll::Ready(progress) = self.irtt.poll_send(&target, cx) {
                        if let Some(accepted_at) = progress.accepted_at {
                            self.scheduler.committed(&target, accepted_at);
                            trace!("Probe accepted: {target:?}");
                        }
                        if progress.failed {
                            self.scheduler.withdraw(&target);
                            self.irtt.discard(&target);
                        }
                    }
                }
                #[cfg(not(feature = "irtt"))]
                MeasurementTarget::Irtt { .. } => unreachable!("validated plan"),
            }
        }
        self.due = due;
        // Consumers must see readiness before the first usable measurement.
        self.publish_status();
        self.sync_clock()?;
        for completion in completions {
            // Retired targets must not recreate integrity state with late replies.
            let Some(role) = self
                .plan
                .assignments
                .iter()
                .find(|a| a.target == completion.target)
                .map(|a| a.role)
            else {
                continue;
            };
            self.publisher.publish(completion, role);
        }
        let deadline = self
            .scheduler
            .next_deadline()
            .into_iter()
            .chain(self.icmp.next_deadline())
            .chain({
                #[cfg(feature = "irtt")]
                {
                    self.irtt.next_deadline()
                }
                #[cfg(not(feature = "irtt"))]
                {
                    None
                }
            })
            .min();
        if let Some(deadline) = deadline {
            self.arm_timer(deadline, cx);
        }
        Poll::Pending
    }

    /// Resetting re-registers with the timer driver, so skip it when the
    /// pending deadline is already the one we want.
    fn arm_timer(&mut self, deadline: Instant, cx: &mut Context<'_>) {
        let deadline = deadline.into();
        if self.timer.deadline() != deadline || self.timer.is_elapsed() {
            self.timer.as_mut().reset(deadline);
        }
        if self.timer.as_mut().poll(cx).is_ready() {
            cx.waker().wake_by_ref();
        }
    }

    pub async fn run(mut self) -> anyhow::Result<()> {
        let result = self.run_until_stop().await;
        self.shutdown().await;
        result
    }

    fn sync_clock(&mut self) -> anyhow::Result<()> {
        if self.clock_steps.has_changed().map_err(|_| ChannelClosed)? {
            let step = *self.clock_steps.borrow_and_update();
            if let Some(step) = step {
                self.publisher.integrity.local_clock_step(step.detected_at);
                // Prepared ICMP packets already contain a realtime originate
                // timestamp. Don't send one from before the detected change.
                for target in self
                    .plan
                    .assignments
                    .iter()
                    .map(|a| a.target.clone())
                    .collect::<Vec<_>>()
                {
                    self.discard(&target);
                }
            }
        }
        Ok(())
    }

    async fn run_until_stop(&mut self) -> anyhow::Result<()> {
        let mut desired = self.desired.clone();
        let mut stop = self.stop.clone();
        let mut clock_steps = self.clock_steps.clone();
        if *stop.borrow() {
            return Ok(());
        }
        loop {
            tokio::select! {
                biased;
                changed = clock_steps.changed() => {
                    changed.map_err(|_| ChannelClosed)?;
                    self.sync_clock()?;
                },
                changed = desired.changed() => {
                    changed.map_err(|_| ChannelClosed)?;
                    let plan = desired.borrow_and_update().clone();
                    let revision = plan.revision;
                    if let Err(error) = self.apply(plan) {
                        warn!("Rejected measurement plan {revision}: {error:#}");
                        self.rejected_revision = Some(revision);
                        self.publish_status();
                    }
                },
                changed = stop.changed() => { changed.map_err(|_| ChannelClosed)?; if *stop.borrow() { return Ok(()); } },
                result = poll_fn(|cx| self.poll_progress(cx)) => { result?; },
            }
        }
    }

    async fn shutdown(&mut self) {
        self.plan.assignments.clear();
        self.icmp.retain(&HashSet::new());
        #[cfg(feature = "irtt")]
        {
            self.irtt.shutdown();
            poll_fn(|cx| {
                self.irtt
                    .poll_maintenance(cx, Instant::now(), &mut Vec::new());
                self.publish_status();
                if self.irtt.is_closed() {
                    return Poll::Ready(());
                }
                if let Some(deadline) = self.irtt.next_deadline() {
                    self.arm_timer(deadline, cx);
                }
                Poll::Pending
            })
            .await;
        }
        self.publish_status();
    }
}
