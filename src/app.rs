// SPDX-FileCopyrightText: 2022-Present Charles Corrigan mailto:chas-iot@runegate.org (github @chas-iot)
// SPDX-FileCopyrightText: 2022-Present Daniel Lakeland mailto:dlakelan@street-artists.org (github @dlakelan)
// SPDX-FileCopyrightText: 2022-Present Mark Baker mailto:mark@vpost.net (github @Fail-Safe)
// SPDX-FileCopyrightText: 2022-Present Nils Andreas Svee mailto:contact@lochnair.net (github @Lochnair)
//
// SPDX-License-Identifier: MPL-2.0

use crate::actors;
use crate::diagnostics::{self, CsvWriter, WriterSlot};
use crate::law::{self, Law, LawContext, LawStore};
use crate::measurement::{
    engine::MeasurementEngine,
    model::MeasurementEvent,
    plan::{AppliedState, MeasurementPlan},
};
use crate::metrics::{Metric, Metrics, MetricsMsg, MetricsSender};
use crate::platform::{Platform, PlatformOps};
use crate::reflector_manager::{self, ReflectorInputs, ReflectorManager};
use crate::runtime::{Direction, Runtime, RuntimeMsg, RuntimeRef, TrafficRates};
use crate::settings::Settings;
use ::log::{error, info};
use anyhow::Context;
use ractor::{
    Actor, ActorCell, ActorId, ActorProcessingErr, ActorRef, RpcReplyPort, SupervisionEvent,
};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicU32;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, watch};

const SINK_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const WORKER_STOP_TIMEOUT: Duration = Duration::from_secs(5);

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
    async fn start(
        self,
        runtime: Arc<Runtime>,
        requests: RuntimeRef,
        metrics: MetricsSender,
        supervisor: ActorCell,
    ) -> anyhow::Result<ActorCell> {
        let Self {
            law,
            measurements,
            applied,
            traffic,
            num_reflectors,
            store,
        } = self;
        law.start(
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
            supervisor,
        )
        .await
    }
}

pub(crate) struct App {
    runtime: Arc<Runtime>,
    prepared: PreparedWorkers,
    exporter: Option<ActorRef<MetricsMsg>>,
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
            let exporter = Metrics::new(settings.clone(), instance, law.name())
                .await?
                .start(Arc::clone(&dropped))
                .await?;
            (
                MetricsSender::new(exporter.clone(), dropped, &settings.observability),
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
        let (failures, mut failed) = mpsc::unbounded_channel();
        let (supervisor, task) = Actor::spawn(None, Supervisor, (self, failures))
            .await
            .map_err(|error| anyhow::anyhow!("Starting the supervisor: {error}"))?;
        let primary = tokio::select! {
            biased;
            signal = sigint.recv() => signal.context("SIGINT stream closed").map(|_| ()),
            signal = sigterm.recv() => signal.context("SIGTERM stream closed").map(|_| ()),
            Some(failure) = failed.recv() => Err(failure),
            outcome = async {
                actors::reply(ractor::call!(supervisor, SupervisorMsg::Boot))??;
                tokio::time::sleep(Duration::from_secs(2)).await;
                actors::reply(ractor::call!(supervisor, SupervisorMsg::Activate))??;
                std::future::pending().await
            } => outcome,
        };
        let stopped = actors::reply(ractor::call!(supervisor, SupervisorMsg::Stop, primary));
        supervisor.stop(None);
        task.await.context("Joining the supervisor")?;
        stopped?
    }
}

/// Owns the workers, each an actor linked to it, and stops them in order.
struct Supervisor;

enum SupervisorMsg {
    Boot(RpcReplyPort<anyhow::Result<()>>),
    Activate(RpcReplyPort<anyhow::Result<()>>),
    Stop(anyhow::Result<()>, RpcReplyPort<anyhow::Result<()>>),
}

struct ActiveApp {
    runtime: Arc<Runtime>,
    prepared: Option<PreparedWorkers>,
    metrics: MetricsSender,
    measurement_stop: watch::Sender<bool>,
    measurement_done: watch::Receiver<bool>,
}

