//! The host side of the worker boundary: build it, start it, talk to it, stop it.
//!
//! [`build`] turns a project's `.gnr8/` crate into an executable (or proves the existing one is
//! still current). [`WorkerSession`] runs that executable with piped stdio and drives the frame
//! protocol, implementing [`crate::pipeline::StageRunner`] so the host's pipeline can call back into
//! the user's own stages.
//!
//! ## Bounds
//!
//! | Bound | Value |
//! |---|---|
//! | frame size | [`gnr8::protocol::MAX_FRAME_BYTES`], checked before allocation |
//! | stderr kept | [`STDERR_CAPTURE_BYTES`], then drained and marked truncated |
//! | wall clock | [`DEFAULT_TIMEOUT_SECS`], overridable with `GNR8_WORKER_TIMEOUT_SECS` |
//! | process tree | the direct worker process only |
//!
//! That last row is a real limitation, stated rather than glossed: the workspace forbids `unsafe`,
//! so gnr8 cannot put the worker in its own process group, and a grandchild the user's own stage
//! spawns is not tracked. Killing the worker closes its pipes, which is what unblocks the host.

pub mod build;

use std::io::{BufReader, BufWriter, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use gnr8::protocol::{
    capability_digest, read_frame, sdk_version, write_frame_with_bodies, Frame, GraphPatch,
    HeldGraph, HostMessage, Patched, WorkerMessage, PROTOCOL_VERSION,
};

use crate::graph::{ApiGraph, Diagnostic, Operation, Schema};
use crate::pipeline::{GraphRetainMask, SessionRunner, StageRunner};
use crate::sdk::{Artifact, Cx, StagePlan};
use crate::store::Store;
use crate::CoreError;

pub use build::{
    ensure_worker, stamp_path, validate_workspace, WorkerBinary, WorkerOrigin, WorkerPolicy,
    Workspace,
};

/// How much worker stderr is retained for an error message before truncation.
pub const STDERR_CAPTURE_BYTES: usize = 1024 * 1024;

/// How much of a frame the host asks the kernel to buffer in each session pipe.
///
/// One megabyte is the ceiling an unprivileged process gets on a stock Linux (`fs.pipe-max-size`),
/// and it is comfortably above every frame a real pipeline sends.
#[cfg(target_os = "linux")]
const PIPE_BYTES: usize = 1024 * 1024;

/// Default wall-clock budget for one worker session.
pub const DEFAULT_TIMEOUT_SECS: u64 = 300;

/// Override for [`DEFAULT_TIMEOUT_SECS`], in whole seconds. `0` disables the watchdog.
pub const GNR8_WORKER_TIMEOUT_ENV: &str = "GNR8_WORKER_TIMEOUT_SECS";

/// The wall-clock budget for one session.
///
/// A malformed override is an error rather than a silent return to the default: a caller who set the
/// variable meant something by it, and quietly ignoring it would hide a typo behind a 300-second wait.
fn session_timeout() -> Result<Option<Duration>, CoreError> {
    let secs = match std::env::var(GNR8_WORKER_TIMEOUT_ENV) {
        Ok(value) => value.parse::<u64>().map_err(|_| CoreError::WorkerRun {
            message: format!(
                "{GNR8_WORKER_TIMEOUT_ENV}={value:?} is not a whole number of seconds (0 disables \
                 the watchdog)"
            ),
        })?,
        Err(_) => DEFAULT_TIMEOUT_SECS,
    };
    Ok((secs > 0).then(|| Duration::from_secs(secs)))
}

/// Bounded collector for the worker's stderr.
#[derive(Default)]
struct StderrBuffer {
    bytes: Vec<u8>,
    truncated: bool,
}

impl StderrBuffer {
    fn render(&self) -> String {
        let mut text = String::from_utf8_lossy(&self.bytes).trim_end().to_string();
        if self.truncated {
            text.push_str("\n… worker stderr truncated at ");
            text.push_str(&STDERR_CAPTURE_BYTES.to_string());
            text.push_str(" bytes");
        }
        text
    }
}

/// Kills the worker if the session outlives its budget.
struct Watchdog {
    finished: Arc<(Mutex<bool>, Condvar)>,
    fired: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
    budget: Option<Duration>,
}

impl Watchdog {
    fn start(child: Arc<Mutex<Child>>, timeout: Option<Duration>) -> Self {
        let finished = Arc::new((Mutex::new(false), Condvar::new()));
        let fired = Arc::new(AtomicBool::new(false));
        let Some(timeout) = timeout else {
            return Self {
                finished,
                fired,
                handle: None,
                budget: None,
            };
        };
        let watch_finished = Arc::clone(&finished);
        let watch_fired = Arc::clone(&fired);
        let handle = std::thread::spawn(move || {
            let (lock, condvar) = &*watch_finished;
            let Ok(guard) = lock.lock() else {
                return;
            };
            let Ok((guard, timeout_result)) =
                condvar.wait_timeout_while(guard, timeout, |done| !*done)
            else {
                return;
            };
            drop(guard);
            if timeout_result.timed_out() {
                watch_fired.store(true, Ordering::SeqCst);
                if let Ok(mut child) = child.lock() {
                    let _ = child.kill();
                }
            }
        });
        Self {
            finished,
            fired,
            handle: Some(handle),
            budget: Some(timeout),
        }
    }

    fn stop(&mut self) {
        let (lock, condvar) = &*self.finished;
        if let Ok(mut done) = lock.lock() {
            *done = true;
        }
        condvar.notify_all();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }

    fn timed_out(&self) -> bool {
        self.fired.load(Ordering::SeqCst)
    }

    fn budget_secs(&self) -> u64 {
        self.budget.map_or(0, |budget| budget.as_secs())
    }
}

/// Size of the host's buffered stdin/stdout pipe wrappers.
const PIPE_IO_BUF_BYTES: usize = 256 * 1024;

/// How the host tracks one large graph vector held by the worker between graph crossings.
#[derive(Debug, Clone)]
enum HeldVector<T> {
    /// Full copy retained because host built-ins may mutate this vector before the next crossing.
    Exact(Vec<T>),
    /// Vector is untouched by intervening host built-ins; only its length is tracked.
    Unchanged(usize),
}

impl<T> Default for HeldVector<T> {
    fn default() -> Self {
        Self::Exact(Vec::new())
    }
}

#[derive(Debug, Default)]
struct HeldGraphState {
    operations: HeldVector<Operation>,
    schemas: HeldVector<Schema>,
    diagnostics: HeldVector<Diagnostic>,
}

impl HeldGraphState {
    fn from_graph(graph: &ApiGraph, retain: GraphRetainMask) -> Self {
        Self {
            operations: if retain.operations {
                HeldVector::Exact(graph.operations.clone())
            } else {
                HeldVector::Unchanged(graph.operations.len())
            },
            schemas: if retain.schemas {
                HeldVector::Exact(graph.schemas.clone())
            } else {
                HeldVector::Unchanged(graph.schemas.len())
            },
            diagnostics: if retain.diagnostics {
                HeldVector::Exact(graph.diagnostics.clone())
            } else {
                HeldVector::Unchanged(graph.diagnostics.len())
            },
        }
    }

    fn require_exact(&self) -> Result<(), CoreError> {
        for (field, is_exact) in [
            (
                "operations",
                matches!(self.operations, HeldVector::Exact(_)),
            ),
            ("schemas", matches!(self.schemas, HeldVector::Exact(_))),
            (
                "diagnostics",
                matches!(self.diagnostics, HeldVector::Exact(_)),
            ),
        ] {
            if !is_exact {
                return Err(CoreError::Protocol {
                    message: format!(
                        "cannot resolve worker graph diff for `{field}` after a terminal one-shot \
                         stage released the held graph"
                    ),
                });
            }
        }
        Ok(())
    }

    fn into_held_graph(self) -> Result<HeldGraph, CoreError> {
        fn take_exact<T>(field: &str, vec: HeldVector<T>) -> Result<Vec<T>, CoreError> {
            match vec {
                HeldVector::Exact(items) => Ok(items),
                HeldVector::Unchanged(_) => Err(CoreError::Protocol {
                    message: format!(
                        "cannot resolve worker graph diff for `{field}` after a terminal one-shot \
                         stage released the held graph"
                    ),
                }),
            }
        }
        Ok(HeldGraph {
            operations: take_exact("operations", self.operations)?,
            schemas: take_exact("schemas", self.schemas)?,
            diagnostics: take_exact("diagnostics", self.diagnostics)?,
        })
    }

    fn patch_graph(&self, next: &mut ApiGraph) -> Result<GraphPatch, CoreError> {
        let operations =
            patch_held_vector(&next.operations, &self.operations, |op| op.id.as_str())?;
        let schemas = patch_held_vector(&next.schemas, &self.schemas, |s| s.id.as_str())?;
        let diagnostics =
            patch_held_vector(&next.diagnostics, &self.diagnostics, |d| d.message.as_str())?;
        let lifted_operations = std::mem::take(&mut next.operations);
        let lifted_schemas = std::mem::take(&mut next.schemas);
        let lifted_diagnostics = std::mem::take(&mut next.diagnostics);
        let metadata = next.clone();
        next.operations = lifted_operations;
        next.schemas = lifted_schemas;
        next.diagnostics = lifted_diagnostics;
        Ok(GraphPatch {
            metadata,
            operations,
            schemas,
            diagnostics,
        })
    }
}

fn patch_held_vector<T: Clone + PartialEq, F>(
    next: &[T],
    held: &HeldVector<T>,
    identity: F,
) -> Result<Patched<T>, CoreError>
where
    F: for<'element> Fn(&'element T) -> &'element str,
{
    match held {
        HeldVector::Exact(held) => Ok(Patched::of(next, held, identity)),
        HeldVector::Unchanged(expected_len) => {
            if next.len() != *expected_len {
                return Err(CoreError::Protocol {
                    message: format!(
                        "graph vector length changed ({expected_len} -> {}) across a read-only \
                         built-in span",
                        next.len()
                    ),
                });
            }
            Ok(Patched::unchanged(*expected_len))
        }
    }
}

