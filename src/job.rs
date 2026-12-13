use crate::file_util;
use crate::item::{execute_item_async, get_item, get_items};
use anyhow::{Result, bail};
use clap::ValueEnum;
use futures::stream::{self, Stream, StreamExt};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Semaphore;

/// Represents a single backup job with a unique id, source, target, and optional compression.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Job {
    /// Unique job id.
    pub id: u32,
    /// Source file or directory path.
    pub source: PathBuf,
    /// Target file or directory path.
    pub target: PathBuf,
    /// Optional compression format for this job.
    pub compression: Option<CompressFormat>,
    /// Optional compression level for this job.
    pub level: Option<Level>,
    /// Optional ignore list
    pub ignore: Option<Vec<String>>,
    /// Backup model
    pub model: Option<BackupModel>,
}

/// Supported compression formats for backup jobs.
#[derive(ValueEnum, Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum CompressFormat {
    Gzip,
    Zip,
    Sevenz,
    Zstd,
    Bzip2,
    Xz,
    Lz4,
    Tar,
}

/// Supported compression level for backup jobs
#[derive(ValueEnum, Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum Level {
    Fastest,
    Faster,
    Default,
    Better,
    Best,
}

#[derive(ValueEnum, Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub enum BackupModel {
    #[default]
    Full,
    Mirror,
}

impl Job {
    pub fn temp_job(
        source: PathBuf,
        target: PathBuf,
        compression: Option<CompressFormat>,
        level: Option<Level>,
        ignore: Option<Vec<String>>,
        model: Option<BackupModel>,
    ) -> Job {
        Job {
            id: 0,
            source,
            target,
            compression,
            level,
            ignore,
            model,
        }
    }
}

pub fn display_jobs(jobs: Vec<Job>) -> String {
    if jobs.is_empty() {
        return String::new();
    }
    let mut s = String::from('[');
    for job in jobs {
        let comp = match job.compression {
            Some(CompressFormat::Gzip) => "Gzip",
            Some(CompressFormat::Zip) => "Zip",
            Some(CompressFormat::Sevenz) => "Sevenz",
            Some(CompressFormat::Zstd) => "Zstd",
            Some(CompressFormat::Bzip2) => "Bzip2",
            Some(CompressFormat::Xz) => "Xz",
            Some(CompressFormat::Lz4) => "Lz4",
            Some(CompressFormat::Tar) => "Tar",
            None => "",
        };
        let level = match job.level {
            Some(Level::Fastest) => "Fastest",
            Some(Level::Faster) => "Faster",
            Some(Level::Default) => "Default",
            Some(Level::Better) => "Better",
            Some(Level::Best) => "Best",
            None => "",
        };
        let model = match job.model {
            Some(BackupModel::Full) => "Full",
            Some(BackupModel::Mirror) => "Mirror",
            None => "",
        };
        s.push_str(&format!(
            "{{\n    id: {},\n    source: \"{}\",\n    target: \"{}\"",
            job.id,
            job.source.display(),
            job.target.display()
        ));
        if !comp.is_empty() {
            s.push_str(&format!(",\n    compression: \"{comp}\""));
        }
        if !level.is_empty() {
            s.push_str(&format!(",\n    level: \"{level}\""));
        }
        if let Some(ignore) = &job.ignore {
            s.push_str(&format!(",\n    ignore: {ignore:?}"));
        }
        if !model.is_empty() {
            s.push_str(&format!(",\n    model: \"{model}\""));
        }
        s.push_str("\n},");
    }
    s.pop();
    s.push(']');
    s
}

/// Upper bound on concurrently executing items (copies and deletes) per
/// permit pool; process-wide when jobs share a pool via [`run_jobs`], so
/// huge trees and multi-job runs cannot exhaust file descriptors on
/// systems with low ulimits.
pub(crate) const COPY_CONCURRENCY: usize = 64;