struct SupervisorState {
    prepared: Option<App>,
    active: Option<ActiveApp>,
    requests: RuntimeRef,
    /// Where a worker's failure goes, to stop the daemon.
    failures: mpsc::UnboundedSender<anyhow::Error>,
    names: HashMap<ActorId, &'static str>,
    workers: Vec<ActorCell>,
    sinks: Vec<ActorCell>,
    stopping: bool,
    restore_required: bool,
}

impl Actor for Supervisor {
    type Msg = SupervisorMsg;
    type State = SupervisorState;
    type Arguments = (App, mpsc::UnboundedSender<anyhow::Error>);

    async fn pre_start(
        &self,
        myself: ActorRef<SupervisorMsg>,
        (app, failures): Self::Arguments,
    ) -> Result<SupervisorState, ActorProcessingErr> {
        let requests = app
            .runtime
            .clone()
            .start(app.metrics.clone(), myself.get_cell())
            .await?;
        Ok(SupervisorState {
            names: HashMap::from([(requests.get_id(), "runtime actor")]),
            prepared: Some(app),
            active: None,
            requests,
            failures,
            workers: Vec::new(),
            sinks: Vec::new(),
            stopping: false,
            restore_required: false,
        })
    }

    async fn handle(
        &self,
        myself: ActorRef<SupervisorMsg>,
        message: SupervisorMsg,
        state: &mut SupervisorState,
    ) -> Result<(), ActorProcessingErr> {
        match message {
            SupervisorMsg::Boot(reply) => {
                let _ = reply.send(state.boot(myself.get_cell()).await);
            }
            SupervisorMsg::Activate(reply) => {
                let _ = reply.send(state.activate(myself.get_cell()).await);
            }
            SupervisorMsg::Stop(primary, reply) => {
                let _ = reply.send(state.stop(primary).await);
            }
        }
        Ok(())
    }

    /// A worker that fails or stops on its own stops the daemon, unless it
    /// is already stopping.
    async fn handle_supervisor_evt(
        &self,
        _: ActorRef<SupervisorMsg>,
        event: SupervisionEvent,
        state: &mut SupervisorState,
    ) -> Result<(), ActorProcessingErr> {
        let name = |cell: &ActorCell| state.names.get(&cell.get_id()).copied().unwrap_or("worker");
        let failure = match event {
            SupervisionEvent::ActorFailed(cell, error) => {
                actors::error(error).context(format!("{} failed", name(&cell)))
            }
            // Shutdown stops every worker.
            SupervisionEvent::ActorTerminated(..) if state.stopping => return Ok(()),
            SupervisionEvent::ActorTerminated(cell, ..) => {
                anyhow::anyhow!("{} exited unexpectedly", name(&cell))
            }
            _ => return Ok(()),
        };
        if state.stopping {
            error!("During shutdown: {failure:#}");
        } else {
            let _ = state.failures.send(failure);
        }
        Ok(())
    }
}

impl SupervisorState {
    fn supervise(&mut self, name: &'static str, cell: ActorCell, sink: bool) {
        self.names.insert(cell.get_id(), name);
        if sink {
            self.sinks.push(cell);
        } else {
            self.workers.push(cell);
        }
    }