/// A running worker process and the plan it reported.
pub struct WorkerSession {
    child: Arc<Mutex<Child>>,
    stdin: Option<BufWriter<ChildStdin>>,
    stdout: Option<BufReader<ChildStdout>>,
    stderr: Arc<Mutex<StderrBuffer>>,
    stderr_thread: Option<std::thread::JoinHandle<()>>,
    watchdog: Watchdog,
    plan: StagePlan,
    finished: bool,
    origin: WorkerOrigin,
    /// The graph vectors the worker holds — what every graph patch is measured against.
    held_graph: HeldGraphState,
    /// The artifact set the worker holds — what every artifact patch is measured against.
    held_artifacts: Vec<Artifact>,
    /// True once the final artifact stage intentionally dropped `held_artifacts` to avoid cloning it.
    held_artifacts_released: bool,
    /// Diagnostics the worker's stages raised, accumulated until the pipeline collects them.
    stage_diagnostics: Vec<Diagnostic>,
}

impl WorkerSession {
    /// Build (if needed) and start the worker for `project_root`, completing the handshake.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::WorkerBuild`] for workspace/build failures and
    /// [`CoreError::WorkerRun`] for spawn, handshake, or protocol failures.
    pub fn start(
        project_root: &std::path::Path,
        policy: WorkerPolicy,
        store: Option<&Store>,
    ) -> Result<Self, CoreError> {
        let workspace = validate_workspace(project_root)?;
        if !policy.allow_execute {
            return Err(CoreError::WorkerRun {
                message: format!(
                    "running the .gnr8 worker for {} was refused. Compiling and running .gnr8/ \
                     executes Rust from this repository with your privileges; re-run without \
                     --no-execute to allow it.",
                    project_root.display()
                ),
            });
        }
        let binary = ensure_worker(&workspace, policy, store)?;
        let mut session = Self::start_binary(&workspace, &binary.path)?;
        session.origin = binary.origin;
        Ok(session)
    }

