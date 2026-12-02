// SPDX-FileCopyrightText: 2026-Present Nils Andreas Svee mailto:contact@lochnair.net (github @Lochnair)
//
// SPDX-License-Identifier: MPL-2.0

//! Best-effort CSV diagnostics, independent of the metrics exporter.
use std::{
    path::Path,
    sync::{Arc, OnceLock},
    time::{Duration, Instant, SystemTime},
};

use anyhow::Context;
use tokio::{fs::File, io::AsyncWriteExt};

use ractor::{Actor, ActorCell, ActorProcessingErr, ActorRef};

use crate::actors;

use crate::time::{ClockSample, Realtime};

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
    writer: Arc<OnceLock<ActorRef<DiagnosticRecord>>>,
    last_history: Instant,
}

impl DiagnosticsSender {
    pub fn publish(&mut self, now: Instant, record: impl FnOnce(bool) -> DiagnosticRecord) {
        let Some(writer) = self.writer.get() else {
            return;
        };
        let history_due = now.duration_since(self.last_history) >= HISTORY_INTERVAL;
        // ractor's mailbox is unbounded, so this only fails once the writer
        // has stopped.
        if writer.cast(record(history_due)).is_ok() && history_due {
            self.last_history = now;
        }
    }
}

/// Where the [`CsvWriter`]'s reference goes once it runs. A ractor actor has
/// no reference before it is spawned, and the law gets its sender while the
/// configuration is checked, before the outputs are opened.
pub(crate) struct WriterSlot(Arc<OnceLock<ActorRef<DiagnosticRecord>>>);

impl WriterSlot {
    /// Whether a [`DiagnosticsSender`] still exists.
    pub(crate) fn has_sender(&self) -> bool {
        Arc::strong_count(&self.0) > 1
    }

    /// Starts `writer`, linked to `supervisor`, and hands it to the senders.
    /// It runs until it is drained.
    pub(crate) async fn start(
        self,
        writer: CsvWriter,
        supervisor: ActorCell,
    ) -> anyhow::Result<ActorCell> {
        let writer = actors::spawn_linked(CsvActor, writer, supervisor).await?;
        let cell = writer.get_cell();
        // A slot is filled once, here.
        let _ = self.0.set(writer);
        Ok(cell)
    }
}

/// The sender, and the slot for the [`CsvWriter`] it sends to. Creating them
/// touches no files.
pub(crate) fn channel() -> (DiagnosticsSender, WriterSlot) {
    let writer = Arc::new(OnceLock::new());
    (
        DiagnosticsSender {
            writer: Arc::clone(&writer),
            last_history: Instant::now(),
        },
        WriterSlot(writer),
    )
}

/// The CSV files, written by [`CsvActor`].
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

/// Writes records until it is drained.
pub(crate) struct CsvActor;

impl Actor for CsvActor {
    type Msg = DiagnosticRecord;
    type State = CsvWriter;
    type Arguments = CsvWriter;

    async fn pre_start(
        &self,
        _: ActorRef<DiagnosticRecord>,
        writer: CsvWriter,
    ) -> Result<CsvWriter, ActorProcessingErr> {
        Ok(writer)
    }

    async fn post_stop(
        &self,
        _: ActorRef<DiagnosticRecord>,
        writer: &mut CsvWriter,
    ) -> Result<(), ActorProcessingErr> {
        writer.flush().await;
        Ok(())
    }

    async fn handle(
        &self,
        _: ActorRef<DiagnosticRecord>,
        record: DiagnosticRecord,
        writer: &mut CsvWriter,
    ) -> Result<(), ActorProcessingErr> {
        writer.write(record).await;
        Ok(())
    }
}

impl CsvWriter {
    async fn flush(&mut self) {
        if let Err(error) = self.stats.flush().await {
            log::warn!("Failed to flush CSV statistics: {error}");
        }
        if let Err(error) = self.history.flush().await {
            log::warn!("Failed to flush CSV speed history: {error}");
        }
    }

    async fn write(&mut self, record: DiagnosticRecord) {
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