/// Runs a backup job (single file or directory copy, with optional compression).
///
/// Copies are bounded by a fresh permit pool, i.e. by this job alone; callers
/// running several jobs concurrently should use [`run_jobs`], which shares a
/// single pool across jobs.
pub async fn run_job(job: &Job) -> Result<()> {
    run_job_with_permits(job, &Arc::new(Semaphore::new(COPY_CONCURRENCY))).await
}

/// Like [`run_job`], but concurrent callers share `permits`, bounding the
/// total number of items executing at once across the whole process.
async fn run_job_with_permits(job: &Job, permits: &Arc<Semaphore>) -> Result<()> {
    if let Some(ref format) = job.compression {
        let level = job.level.as_ref().unwrap_or(&Level::Default);
        let src = job.source.clone();
        let tgt = job.target.clone();
        let fmt = format.clone();
        let lvl = level.clone();
        let ignore = job.ignore.clone();
        tokio::task::spawn_blocking(move || {
            file_util::compression(&src, &tgt, &fmt, &lvl, ignore.as_deref())
        })
        .await??;
    } else if job.source.is_dir() {
        let target = &job.target;
        if target.exists() && target.is_file() {
            bail!(
                "The file {target:?} already exists and a directory with the same name cannot be created."
            );
        }
        let job = job.clone();
        let items = tokio::task::spawn_blocking(move || get_items(job)).await??;
        let stop = Arc::new(AtomicBool::new(false));
        let tasks = stream::iter(items.into_iter().map(|item| {
            let permits = permits.clone();
            let stop = stop.clone();
            async move {
                if stop.load(Ordering::Relaxed) {
                    return Ok(());
                }
                execute_item_async(item, permits).await
            }
        }))
        .buffer_unordered(COPY_CONCURRENCY);
        drain_items(tasks, &stop).await?;
    } else if let Some(item) = get_item(job.clone())? {
        execute_item_async(item, permits.clone()).await?;
    }
    Ok(())
}