    /// Start an already-built worker binary and complete the handshake.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::WorkerRun`] when the process cannot be spawned or the handshake fails.
    pub fn start_binary(
        workspace: &Workspace,
        binary: &std::path::Path,
    ) -> Result<Self, CoreError> {
        let mut command = Command::new(binary);
        command
            .current_dir(&workspace.project_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().map_err(|err| CoreError::WorkerRun {
            message: format!(
                "failed to start the .gnr8 worker {}: {err}",
                binary.display()
            ),
        })?;
        let stdin = child.stdin.take().ok_or_else(|| CoreError::WorkerRun {
            message: "the .gnr8 worker was started without a stdin pipe".to_string(),
        })?;
        let stdout = child.stdout.take().ok_or_else(|| CoreError::WorkerRun {
            message: "the .gnr8 worker was started without a stdout pipe".to_string(),
        })?;
        let child_stderr = child.stderr.take().ok_or_else(|| CoreError::WorkerRun {
            message: "the .gnr8 worker was started without a stderr pipe".to_string(),
        })?;

        widen_pipe(&stdin);
        widen_pipe(&stdout);

        let stderr = Arc::new(Mutex::new(StderrBuffer::default()));
        let drain = Arc::clone(&stderr);
        let stderr_thread = std::thread::spawn(move || drain_stderr(child_stderr, &drain));

        let timeout = session_timeout()?;
        let child = Arc::new(Mutex::new(child));
        let watchdog = Watchdog::start(Arc::clone(&child), timeout);

        let mut session = Self {
            child,
            stdin: Some(BufWriter::with_capacity(PIPE_IO_BUF_BYTES, stdin)),
            stdout: Some(BufReader::with_capacity(PIPE_IO_BUF_BYTES, stdout)),
            stderr,
            stderr_thread: Some(stderr_thread),
            watchdog,
            plan: StagePlan::default(),
            finished: false,
            origin: WorkerOrigin::Reused,
            held_graph: HeldGraphState::default(),
            held_artifacts: Vec::new(),
            held_artifacts_released: false,
            stage_diagnostics: Vec::new(),
        };
        session.plan = session.handshake(&workspace.project_root)?;
        Ok(session)
    }

    fn handshake(&mut self, project_root: &std::path::Path) -> Result<StagePlan, CoreError> {
        let hello = HostMessage::Hello {
            protocol: PROTOCOL_VERSION,
            host_version: sdk_version().to_string(),
            capability_digest: capability_digest(sdk_version()),
            project_root: project_root.to_string_lossy().into_owned(),
        };
        self.send(hello)?;
        match self.receive()? {
            WorkerMessage::Ready {
                protocol,
                sdk_version: worker_sdk,
                capability_digest: worker_digest,
                plan,
            } => {
                if protocol != PROTOCOL_VERSION {
                    return Err(Self::protocol_error(format!(
                        "the .gnr8 worker speaks protocol {protocol}, but this gnr8 speaks \
                         {PROTOCOL_VERSION}. Align the installed CLI with .gnr8/Cargo.toml."
                    )));
                }
                if worker_sdk != sdk_version() {
                    return Err(Self::protocol_error(format!(
                        "gnr8 version mismatch: host {}, worker SDK {worker_sdk}. Pin the exact \
                         version in .gnr8/Cargo.toml.",
                        sdk_version()
                    )));
                }
                if worker_digest != capability_digest(sdk_version()) {
                    return Err(Self::protocol_error(format!(
                        "gnr8 capability mismatch: host {}, worker {worker_digest}. Rebuild both \
                         sides at one exact version.",
                        capability_digest(sdk_version())
                    )));
                }
                Ok(plan)
            }
            WorkerMessage::Failed { message } => Err(self.worker_error(&message)),
            other => Err(Self::protocol_error(format!(
                "the .gnr8 worker answered the handshake with {}, not its stage plan",
                message_name(&other)
            ))),
        }
    }

    /// The plan the worker reported at handshake time.
    #[must_use]
    pub fn plan(&self) -> &StagePlan {
        &self.plan
    }

    /// How the binary this session is running was obtained.
    #[must_use]
    pub const fn worker_origin(&self) -> WorkerOrigin {
        self.origin
    }

    /// Ask the worker to exit, then reap it.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::WorkerRun`] when the worker does not acknowledge or exits non-zero.
    pub fn shutdown(mut self) -> Result<(), CoreError> {
        let result = self.shutdown_inner();
        self.finish();
        result
    }

    fn shutdown_inner(&mut self) -> Result<(), CoreError> {
        self.send(HostMessage::Shutdown)?;
        match self.receive()? {
            WorkerMessage::Done => Ok(()),
            WorkerMessage::Failed { message } => Err(self.worker_error(&message)),
            other => Err(Self::protocol_error(format!(
                "the .gnr8 worker answered shutdown with {}",
                message_name(&other)
            ))),
        }
    }

    fn finish(&mut self) {
        // Dropping stdin closes the worker's input, so a worker still blocked on a read exits.
        self.stdin = None;
        self.stdout = None;
        self.watchdog.stop();
        if let Ok(mut child) = self.child.lock() {
            let _ = child.wait();
        }
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
        self.finished = true;
    }

    fn invalidate_transport(&mut self) {
        self.stdin = None;
        self.stdout = None;
    }

    /// Write one request, with the artifact text it carries lifted out of the JSON.
    fn send(&mut self, message: HostMessage) -> Result<(), CoreError> {
        let frame = message.into_frame();
        let body_slices: Vec<&str> = frame.bodies.iter().map(String::as_str).collect();
        self.send_with_bodies(&frame.message, &body_slices)
    }

    /// Write one request alongside borrowed artifact bodies, leaving the session intact when
    /// framing fails before any bytes reach the pipe and closing it on indeterminate write errors.
    fn send_with_bodies(
        &mut self,
        message: &HostMessage,
        bodies: &[&str],
    ) -> Result<(), CoreError> {
        let (result, wrote) = {
            let stdin = self.stdin.as_mut().ok_or_else(|| CoreError::WorkerRun {
                message: "the .gnr8 worker session is already closed".to_string(),
            })?;
            let mut tracker = WriteTracker {
                inner: stdin,
                wrote: false,
            };
            let result = write_frame_with_bodies(&mut tracker, message, bodies);
            (result, tracker.wrote)
        };
        if let Err(err) = result {
            if wrote {
                self.invalidate_transport();
            }
            return Err(self.transport_error(&err.to_string()));
        }
        Ok(())
    }

    /// Read one reply, putting the text the frame carried back on the artifacts that named it.
    fn receive(&mut self) -> Result<WorkerMessage, CoreError> {
        let result = {
            let stdout = self.stdout.as_mut().ok_or_else(|| CoreError::WorkerRun {
                message: "the .gnr8 worker session is already closed".to_string(),
            })?;
            read_frame::<_, WorkerMessage>(stdout).and_then(Frame::<WorkerMessage>::into_message)
        };
        match result {
            Ok(message) => Ok(message),
            Err(err) => {
                self.invalidate_transport();
                Err(self.transport_error(&err.to_string()))
            }
        }
    }

    fn stderr_text(&self) -> String {
        self.stderr
            .lock()
            .map(|buffer| buffer.render())
            .unwrap_or_default()
    }

    fn transport_error(&self, detail: &str) -> CoreError {
        if self.watchdog.timed_out() {
            return CoreError::WorkerRun {
                message: format!(
                    "the .gnr8 worker exceeded its {} second budget and was stopped. Raise \
                     ${GNR8_WORKER_TIMEOUT_ENV} if a stage legitimately takes longer. Note that \
                     any process your stage started itself is not tracked by gnr8.",
                    self.watchdog.budget_secs()
                ),
            };
        }
        let stderr = self.stderr_text();
        CoreError::WorkerRun {
            message: if stderr.is_empty() {
                format!("the .gnr8 worker connection failed: {detail}")
            } else {
                format!("the .gnr8 worker connection failed: {detail}\nWorker stderr:\n{stderr}")
            },
        }
    }

    fn protocol_error(message: String) -> CoreError {
        CoreError::Protocol { message }
    }

    fn worker_error(&self, message: &str) -> CoreError {
        let stderr = self.stderr_text();
        CoreError::WorkerRun {
            message: if stderr.is_empty() {
                message.to_string()
            } else {
                format!("{message}\nWorker stderr:\n{stderr}")
            },
        }
    }

    /// Receive a graph reply after its request was transmitted, and rebuild the graph from what
    /// the worker changed.
    ///
    /// `in_flight` holds the exact vectors the worker is resolving against (moved from the sent
    /// graph with zero cloning). After resolving the reply, only the vectors named in `retain` are
    /// cloned into `self.held_graph`; untouched vectors record only their length.
    fn receive_graph(
        &mut self,
        in_flight: HeldGraph,
        retain: GraphRetainMask,
    ) -> Result<ApiGraph, CoreError> {
        match self.receive()? {
            WorkerMessage::Graph { graph } => {
                let graph = match graph.resolve_taking(in_flight) {
                    Ok(graph) => graph,
                    Err(err) => {
                        self.invalidate_transport();
                        return Err(Self::protocol_error(err.to_string()));
                    }
                };
                self.held_graph = HeldGraphState::from_graph(&graph, retain);
                Ok(graph)
            }
            WorkerMessage::Failed { message } => {
                let err = self.worker_error(&message);
                self.invalidate_transport();
                Err(err)
            }
            other => {
                self.invalidate_transport();
                Err(Self::protocol_error(format!(
                    "expected a graph from the .gnr8 worker, got {}",
                    message_name(&other)
                )))
            }
        }
    }

    /// Send a work request that carries an artifact set, and merge the worker's changes back into it.
    ///
    /// Neither side ships the whole set. The request describes it against the one the worker already
    /// holds, and the worker answers with what its run changed; the host merges those changes into
    /// the set it kept. `make_request` builds the frame from the patch so the two artifact-carrying
    /// requests share one path.
    fn expect_artifacts(
        &mut self,
        mut artifacts: Vec<Artifact>,
        make_request: impl FnOnce(Patched<Artifact>) -> HostMessage,
        retain_held: bool,
    ) -> Result<Vec<Artifact>, CoreError> {
        if self.held_artifacts_released {
            return Err(Self::protocol_error(
                "the .gnr8 worker session received an artifact stage after the final artifact stage"
                    .to_string(),
            ));
        }
        // Keep the sent set sorted and unique by path, matching the worker's `Artifacts`
        // invariant so `merge_artifact_changes` and subsequent patches cannot diverge.
        if !artifacts.windows(2).all(|pair| pair[0].path < pair[1].path) {
            artifacts.sort_by(|left, right| left.path.cmp(&right.path));
            if let Some(duplicate) = artifacts
                .windows(2)
                .find(|pair| pair[0].path == pair[1].path)
            {
                return Err(Self::protocol_error(format!(
                    "cannot send duplicate artifact path {:?} to the .gnr8 worker",
                    duplicate[0].path
                )));
            }
        }
        let (header_patch, fresh_indices) =
            patch_artifacts_without_text(&artifacts, &self.held_artifacts);
        let request = make_request(header_patch);
        let bodies: Vec<&str> = fresh_indices
            .iter()
            .map(|&idx| artifacts[idx].text.as_str())
            .collect();
        self.send_with_bodies(&request, &bodies)?;
        // Advance `self.held_artifacts` only after the frame was written so a pre-write frame
        // refusal (for example exceeding `MAX_FRAME_BYTES`) leaves host and worker synchronized.
        self.held_artifacts = artifacts;
        match self.receive()? {
            WorkerMessage::ArtifactChanges {
                changed,
                diagnostics,
            } => {
                self.stage_diagnostics.extend(diagnostics);
                let merged =
                    merge_artifact_changes(std::mem::take(&mut self.held_artifacts), changed);
                if retain_held {
                    self.held_artifacts.clone_from(&merged);
                } else {
                    self.held_artifacts_released = true;
                }
                Ok(merged)
            }
            WorkerMessage::Failed { message } => {
                let err = self.worker_error(&message);
                self.invalidate_transport();
                Err(err)
            }
            other => {
                self.invalidate_transport();
                Err(Self::protocol_error(format!(
                    "expected artifact changes from the .gnr8 worker, got {}",
                    message_name(&other)
                )))
            }
        }
    }
}

/// Tracks whether a frame write touched the underlying stream so pre-write framing refusals can
/// leave a reusable session open while partial or broken I/O writes close it permanently.
struct WriteTracker<'a, W> {
    inner: &'a mut W,
    wrote: bool,
}

