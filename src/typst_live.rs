//! Owned incremental compiler, dependency watcher and deterministic source diff.
use crate::{document::Document, workers::Worker};
use anyhow::{Context, Result};
use notify::Watcher;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc,
    },
    time::{Duration, Instant},
};

#[derive(Serialize, Deserialize)]
pub struct CompileRequest {
    pub generation: u64,
    pub output: PathBuf,
}
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SourcePoint {
    pub file: PathBuf,
    pub start: usize,
    pub end: usize,
    pub page: u32,
    pub x: f64,
    pub y: f64,
}
#[derive(Serialize, Deserialize)]
pub struct CompileReply {
    pub generation: u64,
    pub dependencies: Vec<PathBuf>,
    pub sources: BTreeMap<PathBuf, String>,
    pub points: Vec<SourcePoint>,
    pub error: Option<String>,
    pub millis: u64,
    #[serde(default)]
    pub compiler_pid: u32,
    #[serde(default)]
    pub iteration: u64,
}
pub fn reply_path(output: &Path) -> PathBuf {
    output.with_extension("json")
}
struct CompilerProcess {
    child: Child,
    input: ChildStdin,
    stderr: std::fs::File,
    directory: tempfile::TempDir,
}
impl Drop for CompilerProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
impl CompilerProcess {
    fn new(input: &Path, root: &Path, options: &crate::typst_options::Options) -> Result<Self> {
        let directory = tempfile::tempdir()?;
        let stderr = tempfile::tempfile()?;
        let mut command = Command::new(std::env::current_exe()?);
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::process::CommandExt;
            let parent = std::process::id() as libc::pid_t;
            // Drop handles ordinary shutdown. The kernel handles abrupt death,
            // including SIGKILL, when Rust destructors cannot run.
            unsafe {
                command.pre_exec(move || {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    // The parent may have died between fork and prctl.
                    if libc::getppid() != parent {
                        libc::_exit(1);
                    }
                    Ok(())
                });
            }
        }
        let mut child = command
            .arg("--typst-compiler")
            .arg(input)
            .arg(root)
            .arg(serde_json::to_string(options)?)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr.try_clone()?))
            .spawn()?;
        let input = child.stdin.take().context("compiler stdin")?;
        Ok(Self {
            child,
            input,
            stderr,
            directory,
        })
    }
    fn compile(
        &mut self,
        generation: u64,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(CompileReply, PathBuf)> {
        let output = self.directory.path().join("document.pdf");
        let reply = reply_path(&output);
        if reply.exists() {
            std::fs::remove_file(&reply)?;
        }
        serde_json::to_writer(
            &mut self.input,
            &CompileRequest {
                generation,
                output: output.clone(),
            },
        )?;
        self.input.write_all(b"\n")?;
        self.input.flush()?;
        while !reply.exists() {
            if cancelled() {
                let _ = self.child.kill();
                anyhow::bail!("Typst compilation cancelled");
            }
            if let Some(status) = self.child.try_wait()? {
                anyhow::bail!("{}", compiler_exit_error(status, &mut self.stderr));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let result = serde_json::from_reader(std::io::BufReader::new(std::fs::File::open(
            reply,
        )?))?;
        Ok((result, output))
    }
}
fn compiler_exit_error(status: std::process::ExitStatus, stderr: &mut std::fs::File) -> String {
    use std::io::{Read, Seek, SeekFrom};

    // Keep the UI diagnostic bounded, including when the compiler panics.
    // A file avoids blocking the child on an undrained stderr pipe.
    let mut tail = Vec::new();
    if let Ok(len) = stderr.metadata().map(|m| m.len()) {
        if stderr
            .seek(SeekFrom::Start(len.saturating_sub(8192)))
            .is_ok()
        {
            let _ = stderr.take(8192).read_to_end(&mut tail);
        }
    }
    let detail = String::from_utf8_lossy(&tail);
    let detail = detail.trim();
    if detail.is_empty() {
        format!("Typst compiler exited with {status}; no stderr diagnostic was produced")
    } else {
        format!("Typst compiler exited with {status}:\n{detail}")
    }
}

pub struct Update {
    pub generation: u64,
    pub document: Option<Document>,
    pub location: Option<SourcePoint>,
    pub error: Option<String>,
    pub millis: u64,
}
struct Finished {
    stale: Vec<PathBuf>,
    reply: CompileReply,
    document: Option<Document>,
}
pub struct Live {
    worker: Worker<(u64, crate::typst_options::Options), (u64, Result<Finished>)>,
    publication: Arc<std::sync::Mutex<()>>,
    options: crate::typst_options::Options,
    input: PathBuf,
    pub auto_compile: bool,
    generation: Arc<AtomicU64>,
    pending: bool,
    due: Option<Instant>,
    watcher: notify::RecommendedWatcher,
    events: mpsc::Receiver<PathBuf>,
    directories: BTreeSet<PathBuf>,
    dependencies: BTreeSet<PathBuf>,
    sources: BTreeMap<PathBuf, String>,
    changed: Vec<PathBuf>,
    overflow: Arc<AtomicU64>,
    pub auto_sync: bool,
    pub last: Option<SourcePoint>,
    pub compiling: bool,
    pub compiler_pid: u32,
    pub iteration: u64,
    pub last_millis: u64,
    preferred: Option<(PathBuf, usize)>,
}
impl Live {
    pub fn new(
        input: &Path,
        options: crate::typst_options::Options,
        revision: u64,
    ) -> Result<Self> {
        crate::compile_config::validate(input, &options)?;
        let generation_counter = Arc::new(AtomicU64::new(revision + 1));
        let desired_generation = generation_counter.clone();
        let publication = Arc::new(std::sync::Mutex::new(()));
        let publication_worker = publication.clone();
        let initial_input = input.to_owned();
        let input = input.to_owned();
        let current_options = options.clone();
        let process = std::sync::Mutex::new((
            None::<CompilerProcess>,
            None::<crate::typst_options::Options>,
        ));
        let worker = Worker::new(
            move |(generation, options): (u64, crate::typst_options::Options), stop| {
                let result = (|| -> Result<Finished> {
                    let cancelled = || {
                        stop.load(Ordering::SeqCst)
                            || desired_generation.load(Ordering::SeqCst) != generation
                    };
                    anyhow::ensure!(!cancelled(), "superseded compilation");
                    let root = crate::compile_config::validate(&input, &options)?;
                    let mut state = process.lock().unwrap();
                    if state.1.as_ref() != Some(&options) {
                        state.0.take();
                        state.1 = Some(options.clone());
                    }
                    let process = &mut state.0;
                    if process.is_none() {
                        *process = Some(CompilerProcess::new(&input, &root, &options)?);
                    }
                    // Superseding edits must not kill the persistent Typst world:
                    // let this pass finish/cache, discard its result, then compile latest.
                    let shutdown = || stop.load(Ordering::SeqCst);
                    let result = process.as_mut().unwrap().compile(generation, &shutdown);
                    let (mut reply, output) = match result {
                        Ok(v) => v,
                        Err(e) => {
                            process.take();
                            return Err(e);
                        }
                    };
                    let document = if reply.error.is_none() && !cancelled() {
                        Some(Document::open_cancel(&output, generation, cancelled)?)
                    } else {
                        None
                    };
                    let stale: Vec<_> = reply
                        .sources
                        .iter()
                        .filter(|(p, s)| std::fs::read_to_string(p).ok().as_ref() != Some(s))
                        .map(|(p, _)| p.clone())
                        .collect();
                    if !options.no_pdf
                        && reply.error.is_none()
                        && stale.is_empty()
                        && desired_generation.load(Ordering::SeqCst) == generation
                    {
                        if let Err(error) = publish_pdf(
                            &output,
                            &export_path(&input, &options)?,
                            &publication_worker,
                            || {
                                !stop.load(Ordering::SeqCst)
                                    && desired_generation.load(Ordering::SeqCst) == generation
                            },
                        ) {
                            reply.error = Some(format!("Cannot save PDF: {error:#}"));
                        }
                    }
                    Ok(Finished {
                        stale,
                        reply,
                        document,
                    })
                })();
                (generation, result)
            },
        );
        let (tx, events) = mpsc::sync_channel(256);
        let overflow = Arc::new(AtomicU64::new(0));
        let overflow_events = overflow.clone();
        let mut watcher =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                if let Ok(event) = event {
                    if !matches!(event.kind, notify::EventKind::Access(_)) {
                        for path in event.paths {
                            if tx.try_send(path).is_err() {
                                overflow_events.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                }
            })?;
        watcher.watch(
            initial_input.parent().unwrap(),
            notify::RecursiveMode::NonRecursive,
        )?;
        Ok(Self {
            worker,
            publication,
            options: current_options,
            input: initial_input.clone(),
            auto_compile: true,
            generation: generation_counter,
            pending: false,
            due: Some(Instant::now()),
            watcher,
            events,
            directories: BTreeSet::from([initial_input.parent().unwrap().to_owned()]),
            dependencies: BTreeSet::from([initial_input]),
            sources: BTreeMap::new(),
            changed: Vec::new(),
            overflow,
            auto_sync: true,
            last: None,
            compiling: true,
            compiler_pid: 0,
            iteration: 0,
            last_millis: 0,
            preferred: None,
        })
    }
    pub fn configure(&mut self, settings: &crate::compile_config::Effective) -> Result<()> {
        crate::compile_config::validate(&self.input, &settings.options)?;
        let recompile =
            self.options != settings.options || self.auto_compile != settings.auto_compile;
        self.options = settings.options.clone();
        self.auto_sync = settings.auto_sync;
        self.auto_compile = settings.auto_compile;
        // Invalidate in-flight results immediately; the owned worker reaps its
        // old compiler before creating a new one, never on the UI thread.
        if recompile {
            self.refresh();
        }
        Ok(())
    }
    /// Prefer the native editor's saved cursor over filesystem event ordering.
    pub fn prefer_source(&mut self, path: PathBuf, byte: usize) {
        let path = path.canonicalize().unwrap_or(path);
        self.preferred = Some((path, byte));
    }
    pub fn refresh(&mut self) {
        let _publication = self.publication.lock().unwrap();
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.due = Some(Instant::now());
        self.compiling = true;
    }
    pub fn poll(&mut self) -> Option<Update> {
        if self.overflow.swap(0, Ordering::Relaxed) > 0 && self.auto_compile {
            self.refresh();
            self.changed.extend(self.dependencies.iter().cloned());
        }
        let mut touched = BTreeSet::new();
        while let Ok(path) = self.events.try_recv() {
            if self.dependencies.contains(&path) && self.auto_compile {
                touched.insert(path);
            }
        }
        for path in touched {
            // Deduplicate notify bursts and ignore saves with identical bytes.
            if !self
                .sources
                .get(&path)
                .is_some_and(|old| std::fs::read_to_string(&path).ok().as_ref() == Some(old))
            {
                self.changed.retain(|p| p != &path);
                self.changed.push(path);
                let _publication = self.publication.lock().unwrap();
                self.generation.fetch_add(1, Ordering::SeqCst);
                self.due = Some(Instant::now() + Duration::from_millis(200));
                self.compiling = true;
            }
        }
        let mut update = None;
        if let Ok((generation, result)) = self.worker.output.try_recv() {
            self.pending = false;
            match result {
                _ if generation != self.generation.load(Ordering::SeqCst) => {}
                Err(e) => {
                    self.compiling = false;
                    update = Some(Update {
                        generation: self.generation.load(Ordering::SeqCst),
                        document: None,
                        location: None,
                        error: Some(format!("Typst: {e:#}")),
                        millis: 0,
                    });
                }
                Ok(finished) => {
                    let reply = finished.reply;
                    self.compiler_pid = reply.compiler_pid;
                    self.iteration = reply.iteration;
                    self.last_millis = reply.millis;
                    // Watch dependency parents (atomic rename safe), never a recursive home tree.
                    for path in &reply.dependencies {
                        if let Some(parent) = path.parent() {
                            if !self.directories.contains(parent)
                                && self
                                    .watcher
                                    .watch(parent, notify::RecursiveMode::NonRecursive)
                                    .is_ok()
                            {
                                self.directories.insert(parent.to_owned());
                            }
                        }
                    }
                    let wanted: BTreeSet<_> = reply
                        .dependencies
                        .iter()
                        .chain(self.dependencies.iter().filter(|_| reply.error.is_some()))
                        .chain(std::iter::once(&self.input))
                        .filter_map(|p| p.parent().map(Path::to_owned))
                        .collect();
                    let removed: Vec<_> = self.directories.difference(&wanted).cloned().collect();
                    for path in removed {
                        let _ = self.watcher.unwatch(&path);
                        self.directories.remove(&path);
                    }
                    if reply.error.is_none() {
                        self.dependencies.clear();
                    }
                    self.dependencies.extend(reply.dependencies.iter().cloned());
                    self.dependencies.insert(self.input.clone());
                    for path in &self.dependencies {
                        if let Some(parent) = path.parent() {
                            if !self.directories.contains(parent)
                                && self
                                    .watcher
                                    .watch(parent, notify::RecursiveMode::NonRecursive)
                                    .is_ok()
                            {
                                self.directories.insert(parent.to_owned());
                            }
                        }
                    }
                    // A dependency may have changed before its parent was watched.
                    // Reject snapshots whose compiled source bytes are no longer current.
                    let stale = finished.stale;
                    if !stale.is_empty() {
                        self.changed.extend(stale);
                        self.refresh();
                    }
                    if reply.generation == self.generation.load(Ordering::SeqCst) {
                        self.compiling = false;
                        let location = if reply.error.is_none() {
                            self.resolve(&reply)
                        } else {
                            None
                        };
                        if reply.error.is_none() {
                            self.sources = reply.sources;
                            self.changed.clear();
                            self.last = location.clone();
                            self.preferred = None;
                        }
                        update = Some(Update {
                            generation: reply.generation,
                            document: finished.document,
                            location,
                            error: reply.error.map(|e| format!("Typst: {e}")),
                            millis: reply.millis,
                        });
                    }
                }
            }
        }
        if !self.pending
            && self.due.is_some_and(|t| Instant::now() >= t)
            && self
                .worker
                .input
                .as_ref()
                .unwrap()
                .try_send((self.generation.load(Ordering::SeqCst), self.options.clone()))
                .is_ok()
        {
            self.pending = true;
            self.due = None;
        }
        update
    }
    fn resolve(&self, reply: &CompileReply) -> Option<SourcePoint> {
        if let Some((path, byte)) = &self.preferred {
            if let Some(point) = nearest_point(&reply.points, path, *byte, self.last.as_ref()) {
                return Some(point);
            }
        }
        for path in self.changed.iter().rev() {
            let (Some(old), Some(new)) = (self.sources.get(path), reply.sources.get(path)) else {
                if let Some(point) = nearest_point(&reply.points, path, 0, self.last.as_ref()) {
                    return Some(point);
                }
                continue;
            };
            let Some(range) = changed_range(old, new) else {
                continue;
            };
            let candidates: Vec<_> = reply
                .points
                .iter()
                .filter(|p| &p.file == path && p.start <= range.end && p.end > range.start)
                .collect();
            // Ambiguous repeated content is not a reason to jump to an arbitrary page.
            if let Some(first) = candidates.first() {
                if candidates.iter().all(|p| p.page == first.page) {
                    return Some((*first).clone());
                }
            }
            if !candidates.is_empty() {
                let previous = self.last.as_ref().map(|p| p.page);
                return candidates
                    .into_iter()
                    .min_by_key(|p| {
                        (
                            previous.map_or(0, |page| p.page.abs_diff(page)),
                            p.start.abs_diff(range.start),
                        )
                    })
                    .cloned();
            }
            if range.is_empty() {
                let closest = reply
                    .points
                    .iter()
                    .filter(|p| &p.file == path)
                    .min_by_key(|p| p.start.abs_diff(range.start));
                if let Some(point) = closest {
                    return Some(point.clone());
                }
            }
            if let Some(point) = nearest_point(&reply.points, path, range.start, self.last.as_ref())
            {
                return Some(point);
            }
        }
        None
    }
}
fn nearest_point(
    points: &[SourcePoint],
    path: &Path,
    byte: usize,
    previous: Option<&SourcePoint>,
) -> Option<SourcePoint> {
    points
        .iter()
        .filter(|p| p.file == path)
        .min_by_key(|p| {
            let distance = if byte < p.start {
                p.start - byte
            } else {
                byte.saturating_sub(p.end)
            };
            (
                distance,
                previous.map_or(0, |old| p.page.abs_diff(old.page)),
            )
        })
        .cloned()
}
/// Stage in the destination directory: rename never exposes a partial PDF.
fn export_path(input: &Path, options: &crate::typst_options::Options) -> Result<PathBuf> {
    let output = options
        .output
        .as_ref()
        .map(|p| {
            if p.is_absolute() {
                p.clone()
            } else {
                input.parent().unwrap_or(Path::new(".")).join(p)
            }
        })
        .unwrap_or_else(|| input.with_extension("pdf"));
    anyhow::ensure!(
        output
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("pdf")),
        "Output must have a .pdf extension"
    );
    anyhow::ensure!(output != input, "Output must not overwrite the source");
    Ok(output)
}
fn publish_pdf(
    source: &Path,
    destination: &Path,
    publication: &std::sync::Mutex<()>,
    current: impl Fn() -> bool,
) -> Result<()> {
    let mut staged =
        tempfile::NamedTempFile::new_in(destination.parent().context("PDF has no parent")?)?;
    let mut input = std::fs::File::open(source)?;
    std::io::copy(&mut input, &mut staged)?;
    staged.flush()?;
    // Serialize only the final generation check + rename, never the file copy.
    let _publication = publication.lock().unwrap();
    if current() {
        staged.persist(destination).map_err(|e| e.error)?;
    }
    Ok(())
}

/// Linear, UTF-8-safe changed envelope; the last differing suffix is selected.
/// Choosing the last changed character gives deterministic last-hunk semantics
/// even when a save contains several disjoint edits, without quadratic diff RAM.
pub fn changed_range(old: &str, new: &str) -> Option<std::ops::Range<usize>> {
    if old == new {
        return None;
    }
    let prefix = old
        .chars()
        .zip(new.chars())
        .take_while(|(a, b)| a == b)
        .map(|(c, _)| c.len_utf8())
        .sum::<usize>();
    let suffix = old[prefix..]
        .chars()
        .rev()
        .zip(new[prefix..].chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(c, _)| c.len_utf8())
        .sum::<usize>();
    let end = new.len() - suffix;
    let start = new[..end]
        .char_indices()
        .next_back()
        .map_or(end, |(i, _)| i)
        .max(prefix);
    Some(start..end)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    #[test]
    fn compiler_exit_diagnostic_includes_status_and_bounded_stderr() {
        use std::os::unix::process::ExitStatusExt;
        let mut stderr = tempfile::tempfile().unwrap();
        stderr.write_all(&vec![b'x'; 16_384]).unwrap();
        stderr.write_all(b"\nallocation failed").unwrap();
        let error = compiler_exit_error(std::process::ExitStatus::from_raw(6), &mut stderr);
        assert!(error.contains("signal: 6"));
        assert!(error.ends_with("allocation failed"));
        assert!(error.len() < 8400);
        let mut empty = tempfile::tempfile().unwrap();
        let error = compiler_exit_error(std::process::ExitStatus::from_raw(256), &mut empty);
        assert!(error.contains("exit status: 1"));
        assert!(error.contains("no stderr diagnostic"));
    }

    #[test]
    fn custom_export_path_is_relative_to_source_not_cwd() {
        let mut options = crate::typst_options::Options {
            output: Some("report.pdf".into()),
            ..Default::default()
        };
        assert_eq!(
            super::export_path(Path::new("/project/main.typ"), &options).unwrap(),
            PathBuf::from("/project/report.pdf")
        );
        options.output = Some("main.typ".into());
        assert!(super::export_path(Path::new("/project/main.typ"), &options).is_err());
    }
    #[test]
    fn atomic_pdf_publication_rejects_stale_result() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("staged.pdf");
        let target = dir.path().join("main.pdf");
        std::fs::write(&source, b"new PDF").unwrap();
        std::fs::write(&target, b"old PDF").unwrap();
        publish_pdf(&source, &target, &std::sync::Mutex::new(()), || false).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"old PDF");
        publish_pdf(&source, &target, &std::sync::Mutex::new(()), || true).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new PDF");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }
    #[test]
    #[ignore = "requires compiled application; set LEAFVIEW_TEST_BINARY"]
    fn compiler_process_reuses_world_across_generations() {
        let binary = std::env::var_os("LEAFVIEW_TEST_BINARY").expect("LEAFVIEW_TEST_BINARY");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("main.typ");
        std::fs::write(&path, "#for i in range(3000) { [Line #i ]; linebreak() }").unwrap();
        let options = crate::typst_options::Options::default();
        let mut child = Command::new(binary)
            .arg("--typst-compiler")
            .arg(&path)
            .arg(dir.path())
            .arg(serde_json::to_string(&options).unwrap())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let pid = child.id();
        let mut process = CompilerProcess {
            child,
            input,
            stderr: tempfile::tempfile().unwrap(),
            directory: tempfile::tempdir().unwrap(),
        };
        let (first, _) = process.compile(1, &|| false).unwrap();
        let (second, _) = process.compile(99, &|| false).unwrap();
        assert_eq!(first.compiler_pid, pid);
        assert_eq!(second.compiler_pid, pid);
        assert_eq!(second.iteration, 2);
    }
    #[test]
    fn source_cursor_matches_nonrendered_code_and_imports() {
        let path = PathBuf::from("/project/chapter.typ");
        let points = vec![
            SourcePoint {
                file: path.clone(),
                start: 100,
                end: 110,
                page: 5,
                x: 0.2,
                y: 0.4,
            },
            SourcePoint {
                file: path.clone(),
                start: 200,
                end: 210,
                page: 7,
                x: 0.3,
                y: 0.5,
            },
        ];
        assert_eq!(nearest_point(&points, &path, 125, None).unwrap().page, 5);
        assert_eq!(nearest_point(&points, &path, 203, None).unwrap().page, 7);
        assert!(nearest_point(&points, Path::new("/other.typ"), 203, None).is_none());
    }
    #[test]
    fn utf8_and_last_change() {
        assert_eq!(changed_range("абв", "абXв"), Some(4..5));
        assert_eq!(changed_range("abc", "ac"), Some(1..1));
        assert_eq!(changed_range("abc def", "Abc deF"), Some(6..7));
        assert_eq!(changed_range("same", "same"), None);
    }
}