    async fn boot(&mut self, supervisor: ActorCell) -> anyhow::Result<()> {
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
            runtime: Arc::clone(&runtime),
            prepared: Some(prepared),
            metrics: metrics.clone(),
            measurement_stop,
            measurement_done,
        });
        if let Some(exporter) = exporter {
            // Started with the senders, before the supervisor existed.
            exporter.get_cell().link(supervisor.clone());
            self.supervise("metrics exporter", exporter.get_cell(), true);
        }
        if let Some((slot, writer)) = csv_writer {
            let writer = slot.start(writer, supervisor).await?;
            self.supervise("CSV diagnostics", writer, true);
        }
        let starting = Metric::event("starting", "", None);
        metrics.send(if dry_run {
            starting.tag("dry_run", "true")
        } else {
            starting
        });

        self.restore_required = true;
        for direction in [Direction::Download, Direction::Upload] {
            if let Some(shaper) = runtime.shaper(direction) {
                info!(
                    "Requesting minimum {direction:?} shaper rate: {}",
                    shaper.min_kbps
                );
                actors::reply(ractor::call!(
                    self.requests,
                    RuntimeMsg::SetRate,
                    direction,
                    shaper.min_kbps
                ))?
                .with_context(|| format!("Initializing {direction:?} shaping"))?;
            }
        }
        info!("Sleeping for 2 seconds to give the shaper a chance to control existing bloat");
        Ok(())
    }

    async fn activate(&mut self, supervisor: ActorCell) -> anyhow::Result<()> {
        let active = self.active.as_mut().context("app has not booted")?;
        let prepared = active
            .prepared
            .take()
            .context("workers have already started")?;
        let (runtime, metrics) = (Arc::clone(&active.runtime), active.metrics.clone());
        actors::reply(ractor::call!(self.requests, RuntimeMsg::BeginSampling))?;
        let mut started = Vec::new();
        let result = prepared
            .start(
                runtime,
                self.requests.clone(),
                metrics,
                supervisor,
                &mut started,
            )
            .await;
        for (name, cell) in started {
            self.supervise(name, cell, false);
        }
        result
    }

    async fn stop(&mut self, primary: anyhow::Result<()>) -> anyhow::Result<()> {
        self.stopping = true;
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
    /// Starts every worker linked to `supervisor`, adding each to `started`
    /// as it does.
    async fn start(
        self,
        runtime: Arc<Runtime>,
        requests: RuntimeRef,
        metrics: MetricsSender,
        supervisor: ActorCell,
        started: &mut Vec<(&'static str, ActorCell)>,
    ) -> anyhow::Result<()> {
        let PreparedWorkers {
            engine,
            engine_done,
            manager,
            manager_inputs,
            law,
            #[cfg(all(feature = "ubus", unix))]
            status,
        } = self;
        #[cfg(all(feature = "ubus", unix))]
        if let Some(status) = status {
            started.push(("ubus status", status.start(supervisor.clone()).await?));
        }
        started.push((
            "measurement engine",
            engine.start(engine_done, supervisor.clone()).await?,
        ));
        started.push((
            "control law",
            law.start(runtime, requests, metrics, supervisor.clone())
                .await?,
        ));
        started.push((
            "reflector manager",
            manager.start(manager_inputs, supervisor).await?,
        ));
        Ok(())
    }
}

async fn shutdown(
    runtime: Arc<Runtime>,
    requests: &RuntimeRef,
    workers: Vec<ActorCell>,
    sinks: Vec<ActorCell>,
    metrics: MetricsSender,
    restore_required: bool,
    signal_teardown: bool,
) -> anyhow::Result<()> {
    let mut failures = Vec::new();
    for worker in &workers {
        worker.stop(None);
    }
    for worker in &workers {
        if worker.wait(Some(WORKER_STOP_TIMEOUT)).await.is_err() {
            error!("A worker did not stop within {WORKER_STOP_TIMEOUT:?}; killing it");
            failures.push(format!(
                "A worker did not stop within {WORKER_STOP_TIMEOUT:?}"
            ));
            worker.kill();
        }
    }

    if restore_required {
        info!("Restoring shapers to configured base rates");
        match ractor::call!(requests, RuntimeMsg::RestoreShaping) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => failures.push(format!("Restoring shapers: {error:#}")),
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
    drop(metrics);
    drop(runtime);
    // The sinks handle what is queued, then stop and flush.
    for sink in &sinks {
        let _ = sink.drain();
    }
    let drained = tokio::time::timeout(SINK_DRAIN_TIMEOUT, async {
        for sink in &sinks {
            let _ = sink.wait(None).await;
        }
    })
    .await;
    if drained.is_err() {
        error!("Output sinks did not drain within {SINK_DRAIN_TIMEOUT:?}; killing them");
        failures.push(format!(
            "Output sinks did not drain within {SINK_DRAIN_TIMEOUT:?}"
        ));
        sinks.iter().for_each(ActorCell::kill);
    }
    requests.stop(None);
    anyhow::ensure!(failures.is_empty(), "{}", failures.join("; "));
    Ok(())
}
