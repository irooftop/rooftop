//! Imports as background jobs. An import of a big export takes a while, so the
//! upload request only hands the files over: a [`Job`] then parses, dedupes,
//! hashes and places them while the UI polls its [`Snapshot`].
//!
//! The pipeline ([`run`]) is shared with the `--import` command line option.
//! It never makes a network request: describing media is a separate, explicit action.

use super::{Placement, Progress, Report, Stage, Staged};
use crate::state::AppState;
use crate::store::{ExportRecord, Paths};
use crate::util::{random_id, record_id};
use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// Where a job is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// Waiting for the import before it (imports run one at a time).
    Queued,
    Running,
    Done,
    Failed,
}

/// What `GET /api/imports/{id}` returns.
#[derive(Debug, Clone, Serialize)]
pub struct Snapshot {
    pub id: String,
    pub state: State,
    pub stage: Stage,
    pub done: usize,
    pub total: usize,
    /// Messages found so far.
    pub messages: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Set when done: false when the export was imported before.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created: Option<bool>,
    /// Set when done: summary of the (existing or new) export.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub export: Option<Value>,
}

pub struct Job {
    state: Mutex<Snapshot>,
}

impl Job {
    fn new() -> Self {
        let state = Snapshot {
            id: record_id(),
            state: State::Queued,
            stage: Stage::Reading,
            done: 0,
            total: 0,
            messages: 0,
            error: None,
            created: None,
            export: None,
        };
        Self { state: Mutex::new(state) }
    }