impl<W: Write> Write for WriteTracker<'_, W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.wrote = true;
        self.inner.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.wrote = true;
        self.inner.flush()
    }
}

enum HeldArtifactPositions {
    One(usize),
    Many(Vec<usize>),
}

/// Build a header-only `Patched<Artifact>` (with empty `text` on `fresh` entries) alongside the
/// indices of fresh elements in `next`, so `write_frame_with_bodies` can borrow each fresh
/// artifact's text directly without cloning megabytes of generated source.
fn patch_artifacts_without_text(
    next: &[Artifact],
    held: &[Artifact],
) -> (Patched<Artifact>, Vec<usize>) {
    let strip_text = |artifact: &Artifact| Artifact {
        path: artifact.path.clone(),
        text: String::new(),
        producer: artifact.producer.clone(),
        ownership: artifact.ownership,
        rewrite_chain: artifact.rewrite_chain.clone(),
    };
    if held.is_empty() {
        let slots = vec![None; next.len()];
        let fresh = next.iter().map(strip_text).collect();
        let fresh_indices = (0..next.len()).collect();
        return (Patched { slots, fresh }, fresh_indices);
    }
    let mut positions: Option<std::collections::HashMap<&str, HeldArtifactPositions>> = None;
    let mut slots = Vec::with_capacity(next.len());
    let mut fresh = Vec::new();
    let mut fresh_indices = Vec::new();
    for (index, artifact) in next.iter().enumerate() {
        if held
            .get(index)
            .is_some_and(|peer| peer.path == artifact.path && peer == artifact)
        {
            slots.push(Some(index));
            continue;
        }
        let index_map = positions.get_or_insert_with(|| {
            let mut map: std::collections::HashMap<&str, HeldArtifactPositions> =
                std::collections::HashMap::with_capacity(held.len());
            for (pos, h) in held.iter().enumerate() {
                map.entry(h.path.as_str())
                    .and_modify(|existing| match existing {
                        HeldArtifactPositions::One(first) => {
                            *existing = HeldArtifactPositions::Many(vec![*first, pos]);
                        }
                        HeldArtifactPositions::Many(list) => list.push(pos),
                    })
                    .or_insert(HeldArtifactPositions::One(pos));
            }
            map
        });
        let reused = index_map
            .get(artifact.path.as_str())
            .and_then(|entry| match entry {
                HeldArtifactPositions::One(pos) => held
                    .get(*pos)
                    .is_some_and(|peer| peer == artifact)
                    .then_some(*pos),
                HeldArtifactPositions::Many(candidates) => candidates
                    .iter()
                    .copied()
                    .find(|&pos| held.get(pos).is_some_and(|peer| peer == artifact)),
            });
        if reused.is_none() {
            fresh.push(strip_text(artifact));
            fresh_indices.push(index);
        }
        slots.push(reused);
    }
    (Patched { slots, fresh }, fresh_indices)
}

