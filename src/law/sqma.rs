// SPDX-FileCopyrightText: 2026-Present Nils Andreas Svee mailto:contact@lochnair.net (github @Lochnair)
//
// SPDX-License-Identifier: MPL-2.0

use std::{
    collections::{HashMap, VecDeque},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::Context;
use garde::{Path, Report, Validate};
use log::{debug, info, warn};
use serde::Deserialize;

use crate::{
    diagnostics::{DiagnosticRecord, DiagnosticsSender, DirectionStatistics, SpeedHistory},
    error::ChannelClosed,
    law::{Cadence, Law, LawContext, LawStore},
    measurement::model::{
        MeasurementEvent, MeasurementOutcome, MeasurementTarget, OneWayLatency, OneWayRejection,
        OneWayStatus,
    },
    metrics::Metric,
    runtime::{Direction, Shaper},
    settings::{rules, warning},
};

const BASELINE_HALF_LIFE_SECS: f64 = 135.0;
const RECENT_HALF_LIFE_SECS: f64 = 0.4;
const STALE_AFTER: Duration = Duration::from_secs(30);
// Let queues drain before rebuilding all baselines after a local clock step.
const MEASUREMENT_SETTLE_TIME: Duration = Duration::from_secs(5);

// With save_history set, the recorded safe rates are saved in the law's store
// so a service restart does not throw them away.
const HISTORY_FILE: &str = "history.txt";
const HISTORY_SAVE_EVERY: Duration = Duration::from_secs(30);
const HISTORY_MAX_AGE_SECS: u64 = 6 * 3600;
const HISTORY_HEADER: &str = "unravel-history 1";

/// SQMA's own configuration, read from `law.sqma`.
#[derive(Clone, Debug, Deserialize, garde::Validate, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub(crate) struct SqmaSettings {
    #[garde(range(min = 0.0))]
    pub(crate) download_delay_ms: f64,
    #[garde(range(min = 0.0))]
    pub(crate) high_load_level: f64,
    #[garde(custom(rules::change_interval))]
    pub(crate) min_change_interval: f64,
    #[garde(range(min = 1))]
    pub(crate) speed_hist_size: u32,
    /// Probe and traffic sampling period, in seconds.
    #[garde(custom(rules::timer_period))]
    pub(crate) tick_interval: f64,
    #[garde(range(min = 0.0))]
    pub(crate) upload_delay_ms: f64,
    /// At or below low_load_level, each cut can take the rate no lower than
    /// this fraction of the current rate (0 through 0.99, with 0 disabling the floor).
    #[garde(range(min = 0.0, max = 0.99))]
    pub(crate) low_load_cut_floor: f64,
    /// When the delay is under the threshold and load is at or below
    /// low_load_level, step the rate towards the median of the recorded
    /// safe rates by this percentage of the base rate per evaluation
    /// (0 = off, the upstream behaviour).
    #[garde(range(min = 0.0, max = 100.0))]
    pub(crate) idle_recovery_percent: f64,
    /// Load at or below which low_load_cut_floor and idle_recovery_percent
    /// act. Above it, the decision is unchanged from upstream.
    #[garde(range(min = 0.0, max = 1.0))]
    pub(crate) low_load_level: f64,
    /// Keep the recorded safe rates across a service restart. They are read
    /// at startup if under 6 h old and saved with the same speed_hist_size
    /// and base rate. Off by default, the upstream behaviour.
    pub(crate) save_history: bool,
}

impl Default for SqmaSettings {
    fn default() -> Self {
        Self {
            download_delay_ms: 15.0,
            high_load_level: 0.8,
            min_change_interval: 0.5,
            speed_hist_size: 100,
            tick_interval: 0.5,
            upload_delay_ms: 15.0,
            low_load_cut_floor: 0.0,
            idle_recovery_percent: 0.0,
            low_load_level: 0.3,
            save_history: false,
        }
    }
}

impl SqmaSettings {
    /// Validates the `law.sqma` table.
    fn validated(self) -> anyhow::Result<Self> {
        let settings = self;
        let mut report = Report::new();
        settings.validate_into(&(), &mut || Path::new("law").join("sqma"), &mut report);
        if garde::select!(report, law.sqma.high_load_level)
            .next()
            .is_none()
        {
            settings.warn_about_high_load_level();
        }
        if report.is_empty() {
            Ok(settings)
        } else {
            Err(anyhow::Error::new(report).context("settings validation failed"))
        }
    }