    fn with<R>(&self, f: impl FnOnce(&mut Snapshot) -> R) -> R {
        f(&mut self.state.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub fn id(&self) -> String {
        self.with(|s| s.id.clone())
    }

    pub fn snapshot(&self) -> Snapshot {
        self.with(|s| s.clone())
    }

    fn reporter(self: &Arc<Self>) -> Reporter {
        let job = self.clone();
        Arc::new(move |p| job.report(p))
    }

    /// Records progress from the pipeline.
    pub fn report(&self, p: Progress) {
        self.with(|s| {
            s.state = State::Running;
            s.stage = p.stage;
            (s.done, s.total) = (p.done, p.total);
            if p.stage == Stage::Parsing {
                s.messages = p.messages;
            }
        });
    }

    fn finish(&self, result: Result<(Arc<ExportRecord>, bool)>) {
        self.with(|s| match result {
            Ok((rec, created)) => {
                s.state = State::Done;
                s.created = Some(created);
                s.export = Some(rec.summary());
            }
            Err(e) => {
                s.state = State::Failed;
                s.error = Some(format!("{e:#}"));
            }
        });
    }
}

/// Largest total size an archive may unpack to.
const UNZIP_LIMIT: u64 = 64 * 1024 * 1024 * 1024;

/// Finished jobs kept for late pollers.
const KEEP_FINISHED: usize = 16;

/// The jobs of this process, newest last.
#[derive(Default)]
pub struct Jobs {
    list: Mutex<Vec<Arc<Job>>>,
    /// Held by the running import (they are disk heavy).
    running: tokio::sync::Mutex<()>,
}

impl Jobs {
    pub fn create(&self) -> Arc<Job> {
        let job = Arc::new(Job::new());
        let mut list = self.list.lock().unwrap_or_else(|e| e.into_inner());
        list.push(job.clone());
        let finished = |j: &Arc<Job>| matches!(j.snapshot().state, State::Done | State::Failed);
        while list.iter().filter(|j| finished(j)).count() > KEEP_FINISHED {
            let oldest = list.iter().position(finished).expect("a finished job exists");
            list.remove(oldest);
        }
        job
    }

    pub fn get(&self, id: &str) -> Option<Snapshot> {
        let list = self.list.lock().unwrap_or_else(|e| e.into_inner());
        list.iter().map(|j| j.snapshot()).find(|s| s.id == id)
    }

    pub fn all(&self) -> Vec<Snapshot> {
        self.list.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|j| j.snapshot()).collect()
    }
}

/// Receives progress from blocking worker threads.
pub type Reporter = Arc<dyn Fn(Progress) + Send + Sync>;

/// A reporter that logs the start of every stage and then every quarter of it.
pub fn log_progress() -> Reporter {
    let last = AtomicUsize::new(usize::MAX);
    Arc::new(move |p: Progress| {
        let quarter = (p.done * 4).checked_div(p.total).unwrap_or(0);
        let key = (p.stage as usize) * 8 + quarter;
        if last.swap(key, Ordering::Relaxed) != key {
            tracing::info!("import: {:?} {}/{} ({} messages)", p.stage, p.done, p.total, p.messages);
        }
    })
}

/// Imports an export the caller owns (it is copied, never moved), without reporting progress.
pub async fn run_copy(st: &AppState, src: PathBuf) -> Result<(Arc<ExportRecord>, bool)> {
    run(st, src, Placement::Copy, Arc::new(|_| {})).await
}

/// Imports the export found in `src` into the data store, unless an export with
/// the same content exists. Returns the record and whether it is new.
///
/// With [`Placement::Move`] the media files are taken out of `src`.
pub async fn run(st: &AppState, src: PathBuf, how: Placement, report: Reporter) -> Result<(Arc<ExportRecord>, bool)> {
    let _one_at_a_time = st.imports.running.lock().await;
    report(Progress { stage: Stage::Reading, done: 0, total: 0, messages: 0 });
    let r = report.clone();
    let (staged, fingerprint) = tokio::task::spawn_blocking(move || -> Result<_> {
        let staged = super::parse(&src, &*r)?;
        let fingerprint = super::fingerprint(&staged.export);
        Ok((staged, fingerprint))
    })
    .await??;
    let messages = staged.export.messages.len();
    anyhow::ensure!(messages > 0, "the export contains no messages");
    report(Progress { stage: Stage::Parsing, done: 1, total: 1, messages });
    if let Some(existing) = st.db.read().await.exports.values().find(|r| r.fingerprint == fingerprint).cloned() {
        return Ok((existing, false));
    }
    let (paths, r) = (st.paths.clone(), report.clone());
    let rec = tokio::task::spawn_blocking(move || store_export(&paths, fingerprint, staged, how, &*r)).await??;
    let rec = Arc::new(rec);
    st.db.write().await.exports.insert(rec.id.clone(), rec.clone());
    tracing::info!(title = %rec.export.title, messages, "imported export");
    Ok((rec, true))
}

/// Builds the library, places the media and saves the export, removing what it
/// wrote when a step fails.
fn store_export(paths: &Paths, fingerprint: String, mut staged: Staged, how: Placement, report: Report) -> Result<ExportRecord> {
    let mut rec = ExportRecord::new(fingerprint, Default::default());
    let dir = paths.export_dir(&rec.id);
    let result = (|| {
        let rels = staged.link_media(report)?;
        let dest = paths.export_files(&rec.id);
        std::fs::create_dir_all(&dest).with_context(|| format!("creating {}", dest.display()))?;
        super::place_media(&staged.root, &dest, &rels, how, report)?;
        report(Progress { stage: Stage::Saving, done: 0, total: 1, messages: 0 });
        rec.export = staged.export;
        paths.save_export(&rec)?;
        Ok(rec)
    })();
    if result.is_err() {
        let _ = std::fs::remove_dir_all(dir);
    }
    result
}

/// What to import for paths the user picked or dropped in the desktop app: an export
/// folder, a `.zip` or a WhatsApp `.txt` as it is; a file inside an export (`messages.html`),
/// or several files next to each other, stand for the folder they're in when that folder is
/// an export.
pub fn resolve_local(paths: &[PathBuf]) -> Result<PathBuf> {
    let paths: Vec<&PathBuf> = paths.iter().filter(|p| !p.as_os_str().is_empty()).collect();
    anyhow::ensure!(!paths.is_empty(), "no file or folder given");
    for p in &paths {
        anyhow::ensure!(p.is_absolute(), "not an absolute path: {}", p.display());
        anyhow::ensure!(p.exists(), "“{}” doesn't exist (moved or renamed?)", p.display());
    }
    let is_root = |d: &Path| super::find_export_root(d).is_some_and(|r| r == d);
    let ext = |p: &Path, x: &str| p.extension().is_some_and(|e| e.eq_ignore_ascii_case(x));
    if let [p] = paths[..]
        && (p.is_dir() || ext(p, "zip") || (ext(p, "txt") && super::detect_export(p).is_some()))
    {
        return Ok(p.clone());
    }
    let parent = paths[0].parent().filter(|d| paths.iter().all(|p| p.parent() == Some(d)));
    match parent {
        Some(d) if is_root(d) => Ok(d.to_path_buf()),
        _ if paths.len() > 1 => anyhow::bail!("drop one export at a time: its folder, .zip or WhatsApp .txt"),
        _ => anyhow::bail!("“{}” isn't a chat export: choose its folder, .zip or WhatsApp .txt", paths[0].display()),
    }
}

/// Starts the import of an export on this computer (see [`resolve_local`]) and returns the
/// job's id. The source is copied and stays as it is; a `.zip` is unpacked into `tmp/` first.
pub fn start_local(st: &Arc<AppState>, src: PathBuf) -> String {
    let work = st.paths.tmp().join(random_id(16));
    start(st, work.clone(), |st, job| async move {
        if is_zip(&src) {
            let out = work.join("unzipped");
            unpack(&job, src, out.clone()).await?;
            return run(&st, out, Placement::Move, job.reporter()).await;
        }
        run(&st, src, Placement::Copy, job.reporter()).await
    })
}

/// Starts the import of the upload directory `upload` (its `files/`, unpacked when they are a
/// zip), which the job removes. Returns the job's id.
pub fn start_upload(st: &Arc<AppState>, upload: PathBuf) -> String {
    start(st, upload.clone(), |st, job| async move {
        let files = upload.join("files");
        let probe = files.clone();
        let zip = tokio::task::spawn_blocking(move || match super::find_export_root(&probe) {
            Some(_) => None,
            None => find_zip(&probe, 3),
        })
        .await?;
        let src = match zip {
            Some(zip) => {
                let out = upload.join("unzipped");
                unpack(&job, zip, out.clone()).await?;
                out
            }
            None => files,
        };
        run(&st, src, Placement::Move, job.reporter()).await
    })
}

/// Runs `import` as a background job and removes its `work` directory at the end.
fn start<F>(st: &Arc<AppState>, work: PathBuf, import: impl FnOnce(Arc<AppState>, Arc<Job>) -> F) -> String
where
    F: Future<Output = Result<(Arc<ExportRecord>, bool)>> + Send + 'static,
{
    let job = st.imports.create();
    let id = job.id();
    let running = import(st.clone(), job.clone());
    tokio::spawn(async move {
        let result = running.await;
        // Nothing is left to remove when the import moved everything out.
        let _ = tokio::fs::remove_dir_all(work).await;
        if let Err(e) = &result {
            tracing::warn!("import failed: {e:#}");
        }
        job.finish(result);
    });
    id
}

async fn unpack(job: &Arc<Job>, zip: PathBuf, out: PathBuf) -> Result<()> {
    let report = job.reporter();
    tokio::task::spawn_blocking(move || unzip(&zip, &out, UNZIP_LIMIT, &*report)).await?
}

fn is_zip(path: &Path) -> bool {
    path.is_file() && path.extension().is_some_and(|x| x.eq_ignore_ascii_case("zip"))
}

/// The first `.zip` file under `dir`, at most `depth` directories down.
fn find_zip(dir: &Path, depth: u32) -> Option<PathBuf> {
    let mut subdirs = Vec::new();
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let p = e.path();
        if p.is_dir() {
            subdirs.push(p);
        } else if is_zip(&p) {
            return Some(p);
        }
    }
    (depth > 0).then(|| subdirs.iter().find_map(|d| find_zip(d, depth - 1))).flatten()
}

