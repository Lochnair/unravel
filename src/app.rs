// SPDX-FileCopyrightText: 2022-Present Charles Corrigan mailto:chas-iot@runegate.org (github @chas-iot)
// SPDX-FileCopyrightText: 2022-Present Daniel Lakeland mailto:dlakelan@street-artists.org (github @dlakelan)
// SPDX-FileCopyrightText: 2022-Present Mark Baker mailto:mark@vpost.net (github @Fail-Safe)
// SPDX-FileCopyrightText: 2022-Present Nils Andreas Svee mailto:contact@lochnair.net (github @Lochnair)
//
// SPDX-License-Identifier: MPL-2.0

use crate::actors;
use crate::diagnostics::{self, CsvWriter, WriterSlot};
use crate::error::ChannelClosed;
use crate::law::{self, Law, LawContext, LawStore};
use crate::measurement::{
    engine::MeasurementEngine,
    model::MeasurementEvent,
    plan::{AppliedState, MeasurementPlan},
};
use crate::metrics::{Metric, Metrics, MetricsActor, MetricsSender};
use crate::platform::{Platform, PlatformOps};
use crate::reflector_manager::{self, ReflectorInputs, ReflectorManager};
use crate::runtime::{
    BeginSampling, Direction, RestoreShaping, Runtime, RuntimeRef, SetRate, TrafficRates,
};
use crate::settings::Settings;
use ::log::{error, info};
use anyhow::Context;
use rsactor::{Actor, ActorRef, ActorResult, Message, SpawnOptions};
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicU32;
use std::time::Duration;
use tokio::{
    sync::{broadcast, mpsc, watch},
    task::{JoinError, JoinHandle, JoinSet},
};