    fn warn_about_high_load_level(&self) {
        if self.high_load_level == 0.0 {
            warning(
                "law.sqma.high_load_level",
                "0 causes any positive load to be treated as high load",
            );
        } else if self.high_load_level > 1.0 {
            warning(
                "law.sqma.high_load_level",
                format!(
                    "{} requires utilisation to exceed the current shaper rate \
                     before the high-load threshold is reached",
                    self.high_load_level,
                ),
            );
        }
    }
}

struct RateState {
    current_kbps: f64,
    safe_rates: VecDeque<f64>,
    /// How many safe rates are recorded rather than startup placeholders.
    /// Recorded rates sit at the back.
    observed: usize,
    /// Base the history was learned against.
    base_kbps: f64,
}

/// The saved history, without the header and time lines.
/// One line per direction: `<name> <base> <count> <rate>...`, recorded rates only.
fn history_body(size: usize, dirs: &[(&str, f64, &RateState)]) -> String {
    let mut body = format!("size {size}\n");
    for (name, base, state) in dirs {
        let skip = state.safe_rates.len() - state.observed;
        let recorded: Vec<String> = state
            .safe_rates
            .iter()
            .skip(skip)
            .map(|r| r.to_string())
            .collect();
        body.push_str(&format!(
            "{name} {base} {} {}\n",
            recorded.len(),
            recorded.join(" ")
        ));
    }
    body
}

/// Parse a saved history. None if it is malformed, from a
/// different history size, or older than HISTORY_MAX_AGE_SECS.
fn parse_history(text: &str, now_unix: u64, size: usize) -> Option<Vec<(String, f64, Vec<f64>)>> {
    let mut lines = text.lines();
    if lines.next()? != HISTORY_HEADER {
        return None;
    }
    let saved: u64 = lines.next()?.strip_prefix("saved ")?.parse().ok()?;
    if saved > now_unix + 60 || now_unix.saturating_sub(saved) > HISTORY_MAX_AGE_SECS {
        return None;
    }
    let saved_size: usize = lines.next()?.strip_prefix("size ")?.parse().ok()?;
    if saved_size != size {
        return None;
    }
    let mut dirs = vec![];
    for line in lines {
        let mut words = line.split_whitespace();
        let name = words.next()?.to_string();
        let base: f64 = words.next()?.parse().ok()?;
        let count: usize = words.next()?.parse().ok()?;
        let rates: Vec<f64> = words
            .map(|w| w.parse::<f64>())
            .collect::<Result<_, _>>()
            .ok()?;
        if !(base.is_finite() && base > 0.0)
            || rates.len() != count
            || count > size
            || rates
                .iter()
                .any(|r| !r.is_finite() || *r <= 0.0 || *r > 10.0 * base)
        {
            return None;
        }
        dirs.push((name, base, rates));
    }
    Some(dirs)
}