/// Extracts `zip` into `out`, refusing archives that unpack to more than `limit` bytes.
fn unzip(zip: &Path, out: &Path, limit: u64, report: &dyn Fn(Progress)) -> Result<()> {
    let f = std::fs::File::open(zip)?;
    let mut archive = zip::ZipArchive::new(f).context("not a valid zip archive")?;
    let total = archive.len();
    let mut written = 0u64;
    for i in 0..total {
        let mut entry = archive.by_index(i)?;
        let Some(rel) = entry.enclosed_name() else { continue };
        let dest = out.join(rel);
        if entry.is_dir() {
            std::fs::create_dir_all(&dest)?;
            continue;
        }
        if let Some(p) = dest.parent() {
            std::fs::create_dir_all(p)?;
        }
        // Count what comes out: the sizes in the archive's headers may be wrong.
        let mut bounded = std::io::Read::take(&mut entry, limit - written + 1);
        written += std::io::copy(&mut bounded, &mut std::fs::File::create(&dest)?)?;
        anyhow::ensure!(written <= limit, "zip archive is too large when extracted");
        if (i + 1) % 64 == 0 || i + 1 == total {
            report(Progress { stage: Stage::Unpacking, done: i + 1, total, messages: 0 });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn archives_stop_at_the_size_limit() {
        let dir = tempfile::tempdir().unwrap();
        let zip = dir.path().join("a.zip");
        let mut w = zip::ZipWriter::new(std::fs::File::create(&zip).unwrap());
        for name in ["one.txt", "two.txt"] {
            w.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
            w.write_all(&[b'x'; 100]).unwrap();
        }
        w.finish().unwrap();
        let quiet = |_: Progress| {};
        assert!(unzip(&zip, &dir.path().join("all"), 200, &quiet).is_ok());
        assert_eq!(std::fs::read(dir.path().join("all/two.txt")).unwrap().len(), 100);
        assert!(unzip(&zip, &dir.path().join("cut"), 199, &quiet).is_err());
    }
}
