// SPDX-FileCopyrightText: 2026-Present Nils Andreas Svee mailto:contact@lochnair.net (github @Lochnair)
//
// SPDX-License-Identifier: MPL-2.0

//! Best-effort CSV diagnostics, independent of the metrics exporter.
use std::{
    path::Path,
    time::{Duration, Instant, SystemTime},
};

use anyhow::Context as _;
use tokio::{fs::File, io::AsyncWriteExt};

use kameo::{
    Actor,
    actor::{ActorRef, PreparedActor, Spawn, WeakActorRef},
    error::{ActorStopReason, Infallible},
    mailbox,
    message::{Context, Message},
};

use crate::time::{ClockSample, Realtime};

const QUEUE_CAPACITY: usize = 64;
const STATS_FILE: &str = "stats.csv";
const HISTORY_FILE: &str = "speedhist.csv";
const HISTORY_INTERVAL: Duration = Duration::from_secs(300);
const STATS_HEADER: &str = "times,timens,rxload,txload,deltadelaydown,deltadelayup,dlrate,uprate\n";
const HISTORY_HEADER: &str = "time,counter,upspeed,downspeed\n";

#[derive(Debug)]
pub(crate) struct DirectionStatistics {
    pub load: f64,
    pub delta_ms: f64,
    pub rate_kbps: f64,
}

#[derive(Debug)]
pub(crate) struct SpeedHistory {
    pub download: Option<Vec<f64>>,
    pub upload: Option<Vec<f64>>,
}

#[derive(Debug)]
pub(crate) struct DiagnosticRecord {
    pub time: SystemTime,
    pub download: Option<DirectionStatistics>,
    pub upload: Option<DirectionStatistics>,
    pub history: Option<SpeedHistory>,
}

pub(crate) struct DiagnosticsSender {
    tx: ActorRef<CsvWriter>,
    last_history: Instant,
}

impl DiagnosticsSender {
    pub fn publish(&mut self, now: Instant, record: impl FnOnce(bool) -> DiagnosticRecord) {
        // Only build the record if there's room for it. This is the only
        // sender, so the room can't be taken in between.
        if self.tx.mailbox_sender().capacity() == Some(0) {
            return;
        }
        let history_due = now.duration_since(self.last_history) >= HISTORY_INTERVAL;
        if self.tx.tell(record(history_due)).try_send().is_ok() && history_due {
            self.last_history = now;
        }
    }
}

/// The sender and the not yet started [`CsvWriter`]. Creating them touches
/// no files, so the writer can be addressed before the outputs are opened.
pub(crate) fn channel() -> (DiagnosticsSender, PreparedActor<CsvWriter>) {
    let writer = CsvWriter::prepare_with_mailbox(mailbox::bounded(QUEUE_CAPACITY));
    (
        DiagnosticsSender {
            tx: writer.actor_ref().clone(),
            last_history: Instant::now(),
        },
        writer,
    )
}

/// Whether a [`DiagnosticsSender`] for `writer` still exists.
pub(crate) fn has_sender(writer: &PreparedActor<CsvWriter>) -> bool {
    // The prepared writer holds one reference itself.
    writer.actor_ref().strong_count() > 1
}

/// Writes records until every [`DiagnosticsSender`] is gone.
pub(crate) struct CsvWriter {
    history: File,
    stats: File,
    last_stats_warning: Option<Instant>,
}

impl CsvWriter {
    /// Creates both CSV files in the instance folder, replacing those of the
    /// previous run.
    pub async fn open(folder: &Path) -> anyhow::Result<Self> {
        let history = create(&folder.join(HISTORY_FILE), HISTORY_HEADER).await?;
        let stats = create(&folder.join(STATS_FILE), STATS_HEADER).await?;
        Ok(Self {
            history,
            stats,
            last_stats_warning: None,
        })
    }
}

impl Actor for CsvWriter {
    type Args = Self;
    type Error = Infallible;

    async fn on_start(writer: Self, _: ActorRef<Self>) -> Result<Self, Infallible> {
        Ok(writer)
    }

    async fn on_stop(
        &mut self,
        _: WeakActorRef<Self>,
        _: ActorStopReason,
    ) -> Result<(), Infallible> {
        if let Err(error) = self.stats.flush().await {
            log::warn!("Failed to flush CSV statistics: {error}");
        }
        if let Err(error) = self.history.flush().await {
            log::warn!("Failed to flush CSV speed history: {error}");
        }
        Ok(())
    }
}

impl Message<DiagnosticRecord> for CsvWriter {
    type Reply = ();

    async fn handle(&mut self, record: DiagnosticRecord, _: &mut Context<Self, ()>) {
        // A successful write must not reset the throttle for intermittent failures.
        if let Err(error) = self
            .stats
            .write_all(format_statistics(&record).as_bytes())
            .await
            && self
                .last_stats_warning
                .is_none_or(|last| last.elapsed() >= Duration::from_secs(60))
        {
            log::warn!("Failed to write CSV statistics: {error}");
            self.last_stats_warning = Some(Instant::now());
        }
        if let Some(snapshot) = &record.history
            && let Err(error) = self
                .history
                .write_all(format_history(record.time, snapshot).as_bytes())
                .await
        {
            log::warn!("Failed to write CSV speed history: {error}");
        }
    }
}

async fn create(path: &Path, header: &str) -> anyhow::Result<File> {
    let mut file = File::create(path)
        .await
        .with_context(|| format!("Creating CSV diagnostics {}", path.display()))?;
    file.write_all(header.as_bytes()).await?;
    file.flush().await?;
    Ok(file)
}

fn format_statistics(record: &DiagnosticRecord) -> String {
    let time = ClockSample::<Realtime>::from(record.time);
    let down = record.download.as_ref();
    let up = record.upload.as_ref();
    format!(
        "{},{},{},{},{},{},{},{}\n",
        time.secs(),
        time.nsecs(),
        down.map_or(f64::NAN, |s| s.load),
        up.map_or(f64::NAN, |s| s.load),
        down.map_or(f64::NAN, |s| s.delta_ms),
        up.map_or(f64::NAN, |s| s.delta_ms),
        down.map_or_else(|| "NaN".to_owned(), |s| (s.rate_kbps as u64).to_string()),
        up.map_or_else(|| "NaN".to_owned(), |s| (s.rate_kbps as u64).to_string()),
    )
}

fn format_history(time: SystemTime, history: &SpeedHistory) -> String {
    use std::fmt::Write;
    let time = ClockSample::<Realtime>::from(time).as_secs_f64();
    let down = history.download.as_deref().unwrap_or_default();
    let up = history.upload.as_deref().unwrap_or_default();
    let mut rows = String::new();
    for i in 0..down.len().max(up.len()) {
        writeln!(
            rows,
            "{},{},{},{}",
            time,
            i,
            up.get(i).copied().unwrap_or(f64::NAN),
            down.get(i).copied().unwrap_or(f64::NAN)
        )
        .expect("writing to String");
    }
    rows
}