/// Fold the worker's changes into the artifact set the host sent, keeping it sorted by path.
///
/// Both sides are sorted by path and a change is either a new path or a replacement for an existing
/// one, so one merge walk rebuilds the finished set.
fn merge_artifact_changes(sent: Vec<Artifact>, changed: Vec<Artifact>) -> Vec<Artifact> {
    if changed.is_empty() {
        return sent;
    }
    let mut merged = Vec::with_capacity(sent.len() + changed.len());
    let mut sent = sent.into_iter().peekable();
    for change in changed {
        while sent.peek().is_some_and(|held| held.path < change.path) {
            if let Some(held) = sent.next() {
                merged.push(held);
            }
        }
        if sent.peek().is_some_and(|held| held.path == change.path) {
            sent.next();
        }
        merged.push(change);
    }
    merged.extend(sent);
    merged
}

impl Drop for WorkerSession {
    fn drop(&mut self) {
        if !self.finished {
            self.finish();
        }
    }
}

impl StageRunner for WorkerSession {
    fn load_source(&mut self, index: usize) -> Result<ApiGraph, CoreError> {
        self.held_graph.require_exact()?;
        self.send(HostMessage::LoadSource { index })?;
        let in_flight = std::mem::take(&mut self.held_graph).into_held_graph()?;
        self.receive_graph(in_flight, GraphRetainMask::ALL)
    }

    fn apply_transforms(
        &mut self,
        indices: &[usize],
        graph: ApiGraph,
    ) -> Result<ApiGraph, CoreError> {
        SessionRunner::apply_transforms_retaining(self, indices, graph, GraphRetainMask::ALL)
    }

    fn freeze_graph(&mut self, graph: &mut ApiGraph) -> Result<(), CoreError> {
        let patch = self.held_graph.patch_graph(graph)?;
        self.send(HostMessage::FreezeGraph { graph: patch })?;
        // The frozen graph ends the transform phase: no further graph crosses, so both sides drop
        // what they held on this same frame instead of keeping a copy alive for a frame that never
        // comes.
        self.held_graph = HeldGraphState::default();
        match self.receive()? {
            WorkerMessage::Done => Ok(()),
            WorkerMessage::Failed { message } => {
                let err = self.worker_error(&message);
                self.invalidate_transport();
                Err(err)
            }
            other => {
                self.invalidate_transport();
                Err(Self::protocol_error(format!(
                    "the .gnr8 worker answered the frozen graph with {}",
                    message_name(&other)
                )))
            }
        }
    }

    fn generate_targets(
        &mut self,
        indices: &[usize],
        artifacts: Vec<Artifact>,
    ) -> Result<Vec<Artifact>, CoreError> {
        let indices = indices.to_vec();
        self.expect_artifacts(
            artifacts,
            |artifacts| HostMessage::GenerateTargets { indices, artifacts },
            true,
        )
    }

    fn run_posts(
        &mut self,
        indices: &[usize],
        artifacts: Vec<Artifact>,
    ) -> Result<Vec<Artifact>, CoreError> {
        let indices = indices.to_vec();
        self.expect_artifacts(
            artifacts,
            |artifacts| HostMessage::RunPosts { indices, artifacts },
            true,
        )
    }

    fn take_stage_diagnostics(&mut self) -> Vec<Diagnostic> {
        std::mem::take(&mut self.stage_diagnostics)
    }
}

impl SessionRunner for WorkerSession {
    fn apply_transforms_retaining(
        &mut self,
        indices: &[usize],
        mut graph: ApiGraph,
        retain: GraphRetainMask,
    ) -> Result<ApiGraph, CoreError> {
        let patch = self.held_graph.patch_graph(&mut graph)?;
        self.send(HostMessage::ApplyTransforms {
            indices: indices.to_vec(),
            graph: patch,
        })?;
        self.held_graph = HeldGraphState::default();
        // The worker holds this graph the moment the frame is written, and the caller is done with
        // it, so its vectors are moved into `in_flight` rather than copied.
        let in_flight = HeldGraph::taken_from(graph);
        self.receive_graph(in_flight, retain)
    }

    fn generate_final_targets(
        &mut self,
        indices: &[usize],
        artifacts: Vec<Artifact>,
    ) -> Result<Vec<Artifact>, CoreError> {
        let indices = indices.to_vec();
        self.expect_artifacts(
            artifacts,
            |artifacts| HostMessage::GenerateTargets { indices, artifacts },
            false,
        )
    }

    fn run_final_posts(
        &mut self,
        indices: &[usize],
        artifacts: Vec<Artifact>,
    ) -> Result<Vec<Artifact>, CoreError> {
        let indices = indices.to_vec();
        self.expect_artifacts(
            artifacts,
            |artifacts| HostMessage::RunPosts { indices, artifacts },
            false,
        )
    }
}

fn message_name(message: &WorkerMessage) -> &'static str {
    match message {
        WorkerMessage::Ready { .. } => "a handshake",
        WorkerMessage::Graph { .. } => "a graph",
        WorkerMessage::ArtifactChanges { .. } => "artifact changes",
        WorkerMessage::Done => "a shutdown acknowledgement",
        WorkerMessage::Failed { .. } => "a failure",
    }
}

/// Ask the kernel to buffer up to [`PIPE_BYTES`] of one of the session's pipes.
///
/// A frame is a megabyte on a large project and a default pipe holds 64 KiB of it, so the two
/// processes hand it over in sixteen fill-and-drain rounds, each one a wait on the other side. On
/// the 332-artifact project that was 5.8ms of a warm run against 1.9ms with the whole frame in
/// flight at once.
///
/// It is a hint, not a requirement: a kernel that refuses, a tightened `fs.pipe-max-size`, or a
/// platform without the knob leaves the protocol exactly as correct and only as fast as the default
/// buffer allows.
#[cfg(target_os = "linux")]
fn widen_pipe(pipe: &impl std::os::fd::AsFd) {
    let _ = rustix::pipe::fcntl_setpipe_size(pipe, PIPE_BYTES);
}

#[cfg(not(target_os = "linux"))]
fn widen_pipe<T>(_pipe: &T) {}

/// Read the worker's stderr to EOF, keeping at most [`STDERR_CAPTURE_BYTES`].
///
/// The rest is read and dropped rather than left unread, so a chatty worker cannot deadlock on a
/// full pipe.
fn drain_stderr(mut stream: std::process::ChildStderr, buffer: &Arc<Mutex<StderrBuffer>>) {
    let mut chunk = [0u8; 8192];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(read) => {
                let Ok(mut buffer) = buffer.lock() else {
                    return;
                };
                let room = STDERR_CAPTURE_BYTES.saturating_sub(buffer.bytes.len());
                if room == 0 {
                    buffer.truncated = true;
                } else {
                    let take = room.min(read);
                    buffer.bytes.extend_from_slice(&chunk[..take]);
                    if take < read {
                        buffer.truncated = true;
                    }
                }
            }
        }
    }
}

/// One complete pipeline run plus how its worker was obtained.
#[derive(Debug, Clone)]
pub struct PipelineRun {
    /// What the pipeline produced.
    pub outcome: crate::pipeline::PipelineOutcome,
    /// How this run obtained the worker binary it ran.
    pub worker_origin: WorkerOrigin,
    /// The stage plan the run executed.
    pub plan: StagePlan,
}

