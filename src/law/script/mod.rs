// SPDX-FileCopyrightText: 2026-Present Nils Andreas Svee mailto:contact@lochnair.net (github @Lochnair)
//
// SPDX-License-Identifier: MPL-2.0

//! A control law written as a script. This module is language-free: it owns
//! the loop, the events, `ctx` and config conversion. Each language is a
//! [`Backend`] in its own file behind its own cargo feature.

mod config;
#[cfg(feature = "lua")]
mod lua;

pub(crate) use config::ScriptConfig;

use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::Context;
use log::warn;
use ractor::{Actor, ActorCell, ActorProcessingErr, ActorRef};
use tokio::{
    sync::broadcast::{self, error::RecvError},
    task::JoinHandle,
    time,
};

use crate::{
    actors,
    error::ChannelClosed,
    law::{Cadence, Law, LawContext},
    measurement::model::{MeasurementEvent, MeasurementOutcome, OneWayStatus},
    metrics::Metric,
    runtime::Direction,
};

pub(super) trait Backend: Send {
    /// Read once, right after loading.
    fn cadence(&self) -> anyhow::Result<ScriptCadence>;

    /// The declared configuration, read and checked once, right after loading.
    fn config(&self) -> anyhow::Result<ScriptConfig>;

    /// What the script's `validate` hook finds wrong with `config`, which
    /// has passed the declared types and bounds. Nothing without the hook.
    fn validate(&self, config: &serde_json::Value) -> anyhow::Result<Vec<String>>;

    /// Calls the hook for `event`. An absent optional hook is not an error.
    fn call(&mut self, event: &Event, ctx: &ScriptCtx<'_>) -> anyhow::Result<()>;
}

pub(super) struct ScriptCadence {
    pub cadence: Cadence,
    /// `cadence.timer`; set exactly when the script has `on_timer`.
    pub timer: Option<Duration>,
}

/// What a hook is called with. Times are seconds since the law started.
pub(super) enum Event {
    Init(serde_json::Value),
    Measurement(Measurement),
    Traffic(Traffic),
    Timer(f64),
    ClockStep,
}

impl Event {
    pub fn hook(&self) -> &'static str {
        match self {
            Event::Init(_) => "init",
            Event::Measurement(_) => "on_measurement",
            Event::Traffic(_) => "on_traffic",
            Event::Timer(_) => "on_timer",
            Event::ClockStep => "on_clock_step",
        }
    }
}

pub(super) const REQUIRED_HOOKS: &[&str] = &["on_measurement", "on_traffic"];
pub(super) const OPTIONAL_HOOKS: &[&str] = &["validate", "init", "on_timer", "on_clock_step"];

pub(super) struct Measurement {
    /// The IP, or `ip:port` for IRTT, where one IP can serve several
    /// endpoints. With `protocol` it identifies the target.
    pub reflector: String,
    pub protocol: &'static str,
    /// `"active"` or `"candidate"`.
    pub role: &'static str,
    /// When the probe was sent; `t` is when it completed.
    pub sent: f64,
    pub t: f64,
    pub loss: bool,
    pub rtt_ms: Option<f64>,
    pub up_ms: Option<f64>,
    pub down_ms: Option<f64>,
    /// `"usable"`, `"reference_changed"` or the rejection reason; `None`
    /// without one-way times.
    pub one_way: Option<&'static str>,
}

pub(super) struct Traffic {
    pub t: f64,
    pub download_kbps: f64,
    pub upload_kbps: f64,
}

/// What a script can do, borrowed for one hook call.
pub(super) struct ScriptCtx<'a> {
    law: &'a LawContext,
}