/// Put saved recorded rates at the back of the history, oldest first.
fn restore_samples(state: &mut RateState, rates: &[f64]) {
    let n = rates.len().min(state.safe_rates.len());
    for r in &rates[rates.len() - n..] {
        state.safe_rates.pop_front();
        state.safe_rates.push_back(*r);
    }
    state.observed = n;
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl RateState {
    fn new(base_speed: f64, size: u32, rng: &mut fastrand::Rng) -> Self {
        let mut rates = VecDeque::new();

        for _ in 0..size {
            rates.push_back((rng.f64() * 0.2 + 0.75) * base_speed);
        }

        Self {
            current_kbps: base_speed,
            safe_rates: rates,
            observed: 0,
            base_kbps: base_speed,
        }
    }

    fn calculate_rate(
        &mut self,
        shaper: &Shaper,
        traffic_kbps: f64,
        deltas: &[f64],
        delay_threshold_ms: f64,
        settings: &SqmaSettings,
        rng: &mut fastrand::Rng,
    ) -> f64 {
        let mut next_kbps = self.current_kbps;

        if !deltas.is_empty() {
            let delta = deltas[deltas.len() / 2];
            let load = traffic_kbps / self.current_kbps;

            if delta > 0.0 {
                if delta < delay_threshold_ms && load > settings.high_load_level {
                    self.safe_rates.pop_front();
                    self.safe_rates.push_back(traffic_kbps.floor());
                    self.observed = (self.observed + 1).min(self.safe_rates.len());

                    let max_rate = self
                        .safe_rates
                        .iter()
                        .copied()
                        .max_by(f64::total_cmp)
                        .unwrap();
                    next_kbps = self.current_kbps
                        * (1.0 + 0.1 * (1.0_f64 - self.current_kbps / max_rate).max(0.0))
                        + (shaper.base_kbps * 0.03);
                }

                if delta > delay_threshold_ms {
                    let rnd_rate = self.safe_rates[rng.usize(..self.safe_rates.len())];
                    next_kbps = rnd_rate.min(0.9 * traffic_kbps);

                    // At low load, each cut can take the rate no lower than
                    // low_load_cut_floor times the current rate.
                    if settings.low_load_cut_floor > 0.0 && load <= settings.low_load_level {
                        next_kbps = next_kbps.max(self.current_kbps * settings.low_load_cut_floor);
                    }
                }
            }

            // With the delay at or under the threshold and the link not
            // busy, step towards the median of the safe-rate history. This
            // sits outside the delta > 0 check, as the median delta on an
            // idle link can be exactly 0. Only recorded rates count: the
            // startup placeholders would pull an idle link towards about 85%
            // of the base rate after every restart.
            if settings.idle_recovery_percent > 0.0
                && self.observed > 0
                && delta <= delay_threshold_ms
                && load <= settings.low_load_level
            {
                let skip = self.safe_rates.len() - self.observed;
                let mut rates: Vec<f64> = self.safe_rates.iter().skip(skip).copied().collect();
                rates.sort_by(f64::total_cmp);
                let target = rates[rates.len() / 2].max(shaper.min_kbps);
                let step = shaper.base_kbps * settings.idle_recovery_percent / 100.0;
                if self.current_kbps < target {
                    next_kbps = (self.current_kbps + step).min(target);
                } else if self.current_kbps > target {
                    next_kbps = (self.current_kbps - step).max(target);
                }
            }
        }

        next_kbps
            .max(shaper.min_kbps)
            .min(shaper.max_kbps.unwrap_or(f64::INFINITY))
            .floor()
    }
}

pub(crate) struct SqmaLaw {
    settings: SqmaSettings,

    reflectors: HashMap<MeasurementTarget, ReflectorState>,
    /// Also retained after settling to exclude late replies to older probes.
    measurements_after: Option<Instant>,

    download: Option<RateState>,
    upload: Option<RateState>,

    fast_factor: f64,
    slow_factor: f64,

    rng: fastrand::Rng,
    diagnostics: Option<DiagnosticsSender>,

    // Restart-proof safe-rate history, when save_history is on.
    history_saved_at: Option<Instant>,
    history_saved_body: String,

    // Missing reflector data is checked every tick; warn once per episode.
    warned_no_deltas: bool,
}

#[async_trait::async_trait]
impl Law for SqmaLaw {
    fn name(&self) -> &str {
        "sqma"
    }

    fn cadence(&self) -> Cadence {
        let tick = Duration::from_secs_f64(self.settings.tick_interval);
        Cadence {
            probe: tick,
            traffic: tick,
        }
    }

    async fn run(
        self: Box<Self>,
        ctx: LawContext,
        mut measurements: tokio::sync::broadcast::Receiver<MeasurementEvent>,
    ) -> anyhow::Result<()> {
        let interval = Duration::from_secs_f64(self.settings.min_change_interval);
        let mut ticker = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(10),
            interval,
        );
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut clock = ctx.clock_steps.clone();
        let metrics = ctx.metrics.clone();
        let (fault, mut failed) = crate::actors::ActorFault::channel();
        let (law, task) = SqmaActor::spawn(
            SqmaState {
                law: *self,
                ctx,
                initialized: false,
                fault,
            },
            1,
        )
        .await?;

        task.drive(async move {
            loop {
                tokio::select! {
                    biased;
                    failure = &mut failed => return Err(failure.map_err(|_| ChannelClosed)?),
                    changed = clock.changed() => {
                        changed.context("Clock-step channel closed")?;
                        law.clock_changed(ClockChanged).await?;
                    }
                    _ = ticker.tick() => law.evaluate(Evaluate).await?,
                    event = measurements.recv() => match event {
                        Ok(event) => law.measure(event).await?,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(count)) => {
                            warn!("Control law missed {count} measurement events");
                            metrics.send(Metric::event("measurement_lag", "control_law", None));
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            return Err(ChannelClosed).context("Measurement channel closed");
                        }
                    }
                }
            }
        })
        .await
    }
}