/// One graph-only pipeline run plus how its worker was obtained.
#[derive(Debug, Clone)]
pub struct GraphPipelineRun {
    /// The projected graph, diagnostics, and timings produced before target emission.
    pub outcome: crate::pipeline::GraphOutcome,
    /// How this run obtained the worker binary it ran.
    pub worker_origin: WorkerOrigin,
    /// The stage plan the run executed.
    pub plan: StagePlan,
}

/// Run a complete generation for `project_root`: build/start the worker, run the plan, stop.
///
/// # Errors
///
/// Propagates workspace, build, protocol, and stage failures.
pub fn run_pipeline(
    project_root: &std::path::Path,
    policy: WorkerPolicy,
    store: Option<&Store>,
) -> Result<PipelineRun, CoreError> {
    run_pipeline_with_options(
        project_root,
        policy,
        store,
        crate::pipeline::RunOptions::all(),
    )
}

/// Run a complete generation for `project_root` with caller-chosen post-emission planning options.
///
/// # Errors
///
/// Propagates workspace, build, protocol, and stage failures.
pub fn run_pipeline_with_options(
    project_root: &std::path::Path,
    policy: WorkerPolicy,
    store: Option<&Store>,
    options: crate::pipeline::RunOptions,
) -> Result<PipelineRun, CoreError> {
    let worker_start = Instant::now();
    let mut session = WorkerSession::start(project_root, policy, store)?;
    let worker_elapsed = worker_start.elapsed();
    let plan = session.plan().clone();
    let worker_origin = session.worker_origin();
    let cx = Cx::new(project_root.to_path_buf());
    let mut outcome =
        crate::pipeline::run_with_options_terminal(&plan, &cx, &mut session, store, options)?;
    let shutdown_start = Instant::now();
    session.shutdown()?;
    outcome.timings.worker = worker_elapsed;
    outcome.timings.worker_shutdown = shutdown_start.elapsed();
    Ok(PipelineRun {
        outcome,
        worker_origin,
        plan,
    })
}

/// Run a project's pipeline through generation projection and comparison-identity validation,
/// skipping target emission and post-processors (`gnr8 changes --graph-only`).
///
/// # Errors
///
/// Propagates workspace, build, protocol, stage, projection, and graph validation failures.
pub fn run_graph_pipeline(
    project_root: &std::path::Path,
    policy: WorkerPolicy,
    store: Option<&Store>,
) -> Result<GraphPipelineRun, CoreError> {
    let worker_start = Instant::now();
    let mut session = WorkerSession::start(project_root, policy, store)?;
    let worker_elapsed = worker_start.elapsed();
    let plan = session.plan().clone();
    let worker_origin = session.worker_origin();
    let cx = Cx::new(project_root.to_path_buf());
    let mut outcome = crate::pipeline::run_graph_only_terminal(&plan, &cx, &mut session, store)?;
    let shutdown_start = Instant::now();
    session.shutdown()?;
    outcome.timings.worker = worker_elapsed;
    outcome.timings.worker_shutdown = shutdown_start.elapsed();
    Ok(GraphPipelineRun {
        outcome,
        worker_origin,
        plan,
    })
}