impl ScriptCtx<'_> {
    pub async fn set_rate(&self, direction: &str, rate_kbps: f64) -> anyhow::Result<()> {
        self.law
            .set_rate(parse_direction(direction)?, rate_kbps)
            .await
    }

    pub fn report_delay(
        &self,
        direction: &str,
        delay_ms: f64,
        threshold_ms: Option<f64>,
    ) -> anyhow::Result<()> {
        self.law
            .report_delay(parse_direction(direction)?, delay_ms, threshold_ms)
    }

    pub fn base(&self, direction: &str) -> anyhow::Result<Option<f64>> {
        let direction = parse_direction(direction)?;
        Ok(self.law.shaper(direction).map(|s| s.base_kbps))
    }

    pub fn min(&self, direction: &str) -> anyhow::Result<Option<f64>> {
        let direction = parse_direction(direction)?;
        Ok(self.law.shaper(direction).map(|s| s.min_kbps))
    }

    /// `None` without a shaper for `direction` or without a configured maximum.
    pub fn max(&self, direction: &str) -> anyhow::Result<Option<f64>> {
        let direction = parse_direction(direction)?;
        Ok(self.law.shaper(direction).and_then(|s| s.max_kbps))
    }

    /// The largest packet on the wire, MTU plus CAKE overhead and framing.
    /// `None` without a shaper for `direction` or where it can't be read.
    pub fn wire_packet_bytes(&self, direction: &str) -> anyhow::Result<Option<u32>> {
        let direction = parse_direction(direction)?;
        Ok(self.law.shaper(direction).and_then(|s| s.wire_packet_bytes))
    }

    pub fn num_reflectors(&self) -> usize {
        self.law.num_reflectors()
    }

    pub fn log(&self, level: &str, message: &str) -> anyhow::Result<()> {
        let level = match level {
            "error" => log::Level::Error,
            "warn" => log::Level::Warn,
            "info" => log::Level::Info,
            "debug" => log::Level::Debug,
            "trace" => log::Level::Trace,
            other => anyhow::bail!("unknown log level {other:?}"),
        };
        log::log!(level, "{message}");
        Ok(())
    }

    pub fn store_read(&self, name: &str) -> anyhow::Result<Option<String>> {
        self.law.store().read_blocking(name)
    }

    pub fn store_write(&self, name: &str, contents: &str) -> anyhow::Result<()> {
        self.law.store().write_blocking(name, contents)
    }

    pub fn event(&self, name: &str, reason: &str) {
        self.law.metrics.send(Metric::event(name, reason, None));
    }

    /// A `unravel_law` line for `series`.
    pub fn metric(&self, series: &str, fields: Vec<(String, f64)>, tags: Vec<(String, String)>) {
        let metric = tags
            .into_iter()
            .fold(Metric::law(series), |m, (k, v)| m.tag(k, v));
        let metric = fields.into_iter().fold(metric, |m, (k, v)| m.field(k, v));
        self.law.metrics.send(metric);
    }

    /// The reflectors currently probed as active, as `(reflector, protocol)`
    /// in the same form measurements carry.
    pub fn active_reflectors(&self) -> Vec<(String, &'static str)> {
        self.law
            .applied
            .borrow()
            .active_targets()
            .iter()
            .map(|target| (target.name(), target.protocol_name()))
            .collect()
    }
}

fn parse_direction(direction: &str) -> anyhow::Result<Direction> {
    match direction {
        "download" => Ok(Direction::Download),
        "upload" => Ok(Direction::Upload),
        other => anyhow::bail!("unknown direction {other:?}; expected \"download\" or \"upload\""),
    }
}

pub(super) struct ScriptLaw {
    name: String,
    backend: Box<dyn Backend>,
    cadence: ScriptCadence,
    config: serde_json::Value,
}

impl ScriptLaw {
    /// `config` is the `law.script` table: `path` plus the script's own config.
    pub fn new(mut table: serde_json::Map<String, serde_json::Value>) -> anyhow::Result<Self> {
        let path = match table.remove("path") {
            Some(serde_json::Value::String(path)) => PathBuf::from(path),
            Some(_) => anyhow::bail!("law.script.path must be a string"),
            None => anyhow::bail!("law.script.path is required"),
        };

        let stem = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .filter(|stem| {
                !stem.is_empty()
                    && !stem.ends_with('.')
                    && stem.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
                    })
            })
            .with_context(|| format!("Invalid script filename stem in {path:?}"))?;
        let backend = load(&path).with_context(|| format!("Loading {}", path.display()))?;
        let cadence = backend
            .cadence()
            .with_context(|| format!("Reading the cadence of {}", path.display()))?;
        // The timer's first deadline is now + timer, which panics if it
        // doesn't fit in an Instant. App checks probe and traffic the same way.
        if let Some(timer) = cadence.timer {
            anyhow::ensure!(
                Instant::now().checked_add(timer).is_some(),
                "cadence.timer is too large: {timer:?}"
            );
        }
        let config = backend
            .config()
            .with_context(|| format!("Reading the config of {}", path.display()))?
            .apply(table)?;
        // Rules between options. This runs for --check-config too, unlike init.
        let problems = backend
            .validate(&config)
            .context("Script hook validate failed")?;
        anyhow::ensure!(
            problems.is_empty(),
            "script config validation failed:\n  law.script: {}",
            problems.join("\n  law.script: ")
        );

        Ok(Self {
            name: format!("script-{stem}"),
            backend,
            cadence,
            config,
        })
    }

    /// The options a script declares, without configuring or starting it.
    pub fn inspect(path: &Path) -> anyhow::Result<ScriptConfig> {
        let backend = load(path).with_context(|| format!("Loading {}", path.display()))?;
        backend
            .config()
            .with_context(|| format!("Reading the config of {}", path.display()))
    }

    fn call(&mut self, ctx: &LawContext, event: Event) -> anyhow::Result<()> {
        let hook = event.hook();
        self.backend
            .call(&event, &ScriptCtx { law: ctx })
            .with_context(|| format!("Script hook {hook} failed"))
    }
}