struct ClockChanged;
struct Evaluate;

struct SqmaState {
    law: SqmaLaw,
    ctx: LawContext,
    initialized: bool,
    fault: crate::actors::ActorFault,
}

crate::actors::actor! {
    SqmaActor, SqmaRef, SqmaMessage for SqmaState, priority = true;
    tell { Measurement(MeasurementEvent) => measure; }
    ask {
        Clock(ClockChanged) -> () => clock_changed with Duration::from_secs(2);
        Evaluate(Evaluate) -> () => evaluate;
    }
}

impl SqmaState {
    async fn measure(&mut self, event: MeasurementEvent) {
        let result = self.clock_changed(ClockChanged).await;
        if result.is_ok() {
            self.law.observe(event, &self.ctx);
        }
        self.fault.report(result);
    }

    async fn clock_changed(&mut self, _: ClockChanged) -> anyhow::Result<()> {
        // Check before every observation and evaluation, even if the actor
        // received a data message before the separate clock notification.
        if self
            .ctx
            .clock_steps
            .has_changed()
            .context("Clock-step channel closed")?
        {
            let step = *self.ctx.clock_steps.borrow_and_update();
            if let Some(step) = step {
                warn!(
                    "SQMA resetting after local clock step of {:.3}s detected {:?} ago",
                    step.delta_secs,
                    step.detected_at.elapsed()
                );
                self.law.recover_after_clock_step(&self.ctx).await?;
            }
        }
        Ok(())
    }

    async fn evaluate(&mut self, _: Evaluate) -> anyhow::Result<()> {
        self.clock_changed(ClockChanged).await?;
        if self
            .law
            .measurements_after
            .is_some_and(|until| Instant::now() < until)
        {
            return Ok(());
        }
        if self.initialized {
            self.law.evaluate(&mut self.ctx).await?;
        } else {
            self.law.initialize(&self.ctx).await?;
            self.initialized = true;
        }

        self.law
            .reflectors
            .retain(|_, state| state.last_usable_at.elapsed() <= STALE_AFTER);
        Ok(())
    }
}

impl SqmaLaw {
    /// `settings` is the `law.sqma` table.
    pub fn new(
        settings: SqmaSettings,
        diagnostics: Option<DiagnosticsSender>,
    ) -> anyhow::Result<Self> {
        let settings = settings.validated()?;
        let tick = settings.tick_interval;

        Ok(Self {
            settings,
            reflectors: HashMap::new(),
            measurements_after: None,
            download: None,
            upload: None,
            fast_factor: (0.5_f64.ln() / (RECENT_HALF_LIFE_SECS / tick)).exp(),
            slow_factor: (0.5_f64.ln() / (BASELINE_HALF_LIFE_SECS / tick)).exp(),
            rng: fastrand::Rng::new(),
            diagnostics,
            history_saved_at: None,
            history_saved_body: String::new(),
            warned_no_deltas: false,
        })
    }