/// Drains every item result, returning the first error once the stream is
/// exhausted.
///
/// The first error sets `stop` so items that have not started yet skip their
/// work, while items already in flight are still awaited. Returning early
/// instead would drop those in-flight futures and release their semaphore
/// permits while the copies they started in `spawn_blocking` keep running,
/// letting live copies exceed [`COPY_CONCURRENCY`].
async fn drain_items<S>(mut tasks: S, stop: &AtomicBool) -> Result<()>
where
    S: Stream<Item = Result<()>> + Unpin,
{
    let mut first_err: Option<anyhow::Error> = None;
    while let Some(res) = tasks.next().await {
        if let Err(e) = res {
            stop.store(true, Ordering::Relaxed);
            first_err.get_or_insert(e);
        }
    }
    match first_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Runs multiple backup jobs concurrently.
///
/// Each job runs in its own task; individual failures are reported to stderr
/// and never stop the remaining jobs. Returns Err if any job failed so the
/// process can exit non-zero. All jobs share one copy-permit pool, so their
/// combined concurrency stays within [`COPY_CONCURRENCY`] while the returned
/// future is driven to completion; dropping it aborts the job tasks, and
/// copies already handed to the blocking pool cannot be cancelled. A failed
/// job still awaits the copies already in flight before its error is
/// returned.
pub async fn run_jobs(jobs: Vec<Job>) -> Result<()> {
    let mut failed_ids: Vec<u32> = vec![];
    let mut aborted_tasks = 0usize;
    let permits = Arc::new(Semaphore::new(COPY_CONCURRENCY));
    {
        let mut set = tokio::task::JoinSet::new();
        for job in jobs {
            let permits = permits.clone();
            set.spawn(async move {
                let id = job.id;
                match run_job_with_permits(&job, &permits).await {
                    Ok(()) => None,
                    Err(e) => {
                        eprintln!("Failed to run job with id {id}: {e}\n");
                        Some(id)
                    }
                }
            });
        }
        while let Some(res) = set.join_next().await {
            match res {
                Ok(Some(id)) => failed_ids.push(id),
                Ok(None) => {}
                Err(e) => {
                    eprintln!("Failed to run job: {e}\n");
                    aborted_tasks += 1;
                }
            }
        }
    }

    if failed_ids.is_empty() && aborted_tasks == 0 {
        return Ok(());
    }
    let total = failed_ids.len() + aborted_tasks;
    if failed_ids.is_empty() {
        bail!("{total} job task(s) failed to run");
    }
    let ids = failed_ids
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    bail!("{total} job(s) failed to run (id: {ids})");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use tempfile::TempDir;

    // The serialization guard intentionally spans the awaits: parallel unit
    // tests must not touch the copy path while this one measures concurrency.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn run_jobs_bounds_concurrent_copies_process_wide() {
        let _serial = file_util::test_hooks::copy_test_lock();
        file_util::test_hooks::reset_copy_tracking();

        // Several directory jobs run at once, each with more files than the
        // per-job bound, so without a process-wide bound their concurrent
        // copies add up past COPY_CONCURRENCY.
        let temp = TempDir::new().unwrap();
        let mut jobs = vec![];
        for j in 0..3 {
            let src = temp.path().join(format!("src{j}"));
            fs::create_dir_all(&src).unwrap();
            for i in 0..80 {
                fs::write(src.join(format!("f{i:03}.txt")), vec![0u8; 128 * 1024]).unwrap();
            }
            jobs.push(Job::temp_job(
                src,
                temp.path().join(format!("dst{j}")),
                None,
                None,
                None,
                None,
            ));
        }

        run_jobs(jobs).await.unwrap();

        let max = file_util::test_hooks::max_concurrent_copies();
        assert!(
            max <= COPY_CONCURRENCY,
            "copies peaked at {max} in flight, above the process-wide bound of {COPY_CONCURRENCY}"
        );
        // Guard against the measurement rotting into a vacuous pass.
        assert!(
            max > 1,
            "expected real copy concurrency, measured {max} — instrumentation broken?"
        );
    }

    #[tokio::test]
    async fn drain_items_keeps_in_flight_items_and_stops_new_work() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let stop = Arc::new(AtomicBool::new(false));
        let polled = Arc::new(AtomicUsize::new(0));
        let skipped = Arc::new(AtomicUsize::new(0));
        let tasks = stream::iter(0..100usize)
            .map(|i| {
                let stop = stop.clone();
                let polled = polled.clone();
                let skipped = skipped.clone();
                async move {
                    polled.fetch_add(1, Ordering::SeqCst);
                    if stop.load(Ordering::SeqCst) {
                        skipped.fetch_add(1, Ordering::SeqCst);
                        return Ok(());
                    }
                    if i == 7 {
                        return Err(anyhow::anyhow!("first failure"));
                    }
                    Ok(())
                }
            })
            .buffer_unordered(8);

        let err = drain_items(tasks, &stop).await.unwrap_err();
        assert!(err.to_string().contains("first failure"));
        assert_eq!(
            polled.load(Ordering::SeqCst),
            100,
            "in-flight items must not be dropped when an item fails"
        );
        assert!(
            skipped.load(Ordering::SeqCst) > 0,
            "items starting after the first error must skip their work"
        );
    }

    // The source root's destination is a regular file, so the root item fails
    // on its first poll (its destination directory cannot be created); every
    // child item must then be skipped rather than entering the copy path.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn run_job_stops_starting_items_after_the_first_error() {
        let _serial = file_util::test_hooks::copy_test_lock();
        file_util::test_hooks::reset_copy_tracking();

        let temp = TempDir::new().unwrap();
        let src = temp.path().join("mydata");
        fs::create_dir_all(&src).unwrap();
        for i in 0..10 {
            fs::write(src.join(format!("f{i}.txt")), b"data").unwrap();
        }
        let target = temp.path().join("dst");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("mydata"), b"occupied").unwrap();

        let job = Job::temp_job(src, target, None, None, None, None);
        run_job(&job).await.unwrap_err();
        assert_eq!(
            file_util::test_hooks::copy_calls(),
            1,
            "items after the first error must not start copying"
        );
    }

    #[test]
    fn test_job_list_display() {
        let jobs = vec![
            Job {
                id: 1,
                source: PathBuf::from("/test/source1"),
                target: PathBuf::from("/test/target1"),
                compression: Some(CompressFormat::Zip),
                level: Some(Level::Fastest),
                ignore: None,
                model: None,
            },
            Job {
                id: 2,
                source: PathBuf::from("/test/source2"),
                target: PathBuf::from("/test/target2"),
                compression: Some(CompressFormat::Zstd),
                level: Some(Level::Best),
                ignore: Some(vec!["*.tmp".to_string()]),
                model: None,
            },
        ];

        let display_str = display_jobs(jobs);

        assert!(display_str.starts_with('['));
        assert!(display_str.ends_with(']'));
        assert!(display_str.contains("id: 1"));
        assert!(display_str.contains("id: 2"));
        assert!(display_str.contains("Zip"));
        assert!(display_str.contains("Zstd"));
    }

    #[test]
    fn test_empty_job_list_display() {
        let jobs = vec![];
        let display_str = display_jobs(jobs);
        assert_eq!(display_str, "");
    }

    #[test]
    fn test_job_display_with_all_compression_formats() {
        let formats = [
            CompressFormat::Gzip,
            CompressFormat::Zip,
            CompressFormat::Sevenz,
            CompressFormat::Zstd,
            CompressFormat::Bzip2,
            CompressFormat::Xz,
            CompressFormat::Lz4,
            CompressFormat::Tar,
        ];

        for (i, format) in formats.iter().enumerate() {
            let job = Job {
                id: (i + 1) as u32,
                source: PathBuf::from("/test/source"),
                target: PathBuf::from("/test/target"),
                compression: Some(format.clone()),
                level: Some(Level::Default),
                ignore: None,
                model: None,
            };

            let display_str = display_jobs(vec![job]);
            assert!(display_str.contains(&format!("{:?}", format)));
        }
    }

    #[test]
    fn test_job_display_with_all_compression_levels() {
        let levels = [
            Level::Fastest,
            Level::Faster,
            Level::Default,
            Level::Better,
            Level::Best,
        ];

        for (i, level) in levels.iter().enumerate() {
            let job = Job {
                id: (i + 1) as u32,
                source: PathBuf::from("/test/source"),
                target: PathBuf::from("/test/target"),
                compression: Some(CompressFormat::Gzip),
                level: Some(level.clone()),
                ignore: None,
                model: None,
            };

            let display_str = display_jobs(vec![job]);
            assert!(display_str.contains(&format!("{:?}", level)));
        }
    }

    #[test]
    fn test_job_display_with_backup_models() {
        let models = [BackupModel::Full, BackupModel::Mirror];

        for (i, model) in models.iter().enumerate() {
            let job = Job {
                id: (i + 1) as u32,
                source: PathBuf::from("/test/source"),
                target: PathBuf::from("/test/target"),
                compression: None,
                level: None,
                ignore: None,
                model: Some(model.clone()),
            };

            let display_str = display_jobs(vec![job]);
            assert!(display_str.contains(&format!("{:?}", model)));
        }
    }

    #[test]
    fn test_job_display_without_optional_fields() {
        let job = Job {
            id: 1,
            source: PathBuf::from("/test/source"),
            target: PathBuf::from("/test/target"),
            compression: None,
            level: None,
            ignore: None,
            model: None,
        };

        let display_str = display_jobs(vec![job]);

        // Should contain required fields
        assert!(display_str.contains("id: 1"));
        assert!(display_str.contains("source: \"/test/source\""));
        assert!(display_str.contains("target: \"/test/target\""));

        // Should not contain optional fields when they're None
        assert!(!display_str.contains("compression:"));
        assert!(!display_str.contains("level:"));
        assert!(!display_str.contains("ignore:"));
        assert!(!display_str.contains("model:"));
    }

    #[test]
    fn test_job_display_with_ignore_patterns() {
        let job = Job {
            id: 1,
            source: PathBuf::from("/test/source"),
            target: PathBuf::from("/test/target"),
            compression: None,
            level: None,
            ignore: Some(vec![
                "*.log".to_string(),
                "*.tmp".to_string(),
                "cache/".to_string(),
            ]),
            model: None,
        };

        let display_str = display_jobs(vec![job]);

        assert!(display_str.contains("ignore:"));
        assert!(display_str.contains("*.log"));
        assert!(display_str.contains("*.tmp"));
        assert!(display_str.contains("cache/"));
    }

    #[test]
    fn test_temp_job_creation() {
        let source = PathBuf::from("/test/source");
        let target = PathBuf::from("/test/target");
        let compression = Some(CompressFormat::Gzip);
        let level = Some(Level::Best);
        let ignore = Some(vec!["*.log".to_string()]);
        let model = Some(BackupModel::Mirror);

        let job = Job::temp_job(
            source.clone(),
            target.clone(),
            compression.clone(),
            level.clone(),
            ignore.clone(),
            model.clone(),
        );

        assert_eq!(job.id, 0);
        assert_eq!(job.source, source);
        assert_eq!(job.target, target);
        assert_eq!(job.compression, compression);
        assert_eq!(job.level, level);
        assert_eq!(job.ignore, ignore);
        assert_eq!(job.model, model);
    }

    #[test]
    fn test_backup_model_default() {
        let model = BackupModel::default();
        assert_eq!(model, BackupModel::Full);
    }

    #[test]
    fn test_job_serialization() {
        let job = Job {
            id: 42,
            source: PathBuf::from("/home/user/documents"),
            target: PathBuf::from("/backup/documents"),
            compression: Some(CompressFormat::Zstd),
            level: Some(Level::Better),
            ignore: Some(vec!["*.tmp".to_string(), ".DS_Store".to_string()]),
            model: Some(BackupModel::Mirror),
        };

        // Test serialization to TOML
        let toml_str = toml::to_string(&job).expect("Failed to serialize job to TOML");
        assert!(toml_str.contains("id = 42"));
        assert!(toml_str.contains("Zstd"));
        assert!(toml_str.contains("Better"));
        assert!(toml_str.contains("Mirror"));

        // Test deserialization from TOML
        let deserialized: Job =
            toml::from_str(&toml_str).expect("Failed to deserialize job from TOML");
        assert_eq!(deserialized.id, job.id);
        assert_eq!(deserialized.source, job.source);
        assert_eq!(deserialized.target, job.target);
        assert_eq!(deserialized.compression, job.compression);
        assert_eq!(deserialized.level, job.level);
        assert_eq!(deserialized.ignore, job.ignore);
        assert_eq!(deserialized.model, job.model);
    }

    #[test]
    fn test_multiple_jobs_display_formatting() {
        let jobs = vec![
            Job {
                id: 1,
                source: PathBuf::from("/path1"),
                target: PathBuf::from("/target1"),
                compression: Some(CompressFormat::Gzip),
                level: Some(Level::Fastest),
                ignore: None,
                model: Some(BackupModel::Full),
            },
            Job {
                id: 2,
                source: PathBuf::from("/path2"),
                target: PathBuf::from("/target2"),
                compression: None,
                level: None,
                ignore: Some(vec!["*.log".to_string()]),
                model: Some(BackupModel::Mirror),
            },
        ];

        let display_str = display_jobs(jobs);

        // Should start with [ and end with ]
        assert!(display_str.starts_with('['));
        assert!(display_str.ends_with(']'));

        // Should contain both jobs
        assert!(display_str.contains("id: 1"));
        assert!(display_str.contains("id: 2"));

        // Should have proper structure with braces
        let open_braces = display_str.matches('{').count();
        let close_braces = display_str.matches('}').count();
        assert_eq!(open_braces, close_braces);
        assert_eq!(open_braces, 2); // One for each job
    }
}