/// A script language, picked by the file extension.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Language {
    Lua,
}

impl Language {
    fn from_path(path: &Path) -> anyhow::Result<Self> {
        match path.extension().and_then(|ext| ext.to_str()) {
            Some("lua") => Ok(Language::Lua),
            _ => anyhow::bail!("unknown script language; supported: .lua"),
        }
    }
}

fn load(path: &Path) -> anyhow::Result<Box<dyn Backend>> {
    match Language::from_path(path)? {
        Language::Lua => Ok(Box::new(lua::LuaBackend::load(path)?)),
    }
}

#[async_trait::async_trait]
impl Law for ScriptLaw {
    fn name(&self) -> &str {
        &self.name
    }

    fn cadence(&self) -> Cadence {
        self.cadence.cadence
    }

    async fn start(
        mut self: Box<Self>,
        ctx: LawContext,
        measurements: broadcast::Receiver<MeasurementEvent>,
        supervisor: ActorCell,
    ) -> anyhow::Result<ActorCell> {
        let started = Instant::now();
        let config = std::mem::take(&mut self.config);
        self.call(&ctx, Event::Init(config))?;

        let timer = self.cadence.timer.map(|period| {
            let mut timer = time::interval_at(time::Instant::now() + period, period);
            timer.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
            timer
        });
        let state = ScriptState {
            law: *self,
            ctx,
            started,
            pending: Some((timer, measurements)),
            inputs: None,
        };
        let law = actors::spawn_linked(ScriptActor, state, supervisor).await?;
        Ok(law.get_cell())
    }
}

/// Clock steps and traffic samples are read from their watches before every
/// hook, so the script sees them in order with the events around them.
struct ScriptActor;

struct ScriptState {
    law: ScriptLaw,
    ctx: LawContext,
    started: Instant,
    /// The inputs, until `post_start` feeds them in.
    pending: Option<(
        Option<time::Interval>,
        broadcast::Receiver<MeasurementEvent>,
    )>,
    inputs: Option<JoinHandle<()>>,
}

enum ScriptMsg {
    ClockStepped,
    TrafficSampled,
    Timer,
    Measurement(MeasurementEvent),
    Lagged(u64),
    Closed(&'static str),
}

impl Actor for ScriptActor {
    type Msg = ScriptMsg;
    type State = ScriptState;
    type Arguments = ScriptState;

    async fn pre_start(
        &self,
        _: ActorRef<ScriptMsg>,
        state: ScriptState,
    ) -> Result<ScriptState, ActorProcessingErr> {
        Ok(state)
    }

    async fn post_start(
        &self,
        myself: ActorRef<ScriptMsg>,
        state: &mut ScriptState,
    ) -> Result<(), ActorProcessingErr> {
        let (mut timer, mut measurements) = state.pending.take().ok_or(ChannelClosed)?;
        let mut clock = state.ctx.clock_steps.clone();
        let mut traffic = state.ctx.traffic.clone();
        state.inputs = Some(tokio::spawn(async move {
            loop {
                let message = tokio::select! {
                    biased;
                    changed = clock.changed() => match changed {
                        Ok(()) => ScriptMsg::ClockStepped,
                        Err(_) => ScriptMsg::Closed("Clock-step channel closed"),
                    },
                    changed = traffic.changed() => match changed {
                        Ok(()) => ScriptMsg::TrafficSampled,
                        Err(_) => ScriptMsg::Closed("Traffic channel closed"),
                    },
                    _ = tick(&mut timer) => ScriptMsg::Timer,
                    event = measurements.recv() => match event {
                        Ok(event) => ScriptMsg::Measurement(event),
                        Err(RecvError::Lagged(count)) => ScriptMsg::Lagged(count),
                        Err(RecvError::Closed) => ScriptMsg::Closed("Measurement channel closed"),
                    },
                };
                let closed = matches!(message, ScriptMsg::Closed(_));
                if myself.cast(message).is_err() || closed {
                    return;
                }
            }
        }));
        Ok(())
    }

