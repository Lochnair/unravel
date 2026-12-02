// SPDX-FileCopyrightText: 2026-Present Nils Andreas Svee mailto:contact@lochnair.net (github @Lochnair)
//
// SPDX-License-Identifier: MPL-2.0

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use kameo::{
    Actor,
    actor::{ActorRef, Spawn, WeakActorRef},
    error::Infallible,
    mailbox::{self, MailboxReceiver, Signal},
    message::{Context, Message},
};
use log::{error, warn};
use tokio::{sync::watch, task::JoinHandle, time};

use crate::{
    actors,
    metrics::{Metric, MetricsSender},
    platform::{InterfaceStats, Platform, PlatformOps},
    settings::Settings,
    time::{CLOCK_SAMPLE_INTERVAL, ClockStep, ClockTracker},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Direction {
    Download,
    Upload,
}

impl Direction {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Direction::Download => "download",
            Direction::Upload => "upload",
        }
    }
}

pub(crate) struct Shaper {
    interface: String,

    pub(crate) base_kbps: f64,
    pub(crate) min_kbps: f64,
    pub(crate) max_kbps: Option<f64>,
    /// The largest packet on the wire, read from the interface and its CAKE
    /// qdisc at startup. `None` where the platform can't tell.
    #[cfg_attr(not(feature = "lua"), allow(dead_code))]
    pub(crate) wire_packet_bytes: Option<u32>,
    /// The last rate set, simulated in dry run.
    rate: watch::Sender<Option<f64>>,
    /// The law's delay reports.
    delay: watch::Sender<DelayReports>,
}

/// What a law last saw as delay for one direction: milliseconds above its
/// baseline, and the threshold it reacts to, if it has a single one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct DelaySignal {
    pub(crate) delay_ms: f64,
    pub(crate) threshold_ms: Option<f64>,
}

/// Every delay report a law has made for one direction. The running totals
/// let a reader that looks only now and then average all the reports since it
/// last looked, not just the ones it happened to see.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[cfg_attr(not(all(feature = "ubus", unix)), allow(dead_code))]
pub(crate) struct DelayReports {
    pub(crate) latest: Option<DelaySignal>,
    pub(crate) total_ms: f64,
    pub(crate) count: u64,
}

impl Shaper {
    async fn new(
        platform: &Platform,
        interface: &str,
        base_kbps: f64,
        min_kbps: f64,
        max_kbps: Option<f64>,
    ) -> Self {
        let wire_packet_bytes =
            platform
                .wire_packet_bytes(interface)
                .await
                .unwrap_or_else(|error| {
                    warn!("Couldn't read the wire packet size of {interface}: {error}");
                    None
                });
        Self {
            interface: interface.to_owned(),
            base_kbps,
            min_kbps,
            max_kbps,
            wire_packet_bytes,
            rate: watch::channel(None).0,
            delay: watch::channel(DelayReports::default()).0,
        }
    }

    #[cfg_attr(not(all(feature = "ubus", unix)), allow(dead_code))]
    pub(crate) fn interface(&self) -> &str {
        &self.interface
    }

    /// The rate last set, simulated in dry run, if any has been.
    #[cfg_attr(not(all(feature = "ubus", unix)), allow(dead_code))]
    pub(crate) fn rate_kbps(&self) -> Option<f64> {
        *self.rate.borrow()
    }