const SINK_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
type TaskResult = (&'static str, anyhow::Result<()>);

struct PreparedWorkers {
    engine: MeasurementEngine,
    engine_done: watch::Sender<bool>,
    manager: ReflectorManager,
    manager_inputs: ReflectorInputs,
    law: PreparedLaw,
    #[cfg(all(feature = "ubus", unix))]
    status: Option<crate::status::Status>,
}

struct PreparedLaw {
    law: Box<dyn Law>,
    measurements: broadcast::Receiver<MeasurementEvent>,
    applied: watch::Receiver<AppliedState>,
    traffic: watch::Receiver<Option<TrafficRates>>,
    num_reflectors: usize,
    store: LawStore,
}

impl PreparedLaw {
    async fn run(
        self,
        runtime: Arc<Runtime>,
        requests: RuntimeRef,
        metrics: MetricsSender,
    ) -> anyhow::Result<()> {
        let Self {
            law,
            measurements,
            applied,
            traffic,
            num_reflectors,
            store,
        } = self;
        law.run(
            LawContext::new(
                metrics,
                runtime,
                requests,
                applied,
                traffic,
                num_reflectors,
                store,
            ),
            measurements,
        )
        .await
    }
}

pub(crate) struct App {
    runtime: Arc<Runtime>,
    prepared: PreparedWorkers,
    exporter: Option<JoinHandle<ActorResult<MetricsActor>>>,
    csv_writer: Option<(WriterSlot, CsvWriter)>,
    metrics: MetricsSender,
    dry_run: bool,
    measurement_stop: watch::Sender<bool>,
    measurement_done: watch::Receiver<bool>,
}

/// Configuration shared by daemon startup and the configuration-only CLI check.
pub(crate) struct ValidatedConfig {
    settings: Settings,
    inventory: Vec<crate::measurement::model::MeasurementTarget>,
    law: Box<dyn Law>,
    cadence: law::Cadence,
    records: Option<WriterSlot>,
}

impl ValidatedConfig {
    pub(crate) fn new(mut settings: Settings) -> anyhow::Result<Self> {
        settings.validate()?;
        // Move the inventory out so settings copies do not carry the pool.
        let inventory =
            reflector_manager::inventory::build(std::mem::take(&mut settings.reflectors.entries))?;

        // The law is built first: it decides the probing and sampling cadence
        // the rest of the pipeline runs at. Its configuration is checked here,
        // before the CSV files of the previous run are replaced.
        let (diagnostics, records) = (!settings.output.suppress_statistics)
            .then(diagnostics::channel)
            .unzip();
        let law = law::build(&settings, diagnostics)?;
        // A law that kept no sender writes no statistics.
        let records = records.filter(WriterSlot::has_sender);
        let cadence = law.cadence();
        // Both periods drive timers that panic on a zero or unrepresentable
        // interval, so a law returning one is rejected here.
        for (name, period) in [("probe", cadence.probe), ("traffic", cadence.traffic)] {
            anyhow::ensure!(
                !period.is_zero() && std::time::Instant::now().checked_add(period).is_some(),
                "Law {:?} requested an unusable {name} period: {period:?}",
                settings.law.name.as_str(),
            );
        }
        Ok(Self {
            settings,
            inventory,
            law,
            cadence,
            records,
        })
    }
}

impl App {
    pub(crate) async fn prepare(config: ValidatedConfig, instance: &str) -> anyhow::Result<Self> {
        let ValidatedConfig {
            settings,
            inventory,
            law,
            cadence,
            records,
        } = config;
        if settings.dry_run {
            info!("*** MONITORING MODE ACTIVE — qdisc rates will NOT be changed ***");
        }

        let platform = Arc::new(Platform::default());
        for interface in [
            settings.network.download_interface(),
            settings.network.upload_interface(),
        ]
        .into_iter()
        .flatten()
        {
            platform.validate_shaper(interface).await?;
        }

        let folder = Path::new(settings.output.folder.trim()).join(instance);
        let store = LawStore::new(&folder, law.name())?;
        let csv_writer = match records {
            Some(records) => {
                tokio::fs::create_dir_all(&folder)
                    .await
                    .with_context(|| format!("Creating output folder {}", folder.display()))?;
                Some((records, CsvWriter::open(&folder).await?))
            }
            None => None,
        };

        let (plan_tx, plan_rx) = watch::channel(MeasurementPlan {
            revision: 0,
            active_interval: cadence.probe,
            assignments: Vec::new(),
        });
        let (applied_tx, applied_rx) = watch::channel(AppliedState::default());
        let (measurement_stop, stop_rx) = watch::channel(false);
        let (engine_done, measurement_done) = watch::channel(false);
        let (measurement_tx, measurement_rx) = broadcast::channel(256);
        let manager_measurements = measurement_tx.subscribe();
        #[cfg(all(feature = "ubus", unix))]
        let status_measurements = measurement_tx.subscribe();
        let (traffic_tx, traffic_rx) = watch::channel(None);

        let (metrics, exporter) = if settings.observability.enabled {
            let dropped = Arc::new(AtomicU32::new(0));
            let (tx, exporter) = Metrics::new(settings.clone(), instance, law.name())
                .await?
                .start(Arc::clone(&dropped));
            (
                MetricsSender::new(tx, dropped, &settings.observability),
                Some(exporter),
            )
        } else {
            (MetricsSender::disabled(), None)
        };

        let runtime =
            Arc::new(Runtime::new(platform, settings.clone(), cadence.traffic, traffic_tx).await?);

        let engine = MeasurementEngine::new(
            &settings.network,
            plan_rx,
            applied_tx,
            measurement_tx,
            stop_rx,
            runtime.clock_steps(),
            metrics.clone(),
        )?;

        #[cfg(all(feature = "ubus", unix))]
        let status = crate::status::Status::new(
            Arc::clone(&runtime),
            applied_rx.clone(),
            status_measurements,
            instance,
            settings.law.name.as_str(),
            settings.dry_run,
        );
        let law_applied = applied_rx.clone();
        let manager = ReflectorManager::new(
            inventory,
            &settings.reflectors,
            cadence.probe,
            plan_tx,
            metrics.clone(),
        )?;

        Ok(Self {
            runtime,
            prepared: PreparedWorkers {
                engine,
                engine_done,
                manager,
                manager_inputs: ReflectorInputs::new(applied_rx, manager_measurements),
                law: PreparedLaw {
                    law,
                    measurements: measurement_rx,
                    applied: law_applied,
                    traffic: traffic_rx,
                    num_reflectors: settings.reflectors.num_reflectors as usize,
                    store,
                },
                #[cfg(all(feature = "ubus", unix))]
                status,
            },
            exporter,
            csv_writer,
            metrics,
            dry_run: settings.dry_run,
            measurement_stop,
            measurement_done,
        })
    }

    pub(crate) async fn run(self) -> anyhow::Result<()> {
        // Register both handlers before startup changes any shaper.
        let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let (requests, mut runtime_task) = self.runtime.clone().start(self.metrics.clone());
        let (exited, mut exits) = mpsc::unbounded_channel();
        let state = Supervisor {
            prepared: Some(self),
            active: None,
            requests,
            exited,
            workers: JoinSet::new(),
            sinks: JoinSet::new(),
            restore_required: false,
        };
        let (supervisor, task) = rsactor::spawn_with_options::<Supervisor>(
            state,
            SpawnOptions::new().mailbox_capacity(1),
        );
        let stopped = async {
            let primary = tokio::select! {
                biased;
                signal = sigint.recv() => signal.context("SIGINT stream closed").map(|_| ()),
                signal = sigterm.recv() => signal.context("SIGTERM stream closed").map(|_| ()),
                stopped = &mut runtime_task => actors::outcome(stopped)
                    .context("Runtime actor failed")
                    .and_then(|()| Err(anyhow::anyhow!("runtime actor stopped unexpectedly"))),
                outcome = async {
                    supervisor.ask(Boot).await.map_err(|_| ChannelClosed)??;
                    let warmup = tokio::time::sleep(Duration::from_secs(2));
                    tokio::pin!(warmup);
                    let mut warming_up = true;
                    loop {
                        tokio::select! {
                            biased;
                            exit = exits.recv() => {
                                let exit = exit.ok_or(ChannelClosed)?;
                                supervisor.ask(exit).await.map_err(|_| ChannelClosed)??;
                            }
                            _ = &mut warmup, if warming_up => {
                                supervisor.ask(Activate).await.map_err(|_| ChannelClosed)??;
                                warming_up = false;
                            }
                        }
                    }
                } => outcome,
            };

            supervisor
                .ask(Stop(primary))
                .await
                .map_err(|_| ChannelClosed)?
        }
        .await;
        drop(supervisor);
        actors::outcome(task.await).and(stopped)
    }
}

struct Boot;
struct Activate;
struct Stop(anyhow::Result<()>);

#[derive(Clone, Copy)]
enum WorkerExited {
    Worker,
    Sink,
}

struct NotifyExit {
    exited: mpsc::UnboundedSender<WorkerExited>,
    kind: WorkerExited,
}

impl Drop for NotifyExit {
    fn drop(&mut self) {
        let _ = self.exited.send(self.kind);
    }
}

impl NotifyExit {
    fn spawn(
        self,
        group: &mut JoinSet<TaskResult>,
        name: &'static str,
        task: impl Future<Output = anyhow::Result<()>> + Send + 'static,
    ) {
        group.spawn(async move {
            let _notify = self;
            (name, task.await)
        });
    }
}

struct ActiveApp {
    runtime: Arc<Runtime>,
    prepared: Option<PreparedWorkers>,
    metrics: MetricsSender,
    measurement_stop: watch::Sender<bool>,
    measurement_done: watch::Receiver<bool>,
}

struct Supervisor {
    prepared: Option<App>,
    active: Option<ActiveApp>,
    requests: RuntimeRef,
    exited: mpsc::UnboundedSender<WorkerExited>,
    workers: JoinSet<TaskResult>,
    sinks: JoinSet<TaskResult>,
    restore_required: bool,
}

impl Actor for Supervisor {
    type Args = Self;
    type Error = anyhow::Error;
    type IdleEvent = ();

    async fn on_start(state: Self, _: &ActorRef<Self>) -> anyhow::Result<Self> {
        Ok(state)
    }
}

impl Message<Boot> for Supervisor {
    type Reply = anyhow::Result<()>;

    async fn handle(&mut self, _: Boot, _: &ActorRef<Self>) -> Self::Reply {
        let App {
            runtime,
            prepared,
            exporter,
            csv_writer,
            metrics,
            dry_run,
            measurement_stop,
            measurement_done,
        } = self.prepared.take().context("app already booted")?;
        self.active = Some(ActiveApp {
            runtime,
            prepared: Some(prepared),
            metrics,
            measurement_stop,
            measurement_done,
        });
        let active = self.active.as_mut().expect("app entry saved above");
        let notify = || NotifyExit {
            exited: self.exited.clone(),
            kind: WorkerExited::Sink,
        };
        if let Some(exporter) = exporter {
            notify().spawn(&mut self.sinks, "metrics exporter", async move {
                actors::outcome(exporter.await)
            });
        }
        if let Some((slot, writer)) = csv_writer {
            let writer = slot.start(writer);
            notify().spawn(&mut self.sinks, "CSV diagnostics", async move {
                actors::outcome(writer.await)
            });
        }
        let starting = Metric::event("starting", "", None);
        active.metrics.send(if dry_run {
            starting.tag("dry_run", "true")
        } else {
            starting
        });

        self.restore_required = true;
        for direction in [Direction::Download, Direction::Upload] {
            if let Some(shaper) = active.runtime.shaper(direction) {
                info!(
                    "Requesting minimum {direction:?} shaper rate: {}",
                    shaper.min_kbps
                );
                self.requests
                    .ask(SetRate(direction, shaper.min_kbps))
                    .await
                    .map_err(|_| ChannelClosed)?
                    .with_context(|| format!("Initializing {direction:?} shaping"))?;
            }
        }
        info!("Sleeping for 2 seconds to give the shaper a chance to control existing bloat");
        Ok(())
    }
}

impl Message<Activate> for Supervisor {
    type Reply = anyhow::Result<()>;

    async fn handle(&mut self, _: Activate, _: &ActorRef<Self>) -> Self::Reply {
        let active = self.active.as_mut().context("app has not booted")?;
        let prepared = active
            .prepared
            .take()
            .context("workers have already started")?;
        self.requests
            .ask(BeginSampling)
            .await
            .map_err(|_| ChannelClosed)??;
        prepared.start(
            active.runtime.clone(),
            self.requests.clone(),
            active.metrics.clone(),
            self.exited.clone(),
            &mut self.workers,
        );
        Ok(())
    }
}

impl Message<WorkerExited> for Supervisor {
    type Reply = anyhow::Result<()>;

    async fn handle(&mut self, exit: WorkerExited, _: &ActorRef<Self>) -> Self::Reply {
        let group = match exit {
            WorkerExited::Worker => &mut self.workers,
            WorkerExited::Sink => &mut self.sinks,
        };
        unexpected_completion(group.join_next().await)
    }
}

impl Message<Stop> for Supervisor {
    type Reply = anyhow::Result<()>;

    async fn handle(&mut self, Stop(primary): Stop, _: &ActorRef<Self>) -> Self::Reply {
        let Some(mut active) = self.active.take() else {
            return primary;
        };
        active.measurement_stop.send_replace(true);
        // No measurement session has been started during warmup.
        if active.prepared.is_none() {
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                active.measurement_done.wait_for(|done| *done),
            )
            .await;
        }
        drop(active.prepared.take());
        let cleanup = shutdown(
            active.runtime,
            &self.requests,
            std::mem::take(&mut self.workers),
            std::mem::take(&mut self.sinks),
            active.metrics,
            self.restore_required,
            primary.is_ok(),
        )
        .await;
        match (primary, cleanup) {
            (Err(primary), Err(cleanup)) => {
                Err(primary.context(format!("Shutdown also failed: {cleanup:#}")))
            }
            (Err(primary), Ok(())) => Err(primary),
            (Ok(()), cleanup) => cleanup,
        }
    }
}