    async fn post_stop(
        &self,
        _: ActorRef<ScriptMsg>,
        state: &mut ScriptState,
    ) -> Result<(), ActorProcessingErr> {
        state.inputs.as_ref().map(JoinHandle::abort);
        Ok(())
    }

    async fn handle(
        &self,
        _: ActorRef<ScriptMsg>,
        message: ScriptMsg,
        state: &mut ScriptState,
    ) -> Result<(), ActorProcessingErr> {
        state.catch_up()?;
        match message {
            ScriptMsg::ClockStepped | ScriptMsg::TrafficSampled => {}
            ScriptMsg::Timer => {
                let now = state.since_start(Instant::now());
                state.law.call(&state.ctx, Event::Timer(now))?;
            }
            ScriptMsg::Measurement(event) => {
                let sample = measurement(
                    &event,
                    &state.ctx,
                    state.since_start(event.started_at),
                    state.since_start(event.completed_at),
                );
                state.law.call(&state.ctx, Event::Measurement(sample))?;
            }
            ScriptMsg::Lagged(count) => {
                warn!("Control law missed {count} measurement events");
                state
                    .ctx
                    .metrics
                    .send(Metric::event("measurement_lag", "control_law", None));
            }
            ScriptMsg::Closed(channel) => Err(ChannelClosed).context(channel)?,
        }
        Ok(())
    }
}

impl ScriptState {
    fn since_start(&self, at: Instant) -> f64 {
        match at.checked_duration_since(self.started) {
            Some(duration) => duration.as_secs_f64(),
            None => -self.started.duration_since(at).as_secs_f64(),
        }
    }

    fn catch_up(&mut self) -> anyhow::Result<()> {
        let clock = &mut self.ctx.clock_steps;
        if clock.has_changed().context("Clock-step channel closed")?
            && clock.borrow_and_update().is_some()
        {
            self.law.call(&self.ctx, Event::ClockStep)?;
        }
        let traffic = &mut self.ctx.traffic;
        if !traffic.has_changed().context("Traffic channel closed")? {
            return Ok(());
        }
        let sample = *traffic.borrow_and_update();
        if let Some(sample) = sample {
            let traffic = Traffic {
                t: self.since_start(sample.sampled_at),
                download_kbps: sample.rx_kbps,
                upload_kbps: sample.tx_kbps,
            };
            self.law.call(&self.ctx, Event::Traffic(traffic))?;
        }
        Ok(())
    }
}

/// Waits for the next timer tick, or forever without a timer.
async fn tick(timer: &mut Option<time::Interval>) {
    match timer {
        Some(timer) => {
            timer.tick().await;
        }
        None => std::future::pending().await,
    }
}

fn measurement(event: &MeasurementEvent, ctx: &LawContext, sent: f64, t: f64) -> Measurement {
    let role = if ctx.applied.borrow().is_active(&event.target) {
        "active"
    } else {
        "candidate"
    };
    let one_way = match event.outcome {
        MeasurementOutcome::Reply { one_way, .. } => one_way,
        MeasurementOutcome::Loss => None,
    };
    Measurement {
        reflector: event.target.name(),
        protocol: event.target.protocol_name(),
        role,
        sent,
        t,
        loss: matches!(event.outcome, MeasurementOutcome::Loss),
        rtt_ms: event.rtt_ms(),
        up_ms: one_way.map(|o| o.uplink.as_secs_f64() * 1000.0),
        down_ms: one_way.map(|o| o.downlink.as_secs_f64() * 1000.0),
        one_way: one_way.map(|o| match o.status {
            OneWayStatus::Usable => "usable",
            OneWayStatus::ReferenceChanged => "reference_changed",
            OneWayStatus::Unusable(rejection) => rejection.reason(),
        }),
    }
}