    /// Put back the recorded rates saved before a restart.
    async fn restore_history(
        &self,
        store: &LawStore,
        name: &str,
        base_kbps: f64,
        state: &mut RateState,
    ) {
        if !self.settings.save_history {
            return;
        }
        let text = match store.read(HISTORY_FILE).await {
            Ok(Some(text)) => text,
            Ok(None) => return,
            Err(error) => {
                warn!("Not restoring saved history: {error:#}");
                return;
            }
        };
        let size = state.safe_rates.len();
        let Some(dirs) = parse_history(&text, unix_now(), size) else {
            warn!("Ignoring saved history: unreadable, stale or a different history size");
            return;
        };
        let Some((_, saved_base, rates)) = dirs.iter().find(|(n, _, _)| n == name) else {
            return;
        };
        if *saved_base != base_kbps {
            info!("Not restoring {name} history: base was {saved_base}, now {base_kbps}");
            return;
        }
        restore_samples(state, rates);
        info!("Restored {} recorded {name} safe rates", rates.len());
    }

    /// Write the recorded rates out, at most every 30 s and only if they changed.
    async fn save_history(&mut self, store: &LawStore, now: Instant) {
        if !self.settings.save_history {
            return;
        }
        if self
            .history_saved_at
            .is_some_and(|t| now.saturating_duration_since(t) < HISTORY_SAVE_EVERY)
        {
            return;
        }
        self.history_saved_at = Some(now);
        let mut dirs = vec![];
        for (name, state) in [
            ("download", self.download.as_ref()),
            ("upload", self.upload.as_ref()),
        ] {
            if let Some(state) = state {
                dirs.push((name, state.base_kbps, state));
            }
        }
        let size = dirs.first().map_or(0, |(_, _, s)| s.safe_rates.len());
        let body = history_body(size, &dirs);
        if body == self.history_saved_body {
            return;
        }
        let text = format!("{HISTORY_HEADER}\nsaved {}\n{body}", unix_now());
        match store.write(HISTORY_FILE, &text).await {
            Ok(()) => self.history_saved_body = body,
            Err(error) => warn!("Could not save history: {error:#}"),
        }
    }

    async fn recover_after_clock_step(&mut self, ctx: &LawContext) -> anyhow::Result<()> {
        self.reflectors.clear();
        for (direction, state) in [
            (Direction::Download, self.download.as_mut()),
            (Direction::Upload, self.upload.as_mut()),
        ] {
            if let Some(shaper) = ctx.shaper(direction) {
                ctx.set_rate(direction, shaper.min_kbps).await?;
                if let Some(state) = state {
                    state.current_kbps = shaper.min_kbps;
                }
            }
        }
        // Start the hold after lowering both rates, not when Runtime detected the step.
        self.measurements_after = Some(Instant::now() + MEASUREMENT_SETTLE_TIME);
        ctx.metrics.send(Metric::event(
            "measurement_recovery",
            "local_clock_step",
            None,
        ));
        Ok(())
    }

    async fn initialize(&mut self, ctx: &super::LawContext) -> anyhow::Result<()> {
        let size = self.settings.speed_hist_size;

        if let Some(shaper) = ctx.shaper(Direction::Download) {
            let initial = if self.measurements_after.is_some() {
                shaper.min_kbps
            } else {
                (shaper.base_kbps * 0.6).max(shaper.min_kbps)
            };

            ctx.set_rate(Direction::Download, initial).await?;

            let mut state = RateState::new(shaper.base_kbps, size, &mut self.rng);
            state.current_kbps = initial;
            self.restore_history(ctx.store(), "download", shaper.base_kbps, &mut state)
                .await;

            self.download = Some(state);
        }

        if let Some(shaper) = ctx.shaper(Direction::Upload) {
            let initial = if self.measurements_after.is_some() {
                shaper.min_kbps
            } else {
                (shaper.base_kbps * 0.6).max(shaper.min_kbps)
            };

            ctx.set_rate(Direction::Upload, initial).await?;

            let mut state = RateState::new(shaper.base_kbps, size, &mut self.rng);
            state.current_kbps = initial;
            self.restore_history(ctx.store(), "upload", shaper.base_kbps, &mut state)
                .await;

            self.upload = Some(state);
        }

        Ok(())
    }