impl PreparedWorkers {
    fn start(
        self,
        runtime: Arc<Runtime>,
        requests: RuntimeRef,
        metrics: MetricsSender,
        exited: mpsc::UnboundedSender<WorkerExited>,
        workers: &mut JoinSet<TaskResult>,
    ) {
        let PreparedWorkers {
            engine,
            engine_done,
            manager,
            manager_inputs,
            law,
            #[cfg(all(feature = "ubus", unix))]
            status,
        } = self;
        let notify = || NotifyExit {
            exited: exited.clone(),
            kind: WorkerExited::Worker,
        };
        #[cfg(all(feature = "ubus", unix))]
        if let Some(status) = status {
            notify().spawn(workers, "ubus status", status.run());
        }
        notify().spawn(workers, "measurement engine", async move {
            let result = engine.run().await;
            engine_done.send_replace(true);
            result
        });
        notify().spawn(workers, "control law", law.run(runtime, requests, metrics));
        notify().spawn(workers, "reflector manager", manager.run(manager_inputs));
    }
}

async fn shutdown(
    runtime: Arc<Runtime>,
    requests: &RuntimeRef,
    mut workers: JoinSet<TaskResult>,
    mut sinks: JoinSet<TaskResult>,
    metrics: MetricsSender,
    restore_required: bool,
    signal_teardown: bool,
) -> anyhow::Result<()> {
    let mut failures = Vec::new();
    workers.abort_all();
    while let Some(completed) = workers.join_next().await {
        if let Err(error) = shutdown_completion(completed, signal_teardown) {
            error!("Worker shutdown failed: {error:#}");
            failures.push(format!("{error:#}"));
        }
    }

    if restore_required {
        info!("Restoring shapers to configured base rates");
        // Ahead of any rate changes still queued, which it rejects.
        match requests
            .ask_priority(RestoreShaping, actors::PRIORITY_TIMEOUT)
            .await
        {
            Ok(Ok(())) => {}
            Ok(Err(error)) => failures.push(format!("Restoring shapers: {error:#}")),
            Err(error @ rsactor::Error::Timeout { .. }) => {
                failures.push(format!("Restoring shapers: {error}"));
            }
            Err(_) => {
                // The runtime actor may have failed. The law is already stopped.
                if let Err(error) = runtime.restore_shaper(&metrics).await {
                    failures.push(format!("Restoring shapers: {error:#}"));
                }
            }
        }
    }
    let reason = if signal_teardown { "signal" } else { "error" };
    metrics.send(Metric::event("stopping", reason, None));
    // The exporter drains once the worker and runtime senders have closed.
    drop(metrics);
    drop(runtime);
    let drained = tokio::time::timeout(SINK_DRAIN_TIMEOUT, async {
        while let Some(completed) = sinks.join_next().await {
            if let Err(error) = shutdown_completion(completed, false) {
                error!("Output shutdown failed: {error:#}");
                failures.push(format!("{error:#}"));
            }
        }
    })
    .await;
    if drained.is_err() {
        error!("Output sinks did not drain within {SINK_DRAIN_TIMEOUT:?}; aborting");
        failures.push(format!(
            "Output sinks did not drain within {SINK_DRAIN_TIMEOUT:?}"
        ));
        sinks.abort_all();
        while let Some(completed) = sinks.join_next().await {
            if let Err(error) = shutdown_completion(completed, false) {
                failures.push(format!("{error:#}"));
            }
        }
    }
    anyhow::ensure!(failures.is_empty(), "{}", failures.join("; "));
    Ok(())
}

fn unexpected_completion(completed: Option<Result<TaskResult, JoinError>>) -> anyhow::Result<()> {
    match completed {
        Some(Ok((name, result))) => {
            result.with_context(|| format!("{name} failed"))?;
            anyhow::bail!("{name} exited unexpectedly");
        }
        Some(Err(error)) => Err(error).context("Supervised task failed"),
        None => anyhow::bail!("No supervised tasks remaining"),
    }
}

fn shutdown_completion(
    completed: Result<TaskResult, JoinError>,
    signal_teardown: bool,
) -> anyhow::Result<()> {
    match completed {
        Ok((_, Err(error)))
            if signal_teardown && error.chain().any(|cause| cause.is::<ChannelClosed>()) =>
        {
            Ok(())
        }
        Ok((name, result)) => result.with_context(|| format!("{name} failed")),
        Err(error) if error.is_cancelled() => Ok(()),
        Err(error) => Err(error).context("Joining task during shutdown"),
    }
}