/// Run a project's pipeline through transforms only and return the graph (`gnr8 inspect`).
///
/// # Errors
///
/// Propagates workspace, build, protocol, and stage failures.
pub fn inspect_pipeline(
    project_root: &std::path::Path,
    policy: WorkerPolicy,
    store: Option<&Store>,
) -> Result<ApiGraph, CoreError> {
    let mut session = WorkerSession::start(project_root, policy, store)?;
    let plan = session.plan().clone();
    let cx = Cx::new(project_root.to_path_buf());
    let graph = crate::pipeline::build_ir_terminal(&plan, &cx, &mut session, store)?;
    session.shutdown()?;
    Ok(graph)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::{merge_artifact_changes, StderrBuffer, STDERR_CAPTURE_BYTES};
    use crate::sdk::Artifact;

    fn artifact(path: &str, text: &str) -> Artifact {
        Artifact::new(path, text)
    }

    /// Merging a reply must rebuild exactly the set the worker finished with.
    #[test]
    fn changes_replace_by_path_and_new_paths_land_in_order() {
        let sent = vec![
            artifact("a.txt", "a"),
            artifact("c.txt", "c"),
            artifact("e.txt", "e"),
        ];
        let changed = vec![
            artifact("b.txt", "new-b"),
            artifact("c.txt", "rewritten-c"),
            artifact("f.txt", "new-f"),
        ];
        let merged = merge_artifact_changes(sent, changed);
        let rendered: Vec<(&str, &str)> = merged
            .iter()
            .map(|item| (item.path.as_str(), item.text.as_str()))
            .collect();
        assert_eq!(
            rendered,
            vec![
                ("a.txt", "a"),
                ("b.txt", "new-b"),
                ("c.txt", "rewritten-c"),
                ("e.txt", "e"),
                ("f.txt", "new-f"),
            ]
        );
    }

    #[test]
    fn an_empty_reply_leaves_the_sent_set_alone() {
        let sent = vec![artifact("a.txt", "a"), artifact("b.txt", "b")];
        assert_eq!(merge_artifact_changes(sent.clone(), Vec::new()), sent);
    }

    #[test]
    fn captured_stderr_is_bounded_and_says_so() {
        let mut buffer = StderrBuffer::default();
        buffer.bytes.extend(std::iter::repeat_n(b'x', 16));
        assert_eq!(buffer.render(), "x".repeat(16));
        buffer.truncated = true;
        let rendered = buffer.render();
        assert!(rendered.starts_with(&"x".repeat(16)));
        assert!(rendered.contains(&STDERR_CAPTURE_BYTES.to_string()));
    }

    #[test]
    fn held_graph_state_unchanged_emits_zero_fresh_and_guards_length() {
        use super::{GraphRetainMask, HeldGraphState};
        use crate::graph::{ApiGraph, Schema, SourceSpan};

        let mut graph = ApiGraph {
            schemas: vec![Schema {
                id: "pkg.Item".to_string(),
                name: "Item".to_string(),
                body: gnr8::facts::Type::Primitive(gnr8::facts::Prim::String),
                enum_source_order: Vec::new(),
                provenance: SourceSpan {
                    file: "item.go".to_string(),
                    start_line: 1,
                    end_line: 2,
                },
            }],
            ..ApiGraph::default()
        };
        let state = HeldGraphState::from_graph(&graph, GraphRetainMask::NONE);
        let patch = state.patch_graph(&mut graph).unwrap();
        assert_eq!(patch.schemas.slots, vec![Some(0)]);
        assert!(
            patch.schemas.fresh.is_empty(),
            "unchanged schemas must carry no fresh elements"
        );

        graph.schemas.clear();
        let err = state
            .patch_graph(&mut graph)
            .expect_err("length mismatch across read-only span must error");
        assert!(err.to_string().contains("length changed"), "{err}");
    }

    #[test]
    fn patch_artifacts_without_text_matches_owned_patched_of() {
        use super::patch_artifacts_without_text;
        use gnr8::protocol::Patched;

        let held = vec![
            artifact("a.txt", "alpha"),
            artifact("b.txt", "beta-1"),
            artifact("b.txt", "beta-2"),
            artifact("c.txt", "gamma"),
        ];
        let next = vec![
            artifact("a.txt", "alpha"),
            artifact("b.txt", "beta-2"),
            artifact("b.txt", "beta-edited"),
            artifact("d.txt", "delta"),
        ];

        let expected = Patched::of(&next, &held, |a| a.path.as_str());
        let (mut stripped, fresh_indices) = patch_artifacts_without_text(&next, &held);
        assert_eq!(stripped.slots, expected.slots);
        assert_eq!(fresh_indices.len(), expected.fresh.len());
        for (entry, &idx) in stripped.fresh.iter_mut().zip(&fresh_indices) {
            assert_eq!(entry.text, "");
            entry.text = next[idx].text.clone();
        }
        assert_eq!(stripped.fresh, expected.fresh);
        assert_eq!(stripped.resolve(&held).unwrap(), next);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn public_load_source_twice_and_build_ir_followed_by_mutation_and_freeze_graph_succeed() {
        use super::{run_pipeline_with_options, WorkerPolicy, WorkerSession};
        use crate::pipeline::{build_ir, run_with_options, RunOptions, StageRunner};
        use crate::sdk::Cx;
        use gnr8::protocol::MAX_FRAME_BYTES;
        use std::path::PathBuf;
        use std::time::{SystemTime, UNIX_EPOCH};

        struct TempDirGuard(PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let sdk_dir = std::fs::canonicalize(concat!(env!("CARGO_MANIFEST_DIR"), "/../gnr8-sdk"))
            .expect("resolve gnr8-sdk path");
        let sdk_path_toml = toml::Value::String(sdk_dir.to_string_lossy().into_owned()).to_string();
        let root_guard = TempDirGuard(std::env::temp_dir().join(format!(
            "gnr8-worker-reuse-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        )));
        let root = root_guard.0.clone();
        std::fs::create_dir_all(root.join(".gnr8/src")).unwrap();
        std::fs::write(
            root.join(".gnr8/Cargo.toml"),
            format!(
                "[package]\nname = \"worker-reuse-test\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ngnr8 = {{ path = {sdk_path_toml} }}\n\n[workspace]\n"
            ),
        )
        .unwrap();
        std::fs::write(
            root.join(".gnr8/src/main.rs"),
            r#"use gnr8::facts::{Prim, Type};
use gnr8::graph::{ApiGraph, Operation, Schema, SourceSpan};
use gnr8::sdk::prelude::*;

struct FixedSource;
impl Source for FixedSource {
    fn load(&self, _cx: &Cx) -> Result<ApiGraph, Error> {
        Ok(ApiGraph {
            operations: vec![Operation {
                id: "getItem".to_string(),
                method: "GET".to_string(),
                path: "/items".to_string(),
                handler: "GetItem".to_string(),
                summary: Some("initial summary".to_string()),
                description: None,
                group: None,
                middleware: Vec::new(),
                params: Vec::new(),
                request_body: None,
                request_body_required: true,
                request_body_content_type: None,
                request_body_variants: Vec::new(),
                responses: Vec::new(),
                security: Vec::new(),
                security_overrides_global: false,
                provenance: SourceSpan {
                    file: "routes.go".to_string(),
                    start_line: 1,
                    end_line: 2,
                },
            }],
            schemas: vec![Schema {
                id: "pkg.Item".to_string(),
                name: "Item".to_string(),
                body: Type::Primitive(Prim::String),
                enum_source_order: Vec::new(),
                provenance: SourceSpan {
                    file: "item.go".to_string(),
                    start_line: 1,
                    end_line: 2,
                },
            }],
            ..ApiGraph::default()
        })
    }
}

struct TagSummary;
impl Transform for TagSummary {
    fn apply(&self, ir: &mut ApiGraph, _cx: &Cx) -> Result<(), Error> {
        for op in &mut ir.operations {
            op.summary = Some("after custom transform".to_string());
        }
        Ok(())
    }
}

struct AppendTransformMeta;
impl Transform for AppendTransformMeta {
    fn apply(&self, ir: &mut ApiGraph, _cx: &Cx) -> Result<(), Error> {
        let meta = format!(
            "{}|{}|{}|{}",
            ir.base_path,
            ir.title,
            ir.operations[0].group.as_deref().unwrap_or(""),
            ir.operations[0].security.join(","),
        );
        ir.operations[0].description = Some(meta);
        Ok(())
    }
}

struct DumpFrozen;
impl Target for DumpFrozen {
    fn output_anchors(&self) -> Vec<String> {
        vec!["frozen.txt".to_string()]
    }

    fn generate(&self, ir: &ApiGraph, out: &mut Artifacts, _cx: &Cx) -> Result<(), Error> {
        let summary = ir.operations[0].summary.as_deref().unwrap_or("");
        let schema_name = ir.schemas[0].name.as_str();
        let desc = ir.operations[0].description.as_deref().unwrap_or("");
        if desc.is_empty() {
            out.create("frozen.txt", format!("{summary}|{schema_name}"))?;
        } else {
            out.create("frozen.txt", format!("{summary}|{schema_name}|{desc}"))?;
        }
        Ok(())
    }
}

struct StampFirst;
impl PostProcess for StampFirst {
    fn run(&self, out: &mut Artifacts, _cx: &Cx) -> Result<(), Error> {
        if let Some(first) = out.files().first().map(|a| a.path.clone()) {
            out.rewrite(first, |prev| format!("{prev}// stamped\n"))?;
        }
        Ok(())
    }
}

fn main() -> std::process::ExitCode {
    gnr8::worker::run(
        Pipeline::new()
            .source(Custom(FixedSource))
            .transform(Custom(TagSummary))
            .transform(SetBasePath::new("/api"))
            .transform(SetTitle::new("Reuse API"))
            .transform(ConfigureSdkRuntime::new())
            .transform(ApplySecurity::bearer("GlobalBearer"))
            .transform(GroupOperations::new().by_path_prefix("/items", "catalog"))
            .transform(ApplySecurity::bearer("ScopedBearer").when_path_prefix("/items"))
            .transform(Custom(AppendTransformMeta))
            .target(Custom(DumpFrozen))
            .post(Custom(StampFirst)),
    )
}
"#,
        )
        .unwrap();

        let mut session = WorkerSession::start(&root, WorkerPolicy::default(), None)
            .expect("start reusable worker session");
        let plan = session.plan().clone();
        let cx = Cx::new(root.clone());

        // (a) Calling public `load_source` twice with an unchanged nonempty custom source must
        // keep host and worker held graphs aligned and return identical graphs.
        let loaded1 = session.load_source(0).expect("first load_source");
        let loaded2 = session
            .load_source(0)
            .expect("second load_source on unchanged nonempty source must succeed");
        assert_eq!(loaded1, loaded2);
        assert_eq!(loaded1.operations.len(), 1);
        assert_eq!(loaded1.schemas.len(), 1);

        // (b) Rejected oversized `apply_transforms` and `freeze_graph` must leave host and worker
        // held graphs synchronized so subsequent calls on the same session succeed cleanly.
        let mut oversized = loaded2.clone();
        oversized.title = "x".repeat(MAX_FRAME_BYTES);
        let err = session
            .apply_transforms(&[0], oversized.clone())
            .expect_err("oversized apply_transforms must be refused");
        assert!(err.to_string().contains("refusing to send"), "{err}");
        let after_refused_transform = session
            .load_source(0)
            .expect("load_source after refused oversized apply_transforms must succeed");
        assert_eq!(after_refused_transform, loaded1);

        let err = session
            .freeze_graph(&mut oversized)
            .expect_err("oversized freeze_graph must be refused");
        assert!(err.to_string().contains("refusing to send"), "{err}");
        let after_refused_freeze = session
            .load_source(0)
            .expect("load_source after refused oversized freeze_graph must succeed");
        assert_eq!(after_refused_freeze, loaded1);

        // (c) Calling public `build_ir` (even when no custom target exists in the plan we pass!)
        // must retain exact `HeldGraph` state so a subsequent host mutation + manual `freeze_graph`
        // transmits the actual mutated graph to the worker instead of silently eliding it.
        let mut build_ir_plan = plan.clone();
        build_ir_plan.transforms.truncate(1);
        build_ir_plan.targets.clear();
        let mut ir = build_ir(&build_ir_plan, &cx, &mut session, None).expect("public build_ir");
        assert_eq!(
            ir.operations[0].summary.as_deref(),
            Some("after custom transform")
        );
        ir.operations[0].summary = Some("mutated after build_ir".to_string());
        ir.schemas[0].name = "MutatedItem".to_string();

        session
            .freeze_graph(&mut ir)
            .expect("manual freeze_graph after build_ir + mutation");
        let artifacts = session
            .generate_targets(&[0], Vec::new())
            .expect("custom target reads frozen mutated graph");
        let dumped = artifacts
            .iter()
            .find(|a| a.path == "frozen.txt")
            .expect("frozen.txt emitted");
        assert_eq!(
            dumped.text, "mutated after build_ir|MutatedItem",
            "worker must observe host-side mutations applied after public build_ir"
        );

        // (d) Rejected oversized `run_posts` must not advance `held_artifacts`, and unsorted
        // inputs stay synchronized while duplicate paths are rejected before sending.
        let posted1 = session
            .run_posts(&[0], vec![artifact("a.txt", "one")])
            .expect("first run_posts");
        assert_eq!(posted1[0].text, "one// stamped\n");
        let err = session
            .run_posts(
                &[0],
                vec![
                    artifact("a.txt", "two"),
                    artifact("huge.txt", &"y".repeat(MAX_FRAME_BYTES + 1)),
                ],
            )
            .expect_err("oversized run_posts must be refused");
        assert!(err.to_string().contains("refusing to send"), "{err}");
        let posted2 = session
            .run_posts(&[0], vec![artifact("a.txt", "two")])
            .expect("run_posts retry after oversized refusal must observe updated text");
        assert_eq!(posted2[0].text, "two// stamped\n");

        let unsorted_posted = session
            .run_posts(
                &[0],
                vec![artifact("z.txt", "zed"), artifact("a.txt", "alpha")],
            )
            .expect("unsorted run_posts stays sorted and synchronized");
        assert_eq!(
            unsorted_posted
                .iter()
                .map(|a| (a.path.as_str(), a.text.as_str()))
                .collect::<Vec<_>>(),
            vec![("a.txt", "alpha// stamped\n"), ("z.txt", "zed")]
        );
        let dup_err = session
            .run_posts(
                &[0],
                vec![artifact("a.txt", "first"), artifact("a.txt", "second")],
            )
            .expect_err("duplicate artifact paths must be refused");
        assert!(
            dup_err.to_string().contains("duplicate artifact path"),
            "{dup_err}"
        );

        // (e) Calling public `build_ir` with an intervening built-in transform between two custom
        // spans that fails must NEVER leave `WorkerSession` in partial length-only state: the
        // session stays exact so subsequent `load_source` and `apply_transforms` calls succeed.
        let mut failing_plan = plan.clone();
        failing_plan.targets.clear();
        failing_plan.transforms = vec![
            gnr8::sdk::stage::PlanStage::Custom {
                index: 0,
                label: "TagSummary".to_string(),
                output_anchors: Vec::new(),
                readiness_targets: Vec::new(),
            },
            gnr8::sdk::stage::PlanStage::Builtin(gnr8::sdk::BuiltinTransform::SetBasePath(
                gnr8::sdk::prelude::SetBasePath::new("relative-missing-leading-slash"),
            )),
            gnr8::sdk::stage::PlanStage::Custom {
                index: 0,
                label: "TagSummary".to_string(),
                output_anchors: Vec::new(),
                readiness_targets: Vec::new(),
            },
        ];
        let err = build_ir(&failing_plan, &cx, &mut session, None)
            .expect_err("intervening SetBasePath with invalid path must fail");
        assert!(err.to_string().contains("base path"), "{err}");
        let reloaded = session
            .load_source(0)
            .expect("load_source after failed public build_ir must succeed with exact held state");
        assert_eq!(
            reloaded.operations[0].summary.as_deref(),
            Some("initial summary")
        );
        let mut after_err = reloaded;
        after_err.schemas[0].name = "PostFailureItem".to_string();
        let transformed = session
            .apply_transforms(&[0], after_err)
            .expect("apply_transforms after failed public build_ir must succeed");
        assert_eq!(transformed.schemas[0].name, "PostFailureItem");
        assert_eq!(
            transformed.operations[0].summary.as_deref(),
            Some("after custom transform")
        );

        // (f) Full terminal one-shot `run_pipeline_with_options` (exercising read-only + mutating
        // built-in spans between custom transforms and final custom target/post release) must
        // match public `run_with_options` on a reused session byte for byte.
        let public_outcome = run_with_options(&plan, &cx, &mut session, None, RunOptions::none())
            .expect("public run_with_options over multi-span plan");
        session.shutdown().expect("shutdown worker session");

        let terminal_run =
            run_pipeline_with_options(&root, WorkerPolicy::default(), None, RunOptions::none())
                .expect("terminal run_pipeline_with_options over multi-span plan");
        assert_eq!(terminal_run.outcome.graph, public_outcome.graph);
        assert_eq!(terminal_run.outcome.artifacts, public_outcome.artifacts);
        assert_eq!(terminal_run.outcome.diagnostics, public_outcome.diagnostics);
        let frozen = terminal_run
            .outcome
            .artifacts
            .iter()
            .find(|a| a.path == "frozen.txt")
            .expect("frozen.txt emitted in terminal run");
        assert_eq!(
            frozen.text,
            "after custom transform|Item|/api|Reuse API|catalog|ScopedBearer// stamped\n"
        );
    }
}