    fn deltas(&self, targets: &[MeasurementTarget], now: Instant) -> (Vec<f64>, Vec<f64>) {
        let mut down = Vec::with_capacity(targets.len());
        let mut up = Vec::with_capacity(targets.len());

        let max_age = Duration::from_secs_f64(self.settings.tick_interval * 2.0);

        for target in targets {
            let Some(state) = self.reflectors.get(target) else {
                continue;
            };

            if !state.valid || now.saturating_duration_since(state.last_usable_at) >= max_age {
                continue;
            }

            let down_delta = state.recent.down - state.baseline.down;
            let up_delta = state.recent.up - state.baseline.up;

            down.push(down_delta);
            up.push(up_delta);

            debug!(
                "Reflector: {} ({}) down_delay: {} up_delay: {}",
                target.peer(),
                target.protocol_name(),
                down_delta,
                up_delta
            );
        }

        down.sort_by(f64::total_cmp);
        up.sort_by(f64::total_cmp);

        (down, up)
    }

    async fn evaluate(&mut self, ctx: &mut super::LawContext) -> anyhow::Result<()> {
        let now = Instant::now();

        let (down_deltas, up_deltas) = self.deltas(&ctx.applied.borrow().active_targets(), now);

        if down_deltas.is_empty() || up_deltas.is_empty() {
            if !self.warned_no_deltas {
                warn!("No reflector data available, dropping to minimum rates");
                self.warned_no_deltas = true;
            }
            ctx.metrics
                .send(Metric::event("reflector_unavailable", "", None));

            for (direction, state) in [
                (Direction::Download, self.download.as_mut()),
                (Direction::Upload, self.upload.as_mut()),
            ] {
                let (Some(state), Some(shaper)) = (state, ctx.shaper(direction)) else {
                    continue;
                };

                ctx.set_rate(direction, shaper.min_kbps).await?;
                state.current_kbps = shaper.min_kbps;
            }

            return Ok(());
        }
        if self.warned_no_deltas {
            info!("Reflector data available again");
            self.warned_no_deltas = false;
        }

        let Some(traffic) = *ctx.traffic.borrow() else {
            // No traffic sample available. Retain current rates.
            ctx.metrics
                .send(Metric::event("traffic_sample_unavailable", "", None));
            return Ok(());
        };

        // Load uses the rate in effect during the traffic sample, before this evaluation.
        let (down_load, up_load) = if self.diagnostics.is_some() {
            (
                self.download
                    .as_ref()
                    .map(|s| traffic.rx_kbps / s.current_kbps),
                self.upload
                    .as_ref()
                    .map(|s| traffic.tx_kbps / s.current_kbps),
            )
        } else {
            (None, None)
        };

        for (direction, state, deltas, traffic_kbps, delay_ms) in [
            (
                Direction::Download,
                self.download.as_mut(),
                down_deltas.as_slice(),
                traffic.rx_kbps,
                self.settings.download_delay_ms,
            ),
            (
                Direction::Upload,
                self.upload.as_mut(),
                up_deltas.as_slice(),
                traffic.tx_kbps,
                self.settings.upload_delay_ms,
            ),
        ] {
            let (Some(state), Some(shaper)) = (state, ctx.shaper(direction)) else {
                continue;
            };

            let next = state.calculate_rate(
                shaper,
                traffic_kbps,
                deltas,
                delay_ms,
                &self.settings,
                &mut self.rng,
            );

            if next != state.current_kbps {
                ctx.set_rate(direction, next).await?;
                state.current_kbps = next;
            }

            let delta = deltas[deltas.len() / 2];
            ctx.report_delay(direction, delta, Some(delay_ms)).await?;
            ctx.metrics.send(
                Metric::law("delta")
                    .tag("direction", direction.as_str())
                    .field("delta_delay", delta),
            );
        }

        self.save_history(ctx.store(), now).await;

        if let Some(diagnostics) = &mut self.diagnostics {
            diagnostics.publish(now, |history_due| DiagnosticRecord {
                time: SystemTime::now(),
                download: self.download.as_ref().map(|s| DirectionStatistics {
                    load: down_load.unwrap(),
                    delta_ms: down_deltas[down_deltas.len() / 2],
                    rate_kbps: s.current_kbps,
                }),
                upload: self.upload.as_ref().map(|s| DirectionStatistics {
                    load: up_load.unwrap(),
                    delta_ms: up_deltas[up_deltas.len() / 2],
                    rate_kbps: s.current_kbps,
                }),
                history: history_due.then(|| SpeedHistory {
                    download: self
                        .download
                        .as_ref()
                        .map(|s| s.safe_rates.iter().copied().collect()),
                    upload: self
                        .upload
                        .as_ref()
                        .map(|s| s.safe_rates.iter().copied().collect()),
                }),
            });
        }

        Ok(())
    }