    /// The law's delay reports so far.
    #[cfg_attr(not(all(feature = "ubus", unix)), allow(dead_code))]
    pub(crate) fn delay(&self) -> DelayReports {
        *self.delay.borrow()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct TrafficRates {
    #[cfg_attr(not(feature = "lua"), allow(dead_code))]
    pub sampled_at: Instant,
    pub _generation: u16,
    pub rx_kbps: f64,
    pub tx_kbps: f64,
}

pub struct Runtime {
    platform: Arc<Platform>,

    traffic_interface: String,
    sample_interval: Duration,
    traffic_tx: watch::Sender<Option<TrafficRates>>,
    clock_steps_tx: watch::Sender<Option<ClockStep>>,

    download: Option<Shaper>,
    upload: Option<Shaper>,
    dry_run: bool,
}

impl Runtime {
    pub(super) async fn new(
        platform: Arc<Platform>,
        settings: Settings,
        sample_interval: Duration,
        traffic_tx: watch::Sender<Option<TrafficRates>>,
    ) -> anyhow::Result<Self> {
        let traffic_interface = settings
            .network
            .traffic_interface()
            .ok_or_else(|| anyhow::anyhow!("At least one shaping interface must be configured"))?
            .to_owned();
        Ok(Runtime {
            traffic_interface,
            sample_interval,
            traffic_tx,
            clock_steps_tx: watch::channel(None).0,
            download: match settings.network.download_interface() {
                Some(interface) => Some(
                    Shaper::new(
                        &platform,
                        interface,
                        settings.network.download_base_kbits,
                        settings.network.download_min_kbits(),
                        settings.network.download_max_kbits(),
                    )
                    .await,
                ),
                None => None,
            },
            upload: match settings.network.upload_interface() {
                Some(interface) => Some(
                    Shaper::new(
                        &platform,
                        interface,
                        settings.network.upload_base_kbits,
                        settings.network.upload_min_kbits(),
                        settings.network.upload_max_kbits(),
                    )
                    .await,
                ),
                None => None,
            },
            platform,
            dry_run: settings.dry_run,
        })
    }

    /// Starts the runtime actor. It samples nothing until [`BeginSampling`].
    pub(crate) fn start(
        self: Arc<Self>,
        metrics: MetricsSender,
    ) -> (RuntimeRef, JoinHandle<anyhow::Result<()>>) {
        let prepared = RuntimeActor::prepare_with_mailbox(mailbox::bounded(4));
        let runtime = prepared.actor_ref().clone();
        let actor = RuntimeActor {
            runtime: self,
            metrics,
            clock: ClockTracker::default(),
            samplers: None,
            previous: None,
            generation: 0,
            restoring: false,
        };
        let task = tokio::spawn(async move { actors::outcome(prepared.run(actor).await) });
        (runtime, task)
    }

    pub(crate) fn clock_steps(&self) -> watch::Receiver<Option<ClockStep>> {
        let mut receiver = self.clock_steps_tx.subscribe();
        // A late subscriber must also handle an already-detected discontinuity.
        if receiver.borrow().is_some() {
            receiver.mark_changed();
        }
        receiver
    }

    pub async fn restore_shaper(&self, metrics: &MetricsSender) -> anyhow::Result<()> {
        let mut failures = Vec::new();
        for direction in [Direction::Download, Direction::Upload] {
            let Some(shaper) = self.shaper(direction) else {
                continue;
            };

            if let Err(e) = self.set_rate(direction, shaper.base_kbps, metrics).await {
                error!("Unable to restore shaper for {direction:?}: {e:?}");
                failures.push(format!("{direction:?}: {e:#}"));
            }
        }

        anyhow::ensure!(failures.is_empty(), "{}", failures.join("; "));
        Ok(())
    }

    async fn sample_traffic(
        &self,
        previous: &mut Option<(Instant, InterfaceStats)>,
        generation: &mut u16,
        metrics: &MetricsSender,
    ) {
        let stats = match self.platform.read_stats(&self.traffic_interface).await {
            Ok(stats) => stats,
            Err(err) => {
                log::warn!("Failed to read interface statistics: {err}");

                if previous.take().is_some() {
                    *generation = generation.wrapping_add(1);
                }

                self.traffic_tx.send_replace(None);
                return;
            }
        };

        let now = Instant::now();

        let Some((last_at, last_stats)) = previous.replace((now, stats)) else {
            self.traffic_tx.send_replace(None);
            return;
        };

        if stats.rx_bytes < last_stats.rx_bytes || stats.tx_bytes < last_stats.tx_bytes {
            *generation = generation.wrapping_add(1);
            self.traffic_tx.send_replace(None);
            return;
        }

        let elapsed = now.duration_since(last_at).as_secs_f64();

        if elapsed <= 0.0 {
            self.traffic_tx.send_replace(None);
            return;
        }

        const KBITS_PER_BYTE: f64 = 8.0 / 1_000.0;

        let rates = TrafficRates {
            sampled_at: now,
            _generation: *generation,
            rx_kbps: (stats.rx_bytes - last_stats.rx_bytes) as f64 * KBITS_PER_BYTE / elapsed,
            tx_kbps: (stats.tx_bytes - last_stats.tx_bytes) as f64 * KBITS_PER_BYTE / elapsed,
        };

        self.traffic_tx.send_replace(Some(rates));

        for (direction, traffic_kbps) in [
            (Direction::Download, rates.rx_kbps),
            (Direction::Upload, rates.tx_kbps),
        ] {
            metrics.send(Metric::traffic(direction, traffic_kbps));
        }
    }

    /// The latest traffic sample, if the last one succeeded.
    #[cfg_attr(not(all(feature = "ubus", unix)), allow(dead_code))]
    pub(crate) fn traffic(&self) -> Option<TrafficRates> {
        *self.traffic_tx.borrow()
    }

    /// Every traffic sample, `None` after a failed one.
    #[cfg_attr(not(all(feature = "ubus", unix)), allow(dead_code))]
    pub(crate) fn traffic_updates(&self) -> watch::Receiver<Option<TrafficRates>> {
        self.traffic_tx.subscribe()
    }

    pub(crate) fn shaper(&self, direction: Direction) -> Option<&Shaper> {
        match direction {
            Direction::Download => self.download.as_ref(),
            Direction::Upload => self.upload.as_ref(),
        }
    }

    /// Publishes the law's delay signal for `direction`. Only status readers
    /// see it; it changes nothing about shaping.
    pub(crate) fn report_delay(
        &self,
        direction: Direction,
        delay_ms: f64,
        threshold_ms: Option<f64>,
    ) -> anyhow::Result<()> {
        let shaper = self
            .shaper(direction)
            .ok_or_else(|| anyhow::anyhow!("No shaper configured for {direction:?}"))?;
        anyhow::ensure!(delay_ms.is_finite(), "Invalid delay: {delay_ms}");
        anyhow::ensure!(
            threshold_ms.is_none_or(f64::is_finite),
            "Invalid delay threshold: {threshold_ms:?}"
        );
        shaper.delay.send_modify(|reports| {
            reports.latest = Some(DelaySignal {
                delay_ms,
                threshold_ms,
            });
            reports.total_ms += delay_ms;
            reports.count += 1;
        });
        Ok(())
    }

    async fn set_rate(
        &self,
        direction: Direction,
        rate_kbps: f64,
        metrics: &MetricsSender,
    ) -> anyhow::Result<()> {
        let shaper = self
            .shaper(direction)
            .ok_or_else(|| anyhow::anyhow!("No shaper configured for {direction:?}"))?;

        anyhow::ensure!(
            rate_kbps.is_finite() && rate_kbps >= 0.0,
            "Invalid requested shaper rate: {rate_kbps}"
        );

        let mut rate_kbps = rate_kbps;
        if let Some(max_kbps) = shaper.max_kbps
            && rate_kbps > max_kbps
        {
            warn!(
                "Law requested {direction:?} rate above configured maximum: \
                 {rate_kbps} > {max_kbps} kbps, using the maximum"
            );
            rate_kbps = max_kbps;
        }

        if rate_kbps < shaper.min_kbps {
            warn!(
                "Law requested {direction:?} rate below configured minimum: \
                 {rate_kbps} < {} kbps",
                shaper.min_kbps
            );
        }

        self.platform
            .set_rate(&shaper.interface, rate_kbps.round() as u64, self.dry_run)
            .await?;
        shaper.rate.send_replace(Some(rate_kbps));
        metrics.send(Metric::rate(direction, rate_kbps));

        Ok(())
    }
}

pub(crate) type RuntimeRef = ActorRef<RuntimeActor>;

/// Owns the shapers' rates and the traffic and clock samplers.
pub(crate) struct RuntimeActor {
    runtime: Arc<Runtime>,
    metrics: MetricsSender,
    clock: ClockTracker,
    samplers: Option<Samplers>,
    previous: Option<(Instant, InterfaceStats)>,
    generation: u16,
    restoring: bool,
}

/// The sampling timers, started by [`BeginSampling`]. They live in the actor,
/// so they hold no reference that keeps it running.
struct Samplers {
    clock: time::Interval,
    traffic: time::Interval,
}

impl Actor for RuntimeActor {
    type Args = Self;
    type Error = Infallible;

    async fn on_start(state: Self, _: ActorRef<Self>) -> Result<Self, Infallible> {
        Ok(state)
    }

    /// Ticks come before mail: every reader of the clock watch depends on a
    /// prompt sample.
    async fn next(
        &mut self,
        actor: WeakActorRef<Self>,
        mailbox: &mut MailboxReceiver<Self>,
    ) -> Result<Option<Signal<Self>>, Infallible> {
        let Some(samplers) = &mut self.samplers else {
            return Ok(mailbox.recv().await);
        };
        Ok(tokio::select! {
            biased;
            _ = samplers.clock.tick() => actors::own_mail(&actor, ClockTick),
            _ = samplers.traffic.tick() => actors::own_mail(&actor, TrafficTick),
            signal = mailbox.recv() => signal,
        })
    }
}

pub(crate) struct BeginSampling;
struct ClockTick;
struct TrafficTick;
pub(crate) struct SetRate(pub Direction, pub f64);
pub(crate) struct RestoreShaping;

impl Message<BeginSampling> for RuntimeActor {
    type Reply = anyhow::Result<()>;

    async fn handle(
        &mut self,
        _: BeginSampling,
        _: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        anyhow::ensure!(self.samplers.is_none(), "sampling has already begun");
        self.clock.sample();
        self.previous = self
            .runtime
            .platform
            .read_stats(&self.runtime.traffic_interface)
            .await
            .ok()
            .map(|stats| (Instant::now(), stats));
        let mut clock = time::interval(CLOCK_SAMPLE_INTERVAL);
        clock.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        let interval = self.runtime.sample_interval;
        let mut traffic = time::interval_at(time::Instant::now() + interval, interval);
        traffic.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
        self.samplers = Some(Samplers { clock, traffic });
        Ok(())
    }
}

impl Message<ClockTick> for RuntimeActor {
    type Reply = ();

    async fn handle(&mut self, _: ClockTick, _: &mut Context<Self, ()>) {
        if let Some(step) = self.clock.sample() {
            warn!("Local clock stepped by {:.3} seconds", step.delta_secs);
            self.runtime.clock_steps_tx.send_replace(Some(step));
        }
    }
}

impl Message<TrafficTick> for RuntimeActor {
    type Reply = ();

    async fn handle(&mut self, _: TrafficTick, _: &mut Context<Self, ()>) {
        if !self.restoring {
            self.runtime
                .sample_traffic(&mut self.previous, &mut self.generation, &self.metrics)
                .await;
        }
    }
}

impl Message<SetRate> for RuntimeActor {
    type Reply = anyhow::Result<()>;

    async fn handle(
        &mut self,
        SetRate(direction, rate): SetRate,
        _: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        anyhow::ensure!(!self.restoring, "shaper is shutting down");
        self.runtime.set_rate(direction, rate, &self.metrics).await
    }
}

/// kameo has one queue, so this waits behind rate changes already queued.
/// Those come from the laws, which are stopped before the shapers are restored.
impl Message<RestoreShaping> for RuntimeActor {
    type Reply = anyhow::Result<()>;

    async fn handle(
        &mut self,
        _: RestoreShaping,
        _: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        self.restoring = true;
        let result = self.runtime.restore_shaper(&self.metrics).await;
        self.metrics = MetricsSender::disabled();
        result
    }
}