    fn observe(&mut self, event: MeasurementEvent, ctx: &super::LawContext) {
        let MeasurementOutcome::Reply { one_way, .. } = event.outcome else {
            return;
        };
        if !ctx.applied.borrow().is_active(&event.target) {
            // Demoted targets can still have retained history. Consume their
            // reference invalidations without changing the active shaper rates.
            if let Some(state) = self.reflectors.get(&event.target)
                && event.started_at > state.last_started_at
                && one_way.is_some_and(|o| o.status == OneWayStatus::ReferenceChanged)
            {
                self.reflectors.remove(&event.target);
            }
            return;
        }
        let rejection = one_way.and_then(|latency| match latency.status {
            OneWayStatus::Unusable(reason) => Some(reason),
            _ => None,
        });
        let missing_timing =
            one_way.is_none() && !matches!(event.target, MeasurementTarget::IcmpEcho { .. });
        if missing_timing || rejection.is_some() {
            // A delayed observation must not invalidate more recent history.
            if rejection != Some(OneWayRejection::OutOfOrder)
                && let Some(state) = self.reflectors.get_mut(&event.target)
                && event.started_at > state.last_started_at
            {
                state.valid = false;
                state.last_started_at = event.started_at;
            }
            if let Some(reason) = rejection {
                ctx.metrics.send(Metric::event(
                    "directional_rejected",
                    reason.reason(),
                    Some(event.target.peer()),
                ));
            }
            return;
        }
        let Some(rtt_ms) = event.rtt_ms() else {
            return;
        };
        if self
            .measurements_after
            .is_some_and(|after| event.started_at < after)
        {
            return;
        }
        if let Some(state) = self.reflectors.get(&event.target) {
            if event.started_at <= state.last_started_at {
                return;
            }
            if one_way.is_some_and(|o| o.status == OneWayStatus::ReferenceChanged) {
                // Rebuild only this target from its accepted new reference,
                // as for a newly active target. Other reflectors remain usable.
                self.reflectors.remove(&event.target);
                ctx.metrics.send(Metric::event(
                    "measurement_recovery",
                    "directional_reference_changed",
                    Some(event.target.peer()),
                ));
            }
        }
        let sample = EwmaStats::from_reply(rtt_ms, one_way);
        let state = self
            .reflectors
            .entry(event.target.clone())
            .or_insert_with(|| ReflectorState::new(sample, event.started_at, event.completed_at));
        state.update(
            sample,
            event.started_at,
            event.completed_at,
            self.slow_factor,
            self.fast_factor,
        );
        let reflector = event.target.peer().to_string();
        for (direction, baseline, recent) in [
            ("up", state.baseline.up, state.recent.up),
            ("down", state.baseline.down, state.recent.down),
        ] {
            ctx.metrics.send(
                Metric::law("baseline")
                    .tag("reflector", reflector.as_str())
                    .tag("direction", direction)
                    .field("baseline_ewma", baseline)
                    .field("recent_ewma", recent),
            );
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct EwmaStats {
    pub down: f64,
    pub up: f64,
}

impl EwmaStats {
    fn from_reply(rtt_ms: f64, one_way: Option<OneWayLatency>) -> Self {
        Self {
            down: one_way
                .map(|o| o.downlink.as_nanos() as f64 / 1000000.0)
                .unwrap_or(rtt_ms / 2.0),
            up: one_way
                .map(|o| o.uplink.as_nanos() as f64 / 1000000.0)
                .unwrap_or(rtt_ms / 2.0),
        }
    }

    fn update(&mut self, sample: Self, factor: f64) {
        self.down = self.down * factor + sample.down * (1.0 - factor);
        self.up = self.up * factor + sample.up * (1.0 - factor);
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ReflectorState {
    pub baseline: EwmaStats,
    pub recent: EwmaStats,
    /// Freshness of usable data, independent of raw reply liveness.
    pub last_usable_at: Instant,
    last_started_at: Instant,
    pub valid: bool,
}

impl ReflectorState {
    fn new(sample: EwmaStats, started_at: Instant, received_at: Instant) -> Self {
        Self {
            baseline: sample,
            recent: sample,
            last_usable_at: received_at,
            last_started_at: started_at,
            valid: true,
        }
    }

    fn update(
        &mut self,
        sample: EwmaStats,
        started_at: Instant,
        received_at: Instant,
        slow_factor: f64,
        fast_factor: f64,
    ) {
        if received_at.saturating_duration_since(self.last_usable_at) > STALE_AFTER {
            *self = Self::new(sample, started_at, received_at);
        }
        self.last_usable_at = received_at;
        self.last_started_at = started_at;
        self.baseline.update(sample, slow_factor);
        self.recent.update(sample, fast_factor);
        self.baseline.down = self.baseline.down.min(self.recent.down);
        self.baseline.up = self.baseline.up.min(self.recent.up);
        self.valid = true;
    }
}

#[cfg(test)]
mod actor_tests {
    use super::*;
    use crate::{
        law::LawStore,
        measurement::{
            model::MeasurementRole,
            plan::{AppliedState, AppliedTarget, MeasurementAssignment},
            scheduler::ProbeSchedule,
        },
        metrics::MetricsSender,
        runtime::Runtime,
        settings::ObservabilitySettings,
        time::ClockStep,
    };
    use std::{net::Ipv4Addr, path::Path, sync::Arc};
    use tokio::sync::{mpsc, watch};

    #[tokio::test]
    async fn queued_observation_checks_the_clock_snapshot_before_updating_sqma() {
        let runtime = Runtime::without_shapers();
        let (shaper, _runtime_task) = runtime
            .clone()
            .start(MetricsSender::disabled())
            .await
            .unwrap();
        let (clock, clock_steps) = watch::channel(None);
        let (_traffic, traffic) = watch::channel(None);
        let target = MeasurementTarget::IcmpEcho {
            endpoint: Ipv4Addr::LOCALHOST,
        };
        let (_applied, applied) = watch::channel(AppliedState {
            revision: 1,
            targets: vec![AppliedTarget {
                ready: true,
                assignment: MeasurementAssignment {
                    target: target.clone(),
                    role: MeasurementRole::Active,
                    schedule: ProbeSchedule {
                        period: Duration::from_secs(1),
                        offset: Duration::ZERO,
                    },
                },
            }],
            rejected_revision: None,
        });
        let (metrics, mut recorded) = mpsc::channel(8);
        let metrics = MetricsSender::new(
            metrics,
            Arc::default(),
            &ObservabilitySettings {
                export_law_metrics: true,
                ..ObservabilitySettings::default()
            },
        );
        let mut ctx = LawContext::new(
            metrics,
            runtime,
            shaper,
            applied,
            traffic,
            1,
            LawStore::new(Path::new("/tmp"), "sqma").unwrap(),
        );
        ctx.clock_steps = clock_steps;
        let (fault, _failure) = crate::actors::ActorFault::channel();
        let (actor, _task) = SqmaActor::spawn(
            SqmaState {
                law: SqmaLaw::new(SqmaSettings::default(), None).unwrap(),
                ctx,
                initialized: false,
                fault,
            },
            1,
        )
        .await
        .unwrap();

        let finished = Instant::now();
        clock.send_replace(Some(ClockStep {
            detected_at: finished,
            delta_secs: 1.0,
        }));
        // Deliberately enqueue the observation before sending any clock message.
        actor
            .measure(MeasurementEvent {
                target,
                started_at: finished - Duration::from_millis(10),
                completed_at: finished,
                outcome: MeasurementOutcome::Reply {
                    round_trip: None,
                    one_way: None,
                },
            })
            .await
            .unwrap();
        actor.evaluate(Evaluate).await.unwrap();

        let (event, _) = recorded.try_recv().unwrap();
        assert!(matches!(event, Metric::Event { reason, .. } if reason == "local_clock_step"));
        assert!(
            recorded.try_recv().is_err(),
            "pre-step sample must not produce baseline metrics"
        );
    }
}
