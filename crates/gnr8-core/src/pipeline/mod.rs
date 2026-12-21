//! Host-side pipeline execution: run a [`StagePlan`] in order, natively where possible.
//!
//! The host owns the pipeline. It executes every built-in declaration itself — it already links the
//! extractors, the `OpenAPI` lowering and the SDK emitters — and calls back into the project's worker
//! only for the stages the user wrote. That callback is expressed as [`StageRunner`], so the
//! ordering logic here is tested without a process, and the real implementation
//! ([`crate::worker::WorkerSession`]) is only responsible for the wire.
//!
//! Stage order is composition order. A pipeline with no custom stages never sends a work frame.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gnr8::sdk::stage::PlanStage;

use crate::graph::direction::SchemaAdjacency;
use crate::graph::{ApiGraph, Diagnostic};
use crate::sdk::{
    builtins, validate_artifact_paths, Artifact, Artifacts, BuiltinTarget, Cx, ReadinessTarget,
    StagePlan,
};
use crate::store::Store;
use crate::verify::ContractTestSuite;
use crate::CoreError;

mod emission;

/// Which large graph vectors may be mutated on the host before the next worker graph crossing.
///
/// A runner that retains copies of the worker's held vectors to diff future requests only needs to
/// clone a vector when a subsequent host stage can mutate it; vectors that stay untouched cross as
/// `Patched::unchanged(len)` with zero clones and zero element-wise comparisons.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct GraphRetainMask {
    /// Whether `graph.operations` may be mutated before the next crossing.
    pub(crate) operations: bool,
    /// Whether `graph.schemas` may be mutated before the next crossing.
    pub(crate) schemas: bool,
    /// Whether `graph.diagnostics` may be mutated before the next crossing.
    pub(crate) diagnostics: bool,
}

impl GraphRetainMask {
    /// Retain none of the three large vectors (no later graph crossing or all intervening stages
    /// leave them untouched).
    pub(crate) const NONE: Self = Self {
        operations: false,
        schemas: false,
        diagnostics: false,
    };
    /// Retain all three large vectors.
    pub(crate) const ALL: Self = Self {
        operations: true,
        schemas: true,
        diagnostics: true,
    };

    const fn union(self, other: Self) -> Self {
        Self {
            operations: self.operations || other.operations,
            schemas: self.schemas || other.schemas,
            diagnostics: self.diagnostics || other.diagnostics,
        }
    }
}

/// The worker-side half of a pipeline run: whatever executes the user's own stages.
pub trait StageRunner {
    /// Run the custom source at `index`.
    ///
    /// # Errors
    ///
    /// Returns the worker's typed failure.
    fn load_source(&mut self, index: usize) -> Result<ApiGraph, CoreError>;

    /// Run the custom transforms at `indices`, in order, over `graph`.
    ///
    /// # Errors
    ///
    /// Returns the worker's typed failure.
    fn apply_transforms(
        &mut self,
        indices: &[usize],
        graph: ApiGraph,
    ) -> Result<ApiGraph, CoreError>;

    /// Hand over the frozen graph every target runs against, before the first target run.
    ///
    /// Taken by unique reference because a runner that ships it across a process boundary describes
    /// it against what the worker already holds, and lifting its two large vectors out of the way to
    /// do that is cheaper than copying them. The graph is left exactly as it was found.
    ///
    /// # Errors
    ///
    /// Returns the worker's typed failure.
    fn freeze_graph(&mut self, graph: &mut ApiGraph) -> Result<(), CoreError>;

    /// Run the custom targets at `indices`, in order, given the artifacts produced so far.
    ///
    /// # Errors
    ///
    /// Returns the worker's typed failure.
    fn generate_targets(
        &mut self,
        indices: &[usize],
        artifacts: Vec<Artifact>,
    ) -> Result<Vec<Artifact>, CoreError>;

    /// Run the custom post-processors at `indices`, in order, over `artifacts`.
    ///
    /// # Errors
    ///
    /// Returns the worker's typed failure.
    fn run_posts(
        &mut self,
        indices: &[usize],
        artifacts: Vec<Artifact>,
    ) -> Result<Vec<Artifact>, CoreError>;

    /// Diagnostics the runner's stages raised, taken once.
    ///
    /// Defaulted to empty so a runner that cannot raise one — every in-process test double — says
    /// nothing rather than restating it.
    fn take_stage_diagnostics(&mut self) -> Vec<Diagnostic> {
        Vec::new()
    }
}

/// Crate-internal extension of [`StageRunner`] for one-shot owned sessions that immediately shut
/// down after the pipeline finishes.
///
/// Public callers that retain a reusable [`StageRunner`] never reach these methods, so they always
/// keep exact host-side snapshots even when an intervening built-in transform errors.
pub(crate) trait SessionRunner: StageRunner {
    fn apply_transforms_retaining(
        &mut self,
        indices: &[usize],
        graph: ApiGraph,
        _retain: GraphRetainMask,
    ) -> Result<ApiGraph, CoreError> {
        self.apply_transforms(indices, graph)
    }

    fn generate_final_targets(
        &mut self,
        indices: &[usize],
        artifacts: Vec<Artifact>,
    ) -> Result<Vec<Artifact>, CoreError> {
        self.generate_targets(indices, artifacts)
    }

    fn run_final_posts(
        &mut self,
        indices: &[usize],
        artifacts: Vec<Artifact>,
    ) -> Result<Vec<Artifact>, CoreError> {
        self.run_posts(indices, artifacts)
    }
}

struct PublicRunner<'a>(&'a mut dyn StageRunner);

impl StageRunner for PublicRunner<'_> {
    fn load_source(&mut self, index: usize) -> Result<ApiGraph, CoreError> {
        self.0.load_source(index)
    }

    fn apply_transforms(
        &mut self,
        indices: &[usize],
        graph: ApiGraph,
    ) -> Result<ApiGraph, CoreError> {
        self.0.apply_transforms(indices, graph)
    }

    fn freeze_graph(&mut self, graph: &mut ApiGraph) -> Result<(), CoreError> {
        self.0.freeze_graph(graph)
    }

    fn generate_targets(
        &mut self,
        indices: &[usize],
        artifacts: Vec<Artifact>,
    ) -> Result<Vec<Artifact>, CoreError> {
        self.0.generate_targets(indices, artifacts)
    }

    fn run_posts(
        &mut self,
        indices: &[usize],
        artifacts: Vec<Artifact>,
    ) -> Result<Vec<Artifact>, CoreError> {
        self.0.run_posts(indices, artifacts)
    }

    fn take_stage_diagnostics(&mut self) -> Vec<Diagnostic> {
        self.0.take_stage_diagnostics()
    }
}

impl SessionRunner for PublicRunner<'_> {}

/// One contiguous span of a plan's stages that runs in one place.
///
/// The host runs built-ins itself and asks the worker for the user's own stages, so a plan reads as
/// alternating spans. Grouping them is what makes the graph — or the whole artifact set — cross the
/// process boundary once per SPAN rather than once per stage.
#[derive(Debug)]
enum StageSpan<'a, B> {
    /// One built-in stage, with its position in the plan's stage vector.
    Builtin(usize, &'a B),
    /// A run of consecutive custom stages, by their position in the pipeline's custom vector.
    Custom(Vec<usize>),
}

/// Split `stages` into the spans [`StageSpan`] describes, preserving composition order.
fn stage_spans<B>(stages: &[PlanStage<B>]) -> Vec<StageSpan<'_, B>> {
    let mut spans: Vec<StageSpan<'_, B>> = Vec::new();
    for (position, stage) in stages.iter().enumerate() {
        match stage {
            PlanStage::Builtin(spec) => spans.push(StageSpan::Builtin(position, spec)),
            PlanStage::Custom { index, .. } => match spans.last_mut() {
                Some(StageSpan::Custom(indices)) => indices.push(*index),
                _ => spans.push(StageSpan::Custom(vec![*index])),
            },
        }
    }
    spans
}

/// A [`StageRunner`] for a plan that declares no custom stages.
///
/// Not a fallback: a plan either has custom stages, in which case a real worker session serves them,
/// or it has none, in which case any call here is a plan/host disagreement and says so.
pub struct NoCustomStages;

impl StageRunner for NoCustomStages {
    fn load_source(&mut self, index: usize) -> Result<ApiGraph, CoreError> {
        Err(no_custom_stage("source", index))
    }

    fn apply_transforms(
        &mut self,
        indices: &[usize],
        _graph: ApiGraph,
    ) -> Result<ApiGraph, CoreError> {
        Err(no_custom_span("transform", indices))
    }

    fn freeze_graph(&mut self, _graph: &mut ApiGraph) -> Result<(), CoreError> {
        Err(no_custom_span("target", &[]))
    }

    fn generate_targets(
        &mut self,
        indices: &[usize],
        _artifacts: Vec<Artifact>,
    ) -> Result<Vec<Artifact>, CoreError> {
        Err(no_custom_span("target", indices))
    }

    fn run_posts(
        &mut self,
        indices: &[usize],
        _artifacts: Vec<Artifact>,
    ) -> Result<Vec<Artifact>, CoreError> {
        Err(no_custom_span("post-process", indices))
    }
}

fn no_custom_stage(kind: &str, index: usize) -> CoreError {
    CoreError::Protocol {
        message: format!(
            "the plan declares no custom {kind} at position {index}, but the host tried to run one"
        ),
    }
}

fn no_custom_span(kind: &str, indices: &[usize]) -> CoreError {
    no_custom_stage(kind, indices.first().copied().unwrap_or_default())
}

/// Optional post-emission planning work a pipeline caller may request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunOptions {
    /// Plan contract-test and CLI help suites (`gnr8 verify`).
    pub verification_suites: bool,
    /// Compute the unreached-model summary for SDK targets (`gnr8 generate` when outputs change).
    pub unreached_models: bool,
}

impl RunOptions {
    /// Compute every optional summary and suite.
    #[must_use]
    pub const fn all() -> Self {
        Self {
            verification_suites: true,
            unreached_models: true,
        }
    }

    /// Skip optional planning summaries that this command does not consume.
    #[must_use]
    pub const fn none() -> Self {
        Self {
            verification_suites: false,
            unreached_models: false,
        }
    }
}

impl Default for RunOptions {
    fn default() -> Self {
        Self::all()
    }
}

/// Per-phase wall-clock breakdown for one pipeline run (`-vv` diagnostics).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PipelineTimings {
    /// Building/restoring, spawning, and completing the worker handshake.
    pub worker: Duration,
    /// Running the configured source extractor.
    pub extract: Duration,
    /// Running output-anchor exclusion, transforms, and post-transform diagnostic cleanup.
    pub transforms: Duration,
    /// Running directional generation projection (`projection::into_generation`).
    pub projection: Duration,
    /// Emitting targets, graph JSON rendering, and emission memo load/save.
    pub emit: Duration,
    /// Whether the built-in emission memo hit (`Some(true)`), missed (`Some(false)`), or was not keyed (`None`).
    pub emission_memo_hit: Option<bool>,
    /// Cumulative `gofmt` formatting time summed across Go SDK targets (may exceed `emit` wall
    /// time when multiple Go targets run concurrently).
    pub gofmt: Duration,
    /// Running built-in and custom post-processors.
    pub posts: Duration,
    /// Planning optional verification suites and unreached-model summaries.
    pub verify_plan: Duration,
    /// Shutting down and reaping the worker process.
    pub worker_shutdown: Duration,
}

/// Everything one pipeline run produced.
#[derive(Debug, Clone)]
pub struct PipelineOutcome {
    /// The generation-projected graph with live source locations, for current-source reports.
    pub graph: ApiGraph,
    /// The generated files, sorted by path.
    pub artifacts: Vec<Artifact>,
    /// Diagnostics the graph carried after transforms.
    pub diagnostics: Vec<Diagnostic>,
    /// Project-relative output anchors declared by every target.
    pub output_anchors: Vec<String>,
    /// Readiness checks declared by every target.
    pub readiness_targets: Vec<ReadinessTarget>,
    /// Generated contract-test suites declared by every target (empty unless
    /// [`RunOptions::verification_suites`] is set).
    pub contract_test_suites: Vec<ContractTestSuite>,
    /// Generated CLI help suites from built-in target declarations (empty unless
    /// [`RunOptions::verification_suites`] is set).
    pub cli_help_suites: Vec<crate::verify::CliHelpSuite>,
    /// How many distinct source files contributed a fact to the graph.
    pub source_files: usize,
    /// The models each SDK target leaves out because nothing it emits reaches them, in plan order.
    /// A target that leaves none out is not listed (empty unless [`RunOptions::unreached_models`]
    /// is set).
    pub unreached_models: Vec<UnreachedModels>,
    /// Per-phase timing breakdown for this pipeline run.
    pub timings: PipelineTimings,
}

/// Result of a graph-only run (`source -> transforms -> generation projection -> identity check`).
#[derive(Debug, Clone)]
pub struct GraphOutcome {
    /// The generation-projected graph validated for comparison identities.
    pub graph: ApiGraph,
    /// Source and transform diagnostics carried by the graph.
    pub diagnostics: Vec<Diagnostic>,
    /// How many distinct source files contributed a fact to the graph.
    pub source_files: usize,
    /// Per-phase timing breakdown for this run.
    pub timings: PipelineTimings,
}

/// The models one SDK target leaves out because none of its operations or model roots reaches them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreachedModels {
    /// The target's declaration name, such as `TsSdk`.
    pub target: String,
    /// The project-relative directory the target writes.
    pub dir: String,
    /// The ids of the schemas it leaves out, sorted.
    pub schemas: Vec<String>,
}

/// The loop-safety anchors a plan's targets declare, plus gnr8's own workspace directory.
#[must_use]
pub fn output_anchors(plan: &StagePlan) -> Vec<String> {
    let mut anchors: Vec<String> = plan
        .targets
        .iter()
        .flat_map(|stage| match stage {
            PlanStage::Builtin(spec) => builtins::target_output_anchors(spec),
            PlanStage::Custom { output_anchors, .. } => output_anchors.clone(),
        })
        .collect();
    anchors.push(crate::graph_artifact::GRAPH_ARTIFACT_PATH.to_string());
    anchors
}

/// The readiness checks a plan's targets declare.
#[must_use]
pub fn readiness_targets(plan: &StagePlan) -> Vec<ReadinessTarget> {
    plan.targets
        .iter()
        .flat_map(|stage| match stage {
            PlanStage::Builtin(spec) => builtins::target_readiness_targets(spec),
            PlanStage::Custom {
                readiness_targets, ..
            } => readiness_targets.clone(),
        })
        .collect()
}

/// The models each SDK target of a plan leaves out because nothing it emits reaches them.
///
/// # Errors
///
/// Returns [`CoreError::Config`] when an SDK's exclusions or model declaration are invalid.
pub fn unreached_models(
    plan: &StagePlan,
    ir: &ApiGraph,
) -> Result<Vec<UnreachedModels>, CoreError> {
    let adj = plan_schema_adjacency(plan, ir, |spec| {
        builtins::SiblingSdk::of(spec).is_some_and(|sdk| sdk.needs_schema_adjacency())
    });
    unreached_models_with_adjacency(plan, ir, adj.as_ref())
}

fn unreached_models_with_adjacency<'a>(
    plan: &StagePlan,
    ir: &'a ApiGraph,
    adj: Option<&SchemaAdjacency<'a>>,
) -> Result<Vec<UnreachedModels>, CoreError> {
    let mut unreached = Vec::new();
    for stage in &plan.targets {
        let PlanStage::Builtin(spec) = stage else {
            continue;
        };
        let Some(sdk) = builtins::SiblingSdk::of(spec) else {
            continue;
        };
        let mut schemas = sdk.unreached_models_with_adjacency(ir, adj)?;
        if schemas.is_empty() {
            continue;
        }
        schemas.sort();
        unreached.push(UnreachedModels {
            target: sdk.label().to_string(),
            dir: sdk.dir().to_string(),
            schemas,
        });
    }
    Ok(unreached)
}

/// The generated contract-test suites a plan's targets declare for one graph.
///
/// # Errors
///
/// Returns [`CoreError`] when a target's planner rejects a fact in the graph.
pub fn contract_test_suites(
    plan: &StagePlan,
    ir: &ApiGraph,
) -> Result<Vec<ContractTestSuite>, CoreError> {
    let adj = plan_schema_adjacency(plan, ir, |spec| {
        builtins::target_has_contract_tests(spec) && builtins::target_needs_schema_adjacency(spec)
    });
    contract_test_suites_with_adjacency(plan, ir, adj.as_ref())
}

fn contract_test_suites_with_adjacency<'a>(
    plan: &StagePlan,
    ir: &'a ApiGraph,
    adj: Option<&SchemaAdjacency<'a>>,
) -> Result<Vec<ContractTestSuite>, CoreError> {
    let mut suites = Vec::new();
    for stage in &plan.targets {
        // A custom target is the user's own code; gnr8 has no emitter for its wire contract and does
        // not invent one.
        if let PlanStage::Builtin(spec) = stage {
            suites.extend(builtins::target_contract_test_suites_with_adjacency(
                spec, ir, adj,
            )?);
        }
    }
    Ok(suites)
}

/// Collect CLI help suites; custom targets declare no engine-owned CLI checks.
///
/// # Errors
/// Returns the built-in target planner's configuration or generation error.
pub fn cli_help_suites(
    plan: &StagePlan,
    ir: &ApiGraph,
) -> Result<Vec<crate::verify::CliHelpSuite>, CoreError> {
    let adj = plan_schema_adjacency(plan, ir, |spec| {
        target_has_cli_help(spec) && builtins::target_needs_schema_adjacency(spec)
    });
    cli_help_suites_with_adjacency(plan, ir, adj.as_ref())
}

fn cli_help_suites_with_adjacency<'a>(
    plan: &StagePlan,
    ir: &'a ApiGraph,
    adj: Option<&SchemaAdjacency<'a>>,
) -> Result<Vec<crate::verify::CliHelpSuite>, CoreError> {
    let mut suites = Vec::new();
    for stage in &plan.targets {
        if let PlanStage::Builtin(spec) = stage {
            suites.extend(builtins::target_cli_help_suites_with_adjacency(
                spec, ir, adj,
            )?);
        }
    }
    Ok(suites)
}

fn plan_schema_adjacency<'a>(
    plan: &StagePlan,
    ir: &'a ApiGraph,
    predicate: impl Fn(&BuiltinTarget) -> bool,
) -> Option<SchemaAdjacency<'a>> {
    plan.targets
        .iter()
        .any(|stage| matches!(stage, PlanStage::Builtin(spec) if predicate(spec)))
        .then(|| SchemaAdjacency::build(ir))
}

fn target_has_cli_help(spec: &BuiltinTarget) -> bool {
    match spec {
        BuiltinTarget::GoSdk(t) => t.cli.is_some(),
        BuiltinTarget::PySdk(t) => t.cli.is_some(),
        BuiltinTarget::OpenApi31(_)
        | BuiltinTarget::OpenApi31Json(_)
        | BuiltinTarget::StaticFiles(_)
        | BuiltinTarget::StaticDocs(_)
        | BuiltinTarget::TsSdk(_)
        | BuiltinTarget::RustModels(_) => false,
    }
}

/// Collect the docs code-sample suites a plan's `StaticDocs` targets declare.
///
/// They are built from the same sibling declarations the docs target read, so a suite exists for
/// exactly the SDK sections the pages printed. Custom targets declare none.
///
/// # Errors
/// Returns the sampler's or a call-site renderer's graph error.
pub fn docs_suites(
    plan: &StagePlan,
    ir: &ApiGraph,
) -> Result<Vec<crate::verify::DocsSnippetSuite>, CoreError> {
    let builtin_targets = emission::builtin_targets(&plan.targets);
    let siblings = builtins::PlanTargets::new(&builtin_targets);
    let mut suites = Vec::new();
    for (_, spec) in &builtin_targets {
        suites.extend(builtins::target_docs_suites(spec, ir, &siblings)?);
    }
    // Without a `StaticDocs` target, the samples an SDK's README and reference print are checked
    // on their own: docs are verified wherever gnr8 writes a sample.
    if suites.is_empty() {
        suites = builtins::sdk_docs_suites(ir, &siblings)?;
    }
    Ok(suites)
}

/// The docs suites of one finished run, from its plan and the graph artifact it wrote.
///
/// Building a suite renders every compile unit — every operation sampled, for every sibling SDK —
/// so it is done only where it is checked, by `gnr8 verify`, rather than on every `generate`,
/// `check` and `watch` (measured: about 90 ms of a 170 ms warm `check` on a 400-operation API with
/// three SDK siblings). The graph is the artifact the run wrote: the projected graph every target,
/// the docs target included, consumed.
///
/// # Errors
/// Returns a graph-artifact error when the run wrote none or it does not parse, and the sampler's
/// or a call-site renderer's graph error.
pub fn docs_suites_of_run(
    plan: &StagePlan,
    artifacts: &[Artifact],
) -> Result<Vec<crate::verify::DocsSnippetSuite>, CoreError> {
    let builtin_targets = emission::builtin_targets(&plan.targets);
    let declares_docs = builtin_targets
        .iter()
        .any(|(_, spec)| matches!(spec, gnr8::sdk::BuiltinTarget::StaticDocs(_)))
        || builtins::PlanTargets::new(&builtin_targets)
            .sdks()
            .any(|sdk| sdk.emits_docs());
    if !declares_docs {
        return Ok(Vec::new());
    }
    let text = artifacts
        .iter()
        .find(|artifact| artifact.path == crate::graph_artifact::GRAPH_ARTIFACT_PATH)
        .map(|artifact| artifact.text.as_str())
        .ok_or_else(|| CoreError::DocsGen {
            message: "the run wrote no graph artifact to check the docs samples against"
                .to_string(),
        })?;
    let graph = serde_json::from_str::<crate::graph_artifact::GraphArtifact>(text)
        .map_err(|error| CoreError::DocsGen {
            message: format!("the run's graph artifact does not parse: {error}"),
        })?
        .graph;
    docs_suites(plan, &graph)
}

/// Project-relative input roots the plan's built-in source declares.
///
/// `gnr8 doctor` probes the source language from these. A custom source declares none — its inputs
/// are its own business — so the answer is empty rather than guessed.
#[must_use]
pub fn source_input_roots(plan: &StagePlan, cx: &Cx) -> Vec<String> {
    plan.sources
        .iter()
        .filter_map(|stage| match stage {
            PlanStage::Builtin(spec) => builtins::source_input_roots(spec, cx),
            PlanStage::Custom { .. } => None,
        })
        .flatten()
        .map(|root| {
            root.strip_prefix(&cx.project_root)
                .unwrap_or(&root)
                .to_string_lossy()
                .into_owned()
        })
        .collect()
}

/// Run the plan's source and every transform, and return the graph the targets will see.
///
/// This is the front half of [`run`] and the whole of `gnr8 inspect`.
///
/// # Errors
///
/// Returns [`CoreError::Config`] unless the plan declares exactly one source, or propagates a
/// stage's own typed failure.
pub fn build_ir(
    plan: &StagePlan,
    cx: &Cx,
    runner: &mut dyn StageRunner,
    store: Option<&Store>,
) -> Result<ApiGraph, CoreError> {
    let mut public_runner = PublicRunner(runner);
    let (ir, _, _) = build_ir_timed(plan, cx, &mut public_runner, store, false, true)?;
    Ok(ir)
}

pub(crate) fn build_ir_terminal(
    plan: &StagePlan,
    cx: &Cx,
    runner: &mut dyn SessionRunner,
    store: Option<&Store>,
) -> Result<ApiGraph, CoreError> {
    let (ir, _, _) = build_ir_timed(plan, cx, runner, store, true, false)?;
    Ok(ir)
}

/// Exhaustive mutation footprint of one built-in transform over the three large `HeldGraph`
/// vectors (`operations`, `schemas`, `diagnostics`).
///
/// No wildcard arm: adding a new [`BuiltinTransform`] variant forces an explicit classification.
fn builtin_transform_mutation_mask(spec: &gnr8::sdk::BuiltinTransform) -> GraphRetainMask {
    use gnr8::sdk::BuiltinTransform;

    match spec {
        BuiltinTransform::SetBasePath(_)
        | BuiltinTransform::SetTitle(_)
        | BuiltinTransform::OpenApiMetadata(_)
        | BuiltinTransform::DiagnosticPolicy(_)
        | BuiltinTransform::RequireOperationDocs(_)
        | BuiltinTransform::ConfigureSdkRuntime(_)
        | BuiltinTransform::MarkIdempotent(_)
        | BuiltinTransform::ConfigurePagination(_) => GraphRetainMask::NONE,
        BuiltinTransform::GroupOperations(t) => GraphRetainMask {
            operations: !t.rules.is_empty(),
            schemas: false,
            diagnostics: false,
        },
        BuiltinTransform::ApplySecurity(t) => GraphRetainMask {
            operations: !t.selectors.is_empty(),
            schemas: false,
            diagnostics: false,
        },
        BuiltinTransform::DocumentOperation(_) => GraphRetainMask {
            operations: true,
            schemas: false,
            diagnostics: false,
        },
        BuiltinTransform::SetOperationSuccessResponse(_)
        | BuiltinTransform::SetSchemaFieldType(_)
        | BuiltinTransform::ApiOverrides(_)
        | BuiltinTransform::SetEnumOrder(_)
        | BuiltinTransform::RenameOperation(_)
        | BuiltinTransform::RenameType(_) => GraphRetainMask::ALL,
    }
}

fn retain_mask_after_transform_span(
    spans: &[StageSpan<'_, gnr8::sdk::BuiltinTransform>],
    span_index: usize,
    retain_after_last: bool,
) -> GraphRetainMask {
    let mut mask = GraphRetainMask::NONE;
    for later in &spans[span_index + 1..] {
        match later {
            StageSpan::Builtin(_, spec) => {
                mask = mask.union(builtin_transform_mutation_mask(spec));
            }
            StageSpan::Custom(_) => return mask,
        }
    }
    if retain_after_last {
        GraphRetainMask::ALL
    } else {
        GraphRetainMask::NONE
    }
}

fn build_ir_timed(
    plan: &StagePlan,
    cx: &Cx,
    runner: &mut dyn SessionRunner,
    store: Option<&Store>,
    terminal_session: bool,
    retain_after_last: bool,
) -> Result<(ApiGraph, Duration, Duration), CoreError> {
    let source = match plan.sources.as_slice() {
        [single] => single,
        [] => {
            return Err(CoreError::Config {
                message: "pipeline has no source — add exactly one `.source(...)` (e.g. \
                          GoGin::new().inputs([\".\"]))"
                    .to_string(),
            });
        }
        many => {
            return Err(CoreError::Config {
                message: format!(
                    "pipeline has {} sources, but merging multiple sources is not yet supported \
                     — configure exactly one `.source(...)`",
                    many.len()
                ),
            });
        }
    };

    let extract_start = Instant::now();
    let mut ir = match source {
        PlanStage::Builtin(spec) => builtins::load_source(spec, cx, store)?,
        PlanStage::Custom { index, .. } => runner.load_source(*index)?,
    };
    let extract_elapsed = extract_start.elapsed();

    let transforms_start = Instant::now();
    // Loop safety: drop any operation/schema/diagnostic whose source lives under one of THIS
    // pipeline's own target outputs — or under the `.gnr8/` workspace dir — so a target never
    // re-ingests gnr8's own previously-generated output sitting in the analyzed tree.
    let mut anchors = output_anchors(plan);
    anchors.push(crate::lifecycle::WORKSPACE_DIR.to_string());
    let anchor_refs: Vec<&str> = anchors.iter().map(String::as_str).collect();
    crate::lifecycle::exclude_output_anchors(&mut ir, &anchor_refs);

    let transform_spans = stage_spans(&plan.transforms);
    for (span_index, span) in transform_spans.iter().enumerate() {
        match span {
            StageSpan::Builtin(_, spec) => builtins::apply_transform(spec, &mut ir, cx)?,
            StageSpan::Custom(indices) => {
                if terminal_session {
                    let retain = retain_mask_after_transform_span(
                        &transform_spans,
                        span_index,
                        retain_after_last,
                    );
                    ir = runner.apply_transforms_retaining(indices, ir, retain)?;
                } else {
                    ir = runner.apply_transforms(indices, ir)?;
                }
            }
        }
    }
    // A null-acceptance diagnostic is scoped by the finished graph, not by any graph before it: a
    // transform may still reach its schema from a request, so it is only dropped here, once only
    // responses reach the schema or the schema is gone.
    crate::graph::direction::retain_decoded_null_acceptance_diagnostics(&mut ir);
    resolve_security_diagnostics(&mut ir);
    let transforms_elapsed = transforms_start.elapsed();
    Ok((ir, extract_elapsed, transforms_elapsed))
}

fn resolve_security_diagnostics(ir: &mut ApiGraph) {
    const CODE: &str = "security.requirement.missing";
    let resolved_operations = ir
        .operations
        .iter()
        .filter(|operation| {
            ir.security.iter().any(|scheme| {
                scheme_carries_authorization(scheme)
                    && ((!operation.security_overrides_global && scheme.global)
                        || operation.security.iter().any(|id| id == &scheme.id))
            })
        })
        .map(|operation| format!("{} {}", operation.method, operation.path))
        .collect::<std::collections::BTreeSet<_>>();
    ir.diagnostics.retain(|diagnostic| {
        diagnostic.code != CODE
            || diagnostic
                .operation
                .as_ref()
                .is_none_or(|operation| !resolved_operations.contains(operation))
    });
}

fn scheme_carries_authorization(scheme: &crate::graph::SecurityScheme) -> bool {
    (scheme.kind == "http" && matches!(scheme.name.as_str(), "bearer" | "basic"))
        || (scheme.kind == "apiKey"
            && scheme.location == "header"
            && scheme.name.eq_ignore_ascii_case("Authorization"))
}

/// Run the whole plan: source → transforms → freeze → each target → each post-processor.
///
/// # Errors
///
/// Propagates any stage's typed failure, or [`CoreError::ArtifactOwnership`] when the finished
/// artifact set contains a path this host cannot portably write.
pub fn run(
    plan: &StagePlan,
    cx: &Cx,
    runner: &mut dyn StageRunner,
    store: Option<&Store>,
) -> Result<PipelineOutcome, CoreError> {
    run_with_options(plan, cx, runner, store, RunOptions::all())
}

fn plan_needs_post_emit_adjacency(plan: &StagePlan, options: RunOptions) -> bool {
    (options.verification_suites
        && plan.targets.iter().any(|stage| {
            matches!(
                stage,
                PlanStage::Builtin(spec)
                    if (builtins::target_has_contract_tests(spec) || target_has_cli_help(spec))
                        && builtins::target_needs_schema_adjacency(spec)
            )
        }))
        || (options.unreached_models
            && plan.targets.iter().any(|stage| {
                matches!(
                    stage,
                    PlanStage::Builtin(spec)
                        if builtins::SiblingSdk::of(spec)
                            .is_some_and(|sdk| sdk.needs_schema_adjacency())
                )
            }))
}

/// Run the whole plan, computing only the optional post-emission summaries `options` requests.
///
/// # Errors
///
/// Propagates any stage's typed failure, or [`CoreError::ArtifactOwnership`] when the finished
/// artifact set contains a path this host cannot portably write.
pub fn run_with_options(
    plan: &StagePlan,
    cx: &Cx,
    runner: &mut dyn StageRunner,
    store: Option<&Store>,
    options: RunOptions,
) -> Result<PipelineOutcome, CoreError> {
    let mut public_runner = PublicRunner(runner);
    run_with_options_inner(plan, cx, &mut public_runner, store, options, false)
}

pub(crate) fn run_with_options_terminal(
    plan: &StagePlan,
    cx: &Cx,
    runner: &mut dyn SessionRunner,
    store: Option<&Store>,
    options: RunOptions,
) -> Result<PipelineOutcome, CoreError> {
    run_with_options_inner(plan, cx, runner, store, options, true)
}

fn run_with_options_inner(
    plan: &StagePlan,
    cx: &Cx,
    runner: &mut dyn SessionRunner,
    store: Option<&Store>,
    options: RunOptions,
    terminal_session: bool,
) -> Result<PipelineOutcome, CoreError> {
    let result = run_with_options_body(plan, cx, runner, store, options, terminal_session);
    if result.is_err() {
        let _ = runner.take_stage_diagnostics();
    }
    result
}

fn run_with_options_body(
    plan: &StagePlan,
    cx: &Cx,
    runner: &mut dyn SessionRunner,
    store: Option<&Store>,
    options: RunOptions,
    terminal_session: bool,
) -> Result<PipelineOutcome, CoreError> {
    let mut timings = PipelineTimings::default();
    let will_freeze = plan
        .targets
        .iter()
        .any(|stage| matches!(stage, PlanStage::Custom { .. }));
    let retain_after_last = !terminal_session || will_freeze;
    let (ir, extract_elapsed, transforms_elapsed) =
        build_ir_timed(plan, cx, runner, store, terminal_session, retain_after_last)?;
    timings.extract = extract_elapsed;
    timings.transforms = transforms_elapsed;
    let mut diagnostics: Vec<Diagnostic> = ir.diagnostics.clone();
    let source_files = distinct_source_files(&ir);

    // Projection belongs at the artifact boundary. The graph artifact is always emitted, including
    // for a pipeline with no configured targets, so it follows the same one deterministic path.
    let projection_start = Instant::now();
    let mut generation_ir = crate::graph::projection::into_generation(ir)?;
    timings.projection = projection_start.elapsed();

    let emit_start = Instant::now();
    let mut files: Vec<Artifact> = Vec::new();
    let EmitResult {
        rendered_graph,
        memo_hit,
        gofmt,
    } = emit(
        plan,
        &mut generation_ir,
        &mut files,
        cx,
        runner,
        store,
        terminal_session,
    )?;
    timings.emit = emit_start.elapsed();
    timings.emission_memo_hit = memo_hit;
    timings.gofmt = gofmt;

    let mut artifacts = Artifacts::from_files(files);

    let posts_start = Instant::now();
    let post_spans = stage_spans(&plan.posts);
    let last_custom_post = post_spans
        .iter()
        .rposition(|span| matches!(span, StageSpan::Custom(_)));
    for (span_index, span) in post_spans.into_iter().enumerate() {
        match span {
            StageSpan::Builtin(position, spec) => {
                artifacts.begin_stage(format!("post[{position}]:{}", spec.label()));
                builtins::run_post(spec, &mut artifacts, cx)?;
            }
            StageSpan::Custom(indices) => {
                let sent = artifacts.into_files();
                let paths = artifact_paths(&sent);
                let produced = if terminal_session && Some(span_index) == last_custom_post {
                    runner.run_final_posts(&indices, sent)?
                } else {
                    runner.run_posts(&indices, sent)?
                };
                require_no_dropped_artifacts("post-process", &indices, &paths, &produced)?;
                artifacts = Artifacts::from_files(produced);
            }
        }
    }
    timings.posts = posts_start.elapsed();

    // Stages raise diagnostics on the set they were handed, so both sides report: built-in posts
    // ran against this accumulator in-process, and a custom post ran in the worker and sent its
    // own back with the artifacts it changed.
    diagnostics.append(&mut artifacts.take_diagnostics());
    diagnostics.extend(runner.take_stage_diagnostics());

    // This internal artifact is intentionally created after post-processors. Formatters and banner
    // writers apply to user-configured target output; the versioned graph must remain exact JSON.
    let verify_plan_start = Instant::now();
    let shared_adj = plan_needs_post_emit_adjacency(plan, options)
        .then(|| SchemaAdjacency::build(&generation_ir));
    let contract_test_suites = if options.verification_suites {
        contract_test_suites_with_adjacency(plan, &generation_ir, shared_adj.as_ref())?
    } else {
        Vec::new()
    };
    let cli_help_suites = if options.verification_suites {
        cli_help_suites_with_adjacency(plan, &generation_ir, shared_adj.as_ref())?
    } else {
        Vec::new()
    };
    let unreached_models = if options.unreached_models {
        unreached_models_with_adjacency(plan, &generation_ir, shared_adj.as_ref())?
    } else {
        Vec::new()
    };
    timings.verify_plan = verify_plan_start.elapsed();

    artifacts.begin_stage("gnr8:GraphArtifact");
    artifacts.create(crate::graph_artifact::GRAPH_ARTIFACT_PATH, rendered_graph?)?;

    let artifacts = artifacts.into_files();
    validate_artifact_paths(&artifacts)?;
    Ok(PipelineOutcome {
        graph: generation_ir,
        artifacts,
        diagnostics,
        output_anchors: output_anchors(plan),
        readiness_targets: readiness_targets(plan),
        contract_test_suites,
        cli_help_suites,
        source_files,
        unreached_models,
        timings,
    })
}

/// Run source → transforms → generation projection → comparison-identity validation, skipping
/// target emission and post-processors (`gnr8 changes --graph-only`).
///
/// # Errors
///
/// Propagates source, transform, projection, or graph comparison-identity validation failures.
pub fn run_graph_only(
    plan: &StagePlan,
    cx: &Cx,
    runner: &mut dyn StageRunner,
    store: Option<&Store>,
) -> Result<GraphOutcome, CoreError> {
    let mut public_runner = PublicRunner(runner);
    run_graph_only_inner(plan, cx, &mut public_runner, store, false)
}

pub(crate) fn run_graph_only_terminal(
    plan: &StagePlan,
    cx: &Cx,
    runner: &mut dyn SessionRunner,
    store: Option<&Store>,
) -> Result<GraphOutcome, CoreError> {
    run_graph_only_inner(plan, cx, runner, store, true)
}

fn run_graph_only_inner(
    plan: &StagePlan,
    cx: &Cx,
    runner: &mut dyn SessionRunner,
    store: Option<&Store>,
    terminal_session: bool,
) -> Result<GraphOutcome, CoreError> {
    let result = run_graph_only_body(plan, cx, runner, store, terminal_session);
    if result.is_err() {
        let _ = runner.take_stage_diagnostics();
    }
    result
}

fn run_graph_only_body(
    plan: &StagePlan,
    cx: &Cx,
    runner: &mut dyn SessionRunner,
    store: Option<&Store>,
    terminal_session: bool,
) -> Result<GraphOutcome, CoreError> {
    let mut timings = PipelineTimings::default();
    let (ir, extract_elapsed, transforms_elapsed) =
        build_ir_timed(plan, cx, runner, store, terminal_session, !terminal_session)?;
    timings.extract = extract_elapsed;
    timings.transforms = transforms_elapsed;
    let mut diagnostics = ir.diagnostics.clone();
    diagnostics.extend(runner.take_stage_diagnostics());
    let source_files = distinct_source_files(&ir);

    let projection_start = Instant::now();
    let generation_ir = crate::graph::projection::into_generation(ir)?;
    crate::graph_artifact::validate_graph(&generation_ir)?;
    timings.projection = projection_start.elapsed();

    Ok(GraphOutcome {
        graph: generation_ir,
        diagnostics,
        source_files,
        timings,
    })
}

struct EmitResult {
    rendered_graph: Result<String, CoreError>,
    memo_hit: Option<bool>,
    gofmt: Duration,
}

/// Fold a built-in target's finished files into the accumulated set, keeping it sorted by path.
///
/// The built-in produced them into an accumulator of its own, so its own path collisions were
/// already refused there. What is left to check is the one thing only the accumulated set knows: a
/// path an earlier stage already owns. Both sides are sorted, so one merge walk answers it — and the
/// artifacts are carried across whole, so a file records the same producer and ownership it would
/// have had if the built-in had written straight into the set.
/// Run the target phase: every target in plan order, plus the graph artifact beside them.
///
/// Returns the rendered graph artifact, whose FAILURE is carried out rather than raised here. The
/// artifact is created after the post-processors, so raising it early would change which failure a
/// run reports when a post-processor would also fail.
///
/// # Errors
///
/// Returns a target's own failure, or an ownership failure when two of them claim one path.
#[allow(clippy::too_many_lines)]
fn emit(
    plan: &StagePlan,
    generation_ir: &mut ApiGraph,
    files: &mut Vec<Artifact>,
    cx: &Cx,
    runner: &mut dyn SessionRunner,
    store: Option<&Store>,
    terminal_session: bool,
) -> Result<EmitResult, CoreError> {
    // Every target, including a user-defined one, receives the same canonical directional graph.
    // `build_ir` and `inspect` intentionally retain the unsplit source facts; the projection
    // belongs at the artifact boundary.
    let spans = stage_spans(&plan.targets);
    let has_custom_posts = plan
        .posts
        .iter()
        .any(|stage| matches!(stage, PlanStage::Custom { .. }));
    let last_custom_target = spans
        .iter()
        .rposition(|span| matches!(span, StageSpan::Custom(_)));
    // The frozen graph is the same for every target, so it crosses to the worker once rather than
    // riding along with each run.
    if last_custom_target.is_some() {
        runner.freeze_graph(generation_ir)?;
    }
    // A BUILT-IN target is a pure function of the frozen graph: every one of them only creates
    // files, and not one reads the set it writes into. WHEN it runs is therefore not observable —
    // only WHERE its files land in the accumulated set is. So they ALL run ahead of the loop that
    // places them, and the loop takes each one's files back at the position the plan gives it. A run
    // that spends a tenth of a second inside one worker stage emits its whole Go SDK during that
    // wait instead of after it, and a plan with no worker stage at all is bounded by its slowest
    // target rather than by the sum of them.
    //
    // Those built-ins and the graph artifact are, for the same reason, ONE answer — so a generation
    // that already computed it need not compute it again. `emission` records the block under a key
    // naming this graph, the declarations, this gnr8, and the `gofmt` any Go would be formatted by.
    // A key it cannot complete is `None`, and the block then runs exactly as it always did.
    let builtin_targets = emission::builtin_targets(&plan.targets);
    let plan_targets = builtins::PlanTargets::new(&builtin_targets);
    let emission_key = emission::key(generation_ir, &builtin_targets);
    let restored = emission_key
        .as_deref()
        .and_then(|key| emission::load(cx, key, builtin_targets.len(), store));
    let memo_hit = emission_key.as_ref().map(|_| restored.is_some());
    let graph = &*generation_ir;
    let shared_adj = (restored.is_none()
        && builtin_targets
            .iter()
            .any(|(_, spec)| builtins::target_needs_schema_adjacency(spec)))
    .then(|| SchemaAdjacency::build(graph));
    let adj_ref = shared_adj.as_ref();
    let gofmt_nanos = AtomicU64::new(0);
    let gofmt_ref = &gofmt_nanos;
    std::thread::scope(|scope| -> Result<EmitResult, CoreError> {
        let mut emitted = match restored {
            Some(emission::Emission {
                groups,
                graph_artifact,
            }) => Emitted::Recorded {
                groups: groups.into_iter(),
                graph_artifact,
            },
            None => Emitted::Running {
                rendering_graph: GraphRenderHandle(Some(
                    std::thread::Builder::new()
                        .stack_size(crate::parallel::WORKER_STACK_SIZE)
                        .spawn_scoped(scope, move || {
                            crate::graph_artifact::GraphArtifact::json_for(graph)
                        })
                        .map_err(|err| CoreError::SdkGen {
                            message: format!("failed to spawn graph artifact worker thread: {err}"),
                        }),
                )),
                started: crate::parallel::run_ahead(
                    scope,
                    builtin_targets
                        .iter()
                        .map(|(position, spec)| {
                            let (position, spec) = (*position, *spec);
                            move || {
                                let mut out = Artifacts::new();
                                out.begin_stage(builtin_target_producer(position, spec));
                                builtins::generate_target_with_adjacency(
                                    spec,
                                    graph,
                                    &mut out,
                                    cx,
                                    store,
                                    &plan_targets,
                                    adj_ref,
                                    Some(gofmt_ref),
                                )?;
                                Ok(out.into_files())
                            }
                        })
                        .collect(),
                ),
                recorder: emission::Recorder::default(),
            },
        };
        for (span_index, span) in spans.into_iter().enumerate() {
            match span {
                StageSpan::Builtin(_, _) => adopt_produced(files, emitted.next_group()?)?,
                StageSpan::Custom(indices) => {
                    let paths = artifact_paths(files);
                    let produced = if terminal_session
                        && !has_custom_posts
                        && Some(span_index) == last_custom_target
                    {
                        runner.generate_final_targets(&indices, std::mem::take(files))?
                    } else {
                        runner.generate_targets(&indices, std::mem::take(files))?
                    };
                    require_no_dropped_artifacts("target", &indices, &paths, &produced)?;
                    *files = produced;
                    files.sort_by(|left, right| left.path.cmp(&right.path));
                }
            }
        }
        let (rendered, unrecorded) = emitted.finish();
        // Recorded only once every group came back and the graph rendered, so a run that failed
        // part way through never leaves a record claiming a whole emission.
        if let (Some(key), Some(recorder), Ok(graph_artifact)) =
            (emission_key.as_deref(), unrecorded, rendered.as_ref())
        {
            emission::save(cx, key, recorder, graph_artifact, store);
        }
        Ok(EmitResult {
            rendered_graph: rendered,
            memo_hit,
            gofmt: Duration::from_nanos(gofmt_nanos.load(Ordering::Relaxed)),
        })
    })
}

/// RAII guard for the background graph-artifact render thread so an early target error inside
/// `std::thread::scope` joins it cleanly instead of letting a secondary panic unwind the scope.
struct GraphRenderHandle<'scope>(
    Option<Result<std::thread::ScopedJoinHandle<'scope, Result<String, CoreError>>, CoreError>>,
);

impl GraphRenderHandle<'_> {
    fn join(mut self) -> Result<String, CoreError> {
        match self.0.take() {
            Some(Ok(handle)) => handle.join().unwrap_or_else(|_| {
                Err(CoreError::SdkGen {
                    message: "a generation worker thread stopped unexpectedly".to_string(),
                })
            }),
            Some(Err(err)) => Err(err),
            None => Err(CoreError::SdkGen {
                message: "graph artifact render handle already consumed".to_string(),
            }),
        }
    }
}

impl Drop for GraphRenderHandle<'_> {
    fn drop(&mut self) {
        if let Some(Ok(handle)) = self.0.take() {
            let _ = handle.join();
        }
    }
}

/// Where the built-in targets' output for this run is coming from.
///
/// One or the other, decided once before the block starts: either this generation is running the
/// targets, or it is reading back the record of a generation that already ran them under the same
/// key. The placement loop asks for groups in plan order and cannot tell which, which is what keeps
/// the memo a memo rather than a second way to decide what a target emits.
enum Emitted<'scope> {
    /// Running now: each group is taken back as its thread finishes, so a custom target's worker
    /// time overlaps the built-in renders that have not been placed yet.
    Running {
        rendering_graph: GraphRenderHandle<'scope>,
        started: crate::parallel::Started<'scope, Vec<Artifact>>,
        recorder: emission::Recorder,
    },
    /// Read back: the groups are already here, handed out in the same order.
    Recorded {
        groups: std::vec::IntoIter<Vec<Artifact>>,
        graph_artifact: String,
    },
}

impl Emitted<'_> {
    /// The next built-in target's files, in plan order.
    fn next_group(&mut self) -> Result<Vec<Artifact>, CoreError> {
        match self {
            Self::Running {
                started, recorder, ..
            } => {
                let group = started.next()?;
                recorder.add_group(&group);
                Ok(group)
            }
            Self::Recorded { groups, .. } => groups.next().ok_or_else(|| CoreError::SdkGen {
                message: "the recorded emission holds fewer built-in targets than the plan \
                          declares"
                    .to_string(),
            }),
        }
    }

    /// The rendered graph artifact, and the record to keep when this run is the one that emitted.
    ///
    /// A run that read the groups back has nothing to record: re-writing the record it just read
    /// would spend a whole emission's worth of I/O restating it.
    fn finish(self) -> (Result<String, CoreError>, Option<emission::Recorder>) {
        match self {
            Self::Running {
                rendering_graph,
                recorder,
                ..
            } => (rendering_graph.join(), Some(recorder)),
            Self::Recorded { graph_artifact, .. } => (Ok(graph_artifact), None),
        }
    }
}

fn adopt_produced(into: &mut Vec<Artifact>, produced: Vec<Artifact>) -> Result<(), CoreError> {
    if into.is_empty() {
        *into = produced;
        return Ok(());
    }
    let mut merged = Vec::with_capacity(into.len() + produced.len());
    let mut held = std::mem::take(into).into_iter().peekable();
    for artifact in produced {
        while held.peek().is_some_and(|owned| owned.path < artifact.path) {
            if let Some(owned) = held.next() {
                merged.push(owned);
            }
        }
        if let Some(owned) = held.peek() {
            if owned.path == artifact.path {
                return Err(CoreError::ArtifactOwnership {
                    code: "artifact.path_collision".to_string(),
                    path: artifact.path,
                    producer: artifact.producer,
                    message: format!(
                        "path is already owned by {}; use overlay or rewrite explicitly",
                        owned.producer
                    ),
                });
            }
        }
        merged.push(artifact);
    }
    merged.extend(held);
    *into = merged;
    Ok(())
}

/// A stage may create, overlay or rewrite an artifact. It may not make one disappear.
///
/// Inside either process that is guaranteed by construction — [`Artifacts`] has no removal API, and
/// a run of stages shares one accumulator. Across the wire it is not: a reply is just a list, and a
/// worker that returned the wrong one would have the host treat another target's output as stale and
/// delete it from disk. So the host checks what came back against what it sent.
/// The paths of an artifact set, kept while the set itself is handed to the worker.
///
/// Only the paths are needed to police the reply, so the set is MOVED into the request rather than
/// cloned: on a large SDK a clone here duplicated every generated file in memory for a membership
/// check.
fn artifact_paths(artifacts: &[Artifact]) -> Vec<String> {
    artifacts
        .iter()
        .map(|artifact| artifact.path.clone())
        .collect()
}

fn require_no_dropped_artifacts(
    kind: &str,
    indices: &[usize],
    sent: &[String],
    produced: &[Artifact],
) -> Result<(), CoreError> {
    let sent_sorted = sent.windows(2).all(|pair| pair[0] <= pair[1]);
    let produced_sorted = produced.windows(2).all(|pair| pair[0].path <= pair[1].path);
    let dropped = if sent_sorted && produced_sorted {
        let mut produced_index = 0usize;
        let mut missing = None;
        for path in sent {
            while produced_index < produced.len()
                && produced[produced_index].path.as_str() < path.as_str()
            {
                produced_index += 1;
            }
            if produced_index >= produced.len()
                || produced[produced_index].path.as_str() != path.as_str()
            {
                missing = Some(path);
                break;
            }
        }
        missing
    } else {
        let kept: std::collections::HashSet<&str> = produced
            .iter()
            .map(|artifact| artifact.path.as_str())
            .collect();
        sent.iter().find(|path| !kept.contains(path.as_str()))
    };
    if let Some(dropped) = dropped {
        let index = indices.first().copied().unwrap_or_default();
        return Err(CoreError::Protocol {
            message: format!(
                "custom {kind} #{index} returned an artifact set that no longer contains \
                 {dropped:?}, which an earlier stage produced; a stage may create, overlay or \
                 rewrite an artifact but never drop one"
            ),
        });
    }
    Ok(())
}

fn builtin_target_producer(index: usize, spec: &BuiltinTarget) -> String {
    format!("target[{index}]:{}", spec.label())
}

/// How many distinct source files contributed a fact to the graph.
///
/// This is what `gnr8 generate -v` reports as "parsed/input files": the files the extraction
/// actually drew provenance from, rather than a count of everything under an input directory.
fn distinct_source_files(ir: &ApiGraph) -> usize {
    let mut files: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    for operation in &ir.operations {
        files.insert(operation.provenance.file.as_str());
        for param in &operation.params {
            files.insert(param.provenance.file.as_str());
        }
    }
    for schema in &ir.schemas {
        files.insert(schema.provenance.file.as_str());
    }
    for diagnostic in &ir.diagnostics {
        files.insert(diagnostic.file.as_str());
    }
    files.remove("");
    files.len()
}

/// A [`StageRunner`] that executes a composed [`Pipeline`](crate::sdk::Pipeline)'s custom stages in
/// this process.
///
/// The CLI never uses this: it always talks to a project's worker, because that is where a user's
/// Rust belongs. It exists for the two callers that already hold the `Pipeline` value — gnr8's own
/// contract tests, and anything embedding the engine as a library — so they exercise the exact same
/// [`run`] with the exact same ordering rules rather than a parallel implementation.
pub struct InProcessRunner<'a> {
    pipeline: &'a crate::sdk::Pipeline,
    cx: &'a Cx,
    frozen: Option<ApiGraph>,
}

impl<'a> InProcessRunner<'a> {
    /// Run `pipeline`'s custom stages in this process, resolving relative paths against `cx`.
    #[must_use]
    pub const fn new(pipeline: &'a crate::sdk::Pipeline, cx: &'a Cx) -> Self {
        Self {
            pipeline,
            cx,
            frozen: None,
        }
    }
}

impl StageRunner for InProcessRunner<'_> {
    fn load_source(&mut self, index: usize) -> Result<ApiGraph, CoreError> {
        let source = self
            .pipeline
            .custom_source(index)
            .ok_or_else(|| no_custom_stage("source", index))?;
        Ok(source.load(self.cx)?)
    }

    fn apply_transforms(
        &mut self,
        indices: &[usize],
        mut graph: ApiGraph,
    ) -> Result<ApiGraph, CoreError> {
        for &index in indices {
            let transform = self
                .pipeline
                .custom_transform(index)
                .ok_or_else(|| no_custom_stage("transform", index))?;
            transform.apply(&mut graph, self.cx)?;
        }
        Ok(graph)
    }

    fn freeze_graph(&mut self, graph: &mut ApiGraph) -> Result<(), CoreError> {
        self.frozen = Some(graph.clone());
        Ok(())
    }

    fn generate_targets(
        &mut self,
        indices: &[usize],
        artifacts: Vec<Artifact>,
    ) -> Result<Vec<Artifact>, CoreError> {
        let graph = self.frozen.as_ref().ok_or_else(|| CoreError::Protocol {
            message: "a custom target ran before the frozen graph was handed over".to_string(),
        })?;
        let mut out = Artifacts::from_files(artifacts);
        for &index in indices {
            let target = self
                .pipeline
                .custom_target(index)
                .ok_or_else(|| no_custom_stage("target", index))?;
            out.begin_stage(format!("target[{index}]:{}", target.producer()));
            target.generate(graph, &mut out, self.cx)?;
        }
        Ok(out.into_files())
    }

    fn run_posts(
        &mut self,
        indices: &[usize],
        artifacts: Vec<Artifact>,
    ) -> Result<Vec<Artifact>, CoreError> {
        let mut out = Artifacts::from_files(artifacts);
        for &index in indices {
            let post = self
                .pipeline
                .custom_post(index)
                .ok_or_else(|| no_custom_stage("post-process", index))?;
            out.begin_stage(format!("post[{index}]:{}", post.producer()));
            post.run(&mut out, self.cx)?;
        }
        Ok(out.into_files())
    }
}

/// Run `pipeline` end to end in this process.
///
/// # Errors
///
/// Propagates any stage's typed failure.
pub fn run_in_process(
    pipeline: &crate::sdk::Pipeline,
    cx: &Cx,
    store: Option<&Store>,
) -> Result<PipelineOutcome, CoreError> {
    let plan = pipeline.plan();
    let mut runner = InProcessRunner::new(pipeline, cx);
    run(&plan, cx, &mut runner, store)
}

/// Build `pipeline`'s post-transform graph in this process.
///
/// # Errors
///
/// Propagates any stage's typed failure.
pub fn build_ir_in_process(
    pipeline: &crate::sdk::Pipeline,
    cx: &Cx,
    store: Option<&Store>,
) -> Result<ApiGraph, CoreError> {
    let plan = pipeline.plan();
    let mut runner = InProcessRunner::new(pipeline, cx);
    build_ir(&plan, cx, &mut runner, store)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::{build_ir, resolve_security_diagnostics, run, NoCustomStages, StageRunner};
    use crate::graph::{ApiGraph, SecurityScheme};
    use crate::graph_artifact::{GraphArtifact, GRAPH_ARTIFACT_PATH};
    use crate::sdk::{
        builtins as decl, Artifact, Custom, Cx, Pipeline, PostProcess, Target, Transform,
    };
    use crate::CoreError;
    use gnr8::sdk::{Artifacts, StagePlan};

    /// A runner that records the calls the host made, and answers them deterministically.
    #[derive(Default)]
    struct RecordingRunner {
        calls: Vec<String>,
        frozen: Option<ApiGraph>,
    }

    impl StageRunner for RecordingRunner {
        fn load_source(&mut self, index: usize) -> Result<ApiGraph, CoreError> {
            self.calls.push(format!("source[{index}]"));
            Ok(ApiGraph {
                title: "from-worker".to_string(),
                ..ApiGraph::default()
            })
        }

        fn apply_transforms(
            &mut self,
            indices: &[usize],
            mut graph: ApiGraph,
        ) -> Result<ApiGraph, CoreError> {
            self.calls.push(format!("transforms{indices:?}"));
            for index in indices {
                graph.title = format!("{}+t{index}", graph.title);
            }
            Ok(graph)
        }

        fn freeze_graph(&mut self, graph: &mut ApiGraph) -> Result<(), CoreError> {
            self.calls.push("freeze".to_string());
            self.frozen = Some(graph.clone());
            Ok(())
        }

        fn generate_targets(
            &mut self,
            indices: &[usize],
            mut artifacts: Vec<Artifact>,
        ) -> Result<Vec<Artifact>, CoreError> {
            self.calls.push(format!("targets{indices:?}"));
            let title = self
                .frozen
                .as_ref()
                .map_or("", |graph| graph.title.as_str());
            for index in indices {
                artifacts.push(Artifact::new(
                    format!("generated/custom-{index}.md"),
                    format!("# {title}\n"),
                ));
            }
            artifacts.sort_by(|a, b| a.path.cmp(&b.path));
            Ok(artifacts)
        }

        fn run_posts(
            &mut self,
            indices: &[usize],
            mut artifacts: Vec<Artifact>,
        ) -> Result<Vec<Artifact>, CoreError> {
            self.calls.push(format!("posts{indices:?}"));
            for _ in indices {
                for artifact in &mut artifacts {
                    artifact.text = format!("//post\n{}", artifact.text);
                }
            }
            Ok(artifacts)
        }
    }

    struct CustomSource;
    impl crate::sdk::Source for CustomSource {
        fn load(&self, _cx: &Cx) -> Result<ApiGraph, gnr8::Error> {
            Ok(ApiGraph::default())
        }
    }

    struct CustomTransform;
    impl Transform for CustomTransform {
        fn apply(&self, _ir: &mut ApiGraph, _cx: &Cx) -> Result<(), gnr8::Error> {
            Ok(())
        }
    }

    struct CustomTarget;
    impl Target for CustomTarget {
        fn generate(
            &self,
            _ir: &ApiGraph,
            _out: &mut Artifacts,
            _cx: &Cx,
        ) -> Result<(), gnr8::Error> {
            Ok(())
        }

        fn output_anchors(&self) -> Vec<String> {
            vec!["generated/custom-0.md".to_string()]
        }
    }

    struct CustomPost;
    impl PostProcess for CustomPost {
        fn run(&self, _out: &mut Artifacts, _cx: &Cx) -> Result<(), gnr8::Error> {
            Ok(())
        }
    }

    fn graph_with_authorization_diagnostic() -> ApiGraph {
        serde_json::from_str(
            r#"{
              "module": "security.test",
              "operations": [{
                "id": "observedAuth",
                "method": "GET",
                "path": "/observed-auth",
                "handler": "observedAuth",
                "params": [],
                "request_body": null,
                "responses": [{"status": 204, "body": null}],
                "provenance": {"file": "app.go", "start_line": 1, "end_line": 1}
              }],
              "schemas": [],
              "diagnostics": [{
                "code": "security.requirement.missing",
                "severity": "WARN",
                "category": "security",
                "message": "configure security",
                "file": "app.go",
                "line": 1,
                "span": {"file": "app.go", "start_line": 1, "end_line": 1},
                "operation": "GET /observed-auth",
                "subject": "Authorization"
              }],
              "base_path": "",
              "title": "Security API",
              "security": []
            }"#,
        )
        .expect("security diagnostic graph")
    }

    #[test]
    fn authorization_diagnostic_is_resolved_only_by_matching_security_configuration() {
        let mut unresolved = graph_with_authorization_diagnostic();
        unresolved.security.push(SecurityScheme {
            id: "QueryKey".to_string(),
            kind: "apiKey".to_string(),
            location: "query".to_string(),
            name: "token".to_string(),
            global: true,
        });
        resolve_security_diagnostics(&mut unresolved);
        assert_eq!(unresolved.diagnostics.len(), 1);

        let mut resolved = graph_with_authorization_diagnostic();
        resolved.security.push(SecurityScheme {
            id: "UserBearer".to_string(),
            kind: "http".to_string(),
            location: String::new(),
            name: "bearer".to_string(),
            global: true,
        });
        resolve_security_diagnostics(&mut resolved);
        assert!(
            resolved.diagnostics.is_empty(),
            "{:?}",
            resolved.diagnostics
        );

        let mut operation_scoped = graph_with_authorization_diagnostic();
        operation_scoped.operations[0].security = vec!["ActorHeader".to_string()];
        operation_scoped.security.push(SecurityScheme {
            id: "ActorHeader".to_string(),
            kind: "apiKey".to_string(),
            location: "header".to_string(),
            name: "authorization".to_string(),
            global: false,
        });
        resolve_security_diagnostics(&mut operation_scoped);
        assert!(
            operation_scoped.diagnostics.is_empty(),
            "{:?}",
            operation_scoped.diagnostics
        );
    }

    fn cx() -> Cx {
        Cx::new(std::env::temp_dir())
    }

    fn unique_temp_dir(label: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "gnr8-pipeline-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn a_plan_with_no_source_is_a_config_error() {
        let err = build_ir(&StagePlan::default(), &cx(), &mut NoCustomStages, None).unwrap_err();
        assert!(matches!(err, CoreError::Config { .. }), "{err:?}");
    }

    #[test]
    fn two_sources_are_rejected_rather_than_silently_merged() {
        let plan = Pipeline::new()
            .source(Custom(CustomSource))
            .source(Custom(CustomSource))
            .plan();
        let err = build_ir(&plan, &cx(), &mut RecordingRunner::default(), None).unwrap_err();
        assert!(err.to_string().contains("2 sources"), "{err}");
    }

    #[test]
    fn custom_stages_run_in_composition_order() {
        let plan = Pipeline::new()
            .source(Custom(CustomSource))
            .transform(Custom(CustomTransform))
            .transform(decl::SetTitle::new("Renamed"))
            .transform(Custom(CustomTransform))
            .target(Custom(CustomTarget))
            .plan();
        let mut runner = RecordingRunner::default();
        let outcome = run(&plan, &cx(), &mut runner, None).unwrap();

        // The two custom transforms are separated by a built-in, so they are two runs; a run of
        // adjacent customs would have been one request.
        assert_eq!(
            runner.calls,
            vec![
                "source[0]",
                "transforms[0]",
                "transforms[2]",
                "freeze",
                "targets[0]"
            ]
        );
        assert_eq!(outcome.artifacts.len(), 2);
        assert_eq!(outcome.artifacts[0].path, "generated/custom-0.md");
        // The built-in transform ran host-side, between the two worker calls.
        assert_eq!(outcome.artifacts[0].text, "# Renamed+t2\n");
        assert_eq!(
            outcome.output_anchors,
            vec![
                "generated/custom-0.md".to_string(),
                GRAPH_ARTIFACT_PATH.to_string()
            ]
        );
        let graph_artifact: GraphArtifact =
            serde_json::from_str(&outcome.artifacts[1].text).unwrap();
        assert_eq!(Some(&graph_artifact.graph), runner.frozen.as_ref());
    }

    /// Built-in targets are produced ahead of the loop that places them, so the set they land in
    /// still has to refuse a path another stage already owns — and name that stage.
    #[test]
    fn a_builtin_target_that_lands_on_an_owned_path_is_refused_naming_its_owner() {
        let plan = Pipeline::new()
            .source(Custom(CustomSource))
            .target(decl::OpenApi31::new().to("generated/openapi.yaml"))
            .target(decl::OpenApi31::new().to("generated/openapi.yaml"))
            .plan();
        let err = run(&plan, &cx(), &mut RecordingRunner::default(), None).unwrap_err();
        let CoreError::ArtifactOwnership {
            code,
            path,
            producer,
            message,
        } = &err
        else {
            panic!("expected an ownership error, got {err:?}");
        };
        assert_eq!(code, "artifact.path_collision");
        assert_eq!(path, "generated/openapi.yaml");
        assert_eq!(producer, "target[1]:OpenApi31");
        assert!(message.contains("target[0]:OpenApi31"), "{message}");
    }

    /// The same refusal when the path was claimed by a WORKER stage the host cannot see inside.
    #[test]
    fn a_builtin_target_that_lands_on_a_custom_targets_path_is_refused() {
        struct ClaimsOpenApi;
        impl Target for ClaimsOpenApi {
            fn generate(
                &self,
                _ir: &ApiGraph,
                _out: &mut Artifacts,
                _cx: &Cx,
            ) -> Result<(), gnr8::Error> {
                Ok(())
            }
        }
        struct ClaimingRunner;
        impl StageRunner for ClaimingRunner {
            fn load_source(&mut self, _index: usize) -> Result<ApiGraph, CoreError> {
                Ok(ApiGraph::default())
            }
            fn apply_transforms(
                &mut self,
                _indices: &[usize],
                graph: ApiGraph,
            ) -> Result<ApiGraph, CoreError> {
                Ok(graph)
            }
            fn freeze_graph(&mut self, _graph: &mut ApiGraph) -> Result<(), CoreError> {
                Ok(())
            }
            fn generate_targets(
                &mut self,
                _indices: &[usize],
                mut artifacts: Vec<Artifact>,
            ) -> Result<Vec<Artifact>, CoreError> {
                artifacts.push(Artifact::new("generated/openapi.yaml", "claimed"));
                Ok(artifacts)
            }
            fn run_posts(
                &mut self,
                _indices: &[usize],
                artifacts: Vec<Artifact>,
            ) -> Result<Vec<Artifact>, CoreError> {
                Ok(artifacts)
            }
        }
        let plan = Pipeline::new()
            .source(Custom(CustomSource))
            .target(Custom(ClaimsOpenApi))
            .target(decl::OpenApi31::new().to("generated/openapi.yaml"))
            .plan();
        let err = run(&plan, &cx(), &mut ClaimingRunner, None).unwrap_err();
        assert!(
            err.to_string().contains("already owned"),
            "a built-in must not silently take a path a custom target claimed: {err}"
        );
    }

    /// Built-in targets all start at once, so the one thing that must not move is where their files
    /// land relative to the custom stages between them.
    #[test]
    fn builtin_target_files_land_in_plan_order_around_the_custom_ones() {
        let plan = Pipeline::new()
            .source(Custom(CustomSource))
            .target(decl::OpenApi31::new().to("generated/a-openapi.yaml"))
            .target(Custom(CustomTarget))
            .target(decl::OpenApi31Json::new().to("generated/z-openapi.json"))
            .plan();
        let mut runner = RecordingRunner::default();
        let outcome = run(&plan, &cx(), &mut runner, None).unwrap();
        let paths: Vec<&str> = outcome
            .artifacts
            .iter()
            .map(|artifact| artifact.path.as_str())
            .collect();
        assert_eq!(
            paths,
            vec![
                "generated/a-openapi.yaml",
                "generated/custom-1.md",
                GRAPH_ARTIFACT_PATH,
                "generated/z-openapi.json"
            ]
        );
        // The custom run saw the first built-in's file and none of the second's.
        assert_eq!(runner.calls, vec!["source[0]", "freeze", "targets[1]"]);
        let producers: Vec<&str> = outcome
            .artifacts
            .iter()
            .map(|artifact| artifact.producer.as_str())
            .collect();
        assert_eq!(producers[0], "target[0]:OpenApi31");
        assert_eq!(producers[2], "gnr8:GraphArtifact");
        assert_eq!(producers[3], "target[2]:OpenApi31Json");
    }

    /// A record may only make a run faster. The second run reads every built-in target's output
    /// back instead of emitting it, and what it hands on has to be what emitting produced —
    /// artifact for artifact, producer included, graph artifact included.
    #[test]
    fn a_recorded_emission_reproduces_what_emitting_produced() {
        let root = unique_temp_dir("emission-memo");
        std::fs::create_dir_all(root.join(crate::lifecycle::WORKSPACE_DIR).join("cache")).unwrap();
        let cx = Cx::new(root.clone());
        let plan = Pipeline::new()
            .source(Custom(CustomSource))
            .target(decl::OpenApi31::new().to("generated/a-openapi.yaml"))
            .target(decl::OpenApi31Json::new().to("generated/z-openapi.json"))
            .plan();

        let emitted = run(&plan, &cx, &mut RecordingRunner::default(), None).unwrap();
        assert!(
            root.join(crate::lifecycle::WORKSPACE_DIR)
                .join("cache")
                .join("emission.memo")
                .is_file(),
            "the run that emitted records what it emitted"
        );
        let restored = run(&plan, &cx, &mut RecordingRunner::default(), None).unwrap();

        assert_eq!(restored.artifacts, emitted.artifacts);
        assert_eq!(restored.diagnostics, emitted.diagnostics);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A hit is SERVED from the record — it is not re-emitted and then compared to one. The only
    /// way to tell those two apart from outside is to make the record say something emitting could
    /// not: the artifact text travels beside the JSON as raw bytes, so a same-length substitution
    /// leaves every length in the record true and changes only what one artifact says. A run that
    /// read it back reports the substitution; a run that emitted could not.
    #[test]
    fn a_recorded_emission_is_what_the_next_run_hands_on() {
        let root = unique_temp_dir("emission-memo-served");
        std::fs::create_dir_all(root.join(crate::lifecycle::WORKSPACE_DIR).join("cache")).unwrap();
        let cx = Cx::new(root.clone());
        let plan = Pipeline::new()
            .source(Custom(CustomSource))
            .target(decl::OpenApi31::new().to("generated/openapi.yaml"))
            .plan();

        let emitted = run(&plan, &cx, &mut RecordingRunner::default(), None).unwrap();
        assert!(
            document_of(&emitted).starts_with("openapi: 3.1.0"),
            "the run that emitted wrote the document this gnr8 emits"
        );

        let record = root
            .join(crate::lifecycle::WORKSPACE_DIR)
            .join("cache")
            .join("emission.memo");
        let mut bytes = std::fs::read(&record).unwrap();
        let (from, to) = (b"openapi: 3.1.0", b"openapi: 9.9.9");
        assert_eq!(
            bytes.windows(from.len()).filter(|w| *w == from).count(),
            1,
            "the emitted document appears in the record exactly once"
        );
        let at = bytes
            .windows(from.len())
            .position(|window| window == from)
            .unwrap();
        bytes[at..at + to.len()].copy_from_slice(to);
        std::fs::write(&record, &bytes).unwrap();

        // A same-length corruption without a matching integrity digest is rejected and re-emitted.
        let rejected = run(&plan, &cx, &mut RecordingRunner::default(), None).unwrap();
        assert_eq!(rejected.timings.emission_memo_hit, Some(false));
        assert!(
            document_of(&rejected).starts_with("openapi: 3.1.0"),
            "an unsealed same-length tamper must be rejected and re-emitted"
        );

        // With a matching integrity digest, the second run serves the recorded bytes directly.
        crate::pipeline::emission::reseal_for_test(&mut bytes);
        std::fs::write(&record, &bytes).unwrap();
        let restored = run(&plan, &cx, &mut RecordingRunner::default(), None).unwrap();
        assert_eq!(restored.timings.emission_memo_hit, Some(true));
        assert!(
            document_of(&restored).starts_with("openapi: 9.9.9"),
            "the second run served the record, it did not emit again: {}",
            &document_of(&restored)[..32]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    fn document_of(outcome: &crate::pipeline::PipelineOutcome) -> &str {
        outcome
            .artifacts
            .iter()
            .find(|artifact| artifact.path == "generated/openapi.yaml")
            .map(|artifact| artifact.text.as_str())
            .expect("the plan emits one OpenAPI document")
    }

    /// A record answers one question. A plan that declares a different target is a different
    /// question, so the run emits rather than reading the previous plan's answer back.
    #[test]
    fn a_record_is_not_offered_to_a_plan_it_does_not_answer() {
        let root = unique_temp_dir("emission-memo-replan");
        std::fs::create_dir_all(root.join(crate::lifecycle::WORKSPACE_DIR).join("cache")).unwrap();
        let cx = Cx::new(root.clone());
        let first = Pipeline::new()
            .source(Custom(CustomSource))
            .target(decl::OpenApi31::new().to("generated/one.yaml"))
            .plan();
        let second = Pipeline::new()
            .source(Custom(CustomSource))
            .target(decl::OpenApi31::new().to("generated/two.yaml"))
            .plan();

        run(&first, &cx, &mut RecordingRunner::default(), None).unwrap();
        let outcome = run(&second, &cx, &mut RecordingRunner::default(), None).unwrap();

        let paths: Vec<&str> = outcome
            .artifacts
            .iter()
            .map(|artifact| artifact.path.as_str())
            .collect();
        assert_eq!(paths, vec![GRAPH_ARTIFACT_PATH, "generated/two.yaml"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The key names the graph, so a graph the record was not taken from never reaches it.
    #[test]
    fn a_record_is_not_offered_to_a_graph_it_does_not_answer() {
        let root = unique_temp_dir("emission-memo-regraph");
        std::fs::create_dir_all(root.join(crate::lifecycle::WORKSPACE_DIR).join("cache")).unwrap();
        let cx = Cx::new(root.clone());
        let plan = Pipeline::new()
            .source(Custom(CustomSource))
            .transform(Custom(CustomTransform))
            .target(decl::OpenApi31::new().to("generated/one.yaml"))
            .plan();

        let untransformed = Pipeline::new()
            .source(Custom(CustomSource))
            .target(decl::OpenApi31::new().to("generated/one.yaml"))
            .plan();
        let before = run(&untransformed, &cx, &mut RecordingRunner::default(), None).unwrap();
        let after = run(&plan, &cx, &mut RecordingRunner::default(), None).unwrap();

        assert_ne!(
            after.artifacts, before.artifacts,
            "a transformed graph emits a different document, never the record of the untransformed one"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn graph_artifact_is_always_emitted_after_post_processors() {
        let plan = Pipeline::new()
            .source(Custom(CustomSource))
            .target(Custom(CustomTarget))
            .post(Custom(CustomPost))
            .plan();
        let mut runner = RecordingRunner::default();
        let outcome = run(&plan, &cx(), &mut runner, None).unwrap();

        assert_eq!(
            runner.calls,
            vec!["source[0]", "freeze", "targets[0]", "posts[0]"]
        );
        let target = outcome
            .artifacts
            .iter()
            .find(|artifact| artifact.path == "generated/custom-0.md")
            .unwrap();
        assert!(target.text.starts_with("//post\n"));
        let graph = outcome
            .artifacts
            .iter()
            .find(|artifact| artifact.path == GRAPH_ARTIFACT_PATH)
            .unwrap();
        assert!(!graph.text.starts_with("//post\n"));
        let decoded: GraphArtifact = serde_json::from_str(&graph.text).unwrap();
        assert_eq!(decoded.graph.title, "from-worker");
    }

    #[test]
    fn graph_artifact_uses_the_generated_output_lifecycle() {
        let plan = Pipeline::new().source(Custom(CustomSource)).plan();
        let outcome = run(&plan, &cx(), &mut RecordingRunner::default(), None).unwrap();
        assert_eq!(outcome.artifacts.len(), 1);
        assert_eq!(outcome.artifacts[0].path, GRAPH_ARTIFACT_PATH);

        let root = unique_temp_dir("graph-lifecycle");
        std::fs::create_dir_all(root.join(".gnr8")).unwrap();
        let first = crate::lifecycle::regenerate_with_anchors(
            &root,
            &outcome.artifacts,
            &outcome.output_anchors,
            false,
        )
        .unwrap();
        assert_eq!(first.written, vec![GRAPH_ARTIFACT_PATH]);

        let path = root.join(GRAPH_ARTIFACT_PATH);
        std::fs::write(&path, "user edit\n").unwrap();
        let protected = crate::lifecycle::regenerate_with_anchors(
            &root,
            &outcome.artifacts,
            &outcome.output_anchors,
            false,
        )
        .unwrap();
        assert_eq!(protected.skipped, vec![GRAPH_ARTIFACT_PATH]);
        assert_eq!(std::fs::read_to_string(path).unwrap(), "user edit\n");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_plan_without_custom_stages_never_calls_the_runner() {
        let plan = Pipeline::new()
            .source(Custom(CustomSource))
            .transform(decl::SetTitle::new("Only built-ins"))
            .plan();
        // The source is the only custom stage; nothing else may reach the runner.
        let mut runner = RecordingRunner::default();
        run(&plan, &cx(), &mut runner, None).unwrap();
        assert_eq!(runner.calls, vec!["source[0]"]);
    }

    #[test]
    fn an_unportable_artifact_path_from_a_worker_is_rejected_before_writing() {
        struct EscapingRunner;
        impl StageRunner for EscapingRunner {
            fn load_source(&mut self, _index: usize) -> Result<ApiGraph, CoreError> {
                Ok(ApiGraph::default())
            }
            fn apply_transforms(
                &mut self,
                _indices: &[usize],
                graph: ApiGraph,
            ) -> Result<ApiGraph, CoreError> {
                Ok(graph)
            }
            fn freeze_graph(&mut self, _graph: &mut ApiGraph) -> Result<(), CoreError> {
                Ok(())
            }
            fn generate_targets(
                &mut self,
                _indices: &[usize],
                _artifacts: Vec<Artifact>,
            ) -> Result<Vec<Artifact>, CoreError> {
                Ok(vec![Artifact::new("../escape.txt", "x")])
            }
            fn run_posts(
                &mut self,
                _indices: &[usize],
                artifacts: Vec<Artifact>,
            ) -> Result<Vec<Artifact>, CoreError> {
                Ok(artifacts)
            }
        }

        let plan = Pipeline::new()
            .source(Custom(CustomSource))
            .target(Custom(CustomTarget))
            .plan();
        let err = run(&plan, &cx(), &mut EscapingRunner, None).unwrap_err();
        assert!(
            matches!(err, CoreError::ArtifactOwnership { ref code, .. } if code == "artifact.path_invalid"),
            "{err:?}"
        );
    }

    #[test]
    fn a_worker_that_drops_an_earlier_stages_artifact_is_rejected() {
        struct DroppingRunner;
        impl StageRunner for DroppingRunner {
            fn load_source(&mut self, _index: usize) -> Result<ApiGraph, CoreError> {
                Ok(ApiGraph::default())
            }
            fn apply_transforms(
                &mut self,
                _indices: &[usize],
                graph: ApiGraph,
            ) -> Result<ApiGraph, CoreError> {
                Ok(graph)
            }
            fn freeze_graph(&mut self, _graph: &mut ApiGraph) -> Result<(), CoreError> {
                Ok(())
            }
            fn generate_targets(
                &mut self,
                _indices: &[usize],
                _artifacts: Vec<Artifact>,
            ) -> Result<Vec<Artifact>, CoreError> {
                // Answers with only its own file, discarding whatever the OpenAPI target produced.
                Ok(vec![Artifact::new("generated/only-mine.md", "x")])
            }
            fn run_posts(
                &mut self,
                _indices: &[usize],
                artifacts: Vec<Artifact>,
            ) -> Result<Vec<Artifact>, CoreError> {
                Ok(artifacts)
            }
        }

        let plan = Pipeline::new()
            .source(Custom(CustomSource))
            .target(decl::OpenApi31::new().to("generated/openapi.yaml"))
            .target(Custom(CustomTarget))
            .plan();
        let err = run(&plan, &cx(), &mut DroppingRunner, None).unwrap_err();
        assert!(
            err.to_string().contains("never drop one"),
            "a dropped artifact would be deleted from disk as stale: {err}"
        );
    }

    #[test]
    fn a_case_fold_alias_between_two_targets_is_a_collision() {
        struct AliasRunner(usize);
        impl StageRunner for AliasRunner {
            fn load_source(&mut self, _index: usize) -> Result<ApiGraph, CoreError> {
                Ok(ApiGraph::default())
            }
            fn apply_transforms(
                &mut self,
                _indices: &[usize],
                graph: ApiGraph,
            ) -> Result<ApiGraph, CoreError> {
                Ok(graph)
            }
            fn freeze_graph(&mut self, _graph: &mut ApiGraph) -> Result<(), CoreError> {
                Ok(())
            }
            fn generate_targets(
                &mut self,
                indices: &[usize],
                mut artifacts: Vec<Artifact>,
            ) -> Result<Vec<Artifact>, CoreError> {
                for _ in indices {
                    self.0 += 1;
                    artifacts.push(Artifact::new(
                        if self.0 == 1 {
                            "out/File.txt"
                        } else {
                            "out/file.txt"
                        },
                        "x",
                    ));
                }
                Ok(artifacts)
            }
            fn run_posts(
                &mut self,
                _indices: &[usize],
                artifacts: Vec<Artifact>,
            ) -> Result<Vec<Artifact>, CoreError> {
                Ok(artifacts)
            }
        }

        let plan = Pipeline::new()
            .source(Custom(CustomSource))
            .target(Custom(CustomTarget))
            .target(Custom(CustomTarget))
            .plan();
        let err = run(&plan, &cx(), &mut AliasRunner(0), None).unwrap_err();
        assert!(
            matches!(err, CoreError::ArtifactOwnership { ref code, .. } if code == "artifact.path_collision"),
            "{err:?}"
        );
    }

    /// One graph with a sampled operation and one whose required parameter declares a `pattern`.
    fn docs_graph() -> ApiGraph {
        serde_json::from_value(serde_json::json!({
            "module": "m", "base_path": "/", "title": "Docs", "diagnostics": [], "security": [],
            "operations": [
                {"id": "listItems", "method": "GET", "path": "/items", "handler": "listItems",
                 "params": [], "request_body": null,
                 "responses": [{"status": 204, "body": null, "body_kind": "empty"}],
                 "provenance": {"file": "a.go", "start_line": 1, "end_line": 1}},
                {"id": "findItem", "method": "GET", "path": "/items/find", "handler": "findItem",
                 "params": [{"name": "code", "location": "query", "required": true,
                             "schema": {"type": "primitive", "of": {"prim": "string"}},
                             "constraints": {"pattern": "^[a-z]+$"},
                             "provenance": {"file": "a.go", "start_line": 2, "end_line": 2}}],
                 "request_body": null,
                 "responses": [{"status": 204, "body": null, "body_kind": "empty"}],
                 "provenance": {"file": "a.go", "start_line": 2, "end_line": 2}}
            ],
            "schemas": []
        }))
        .expect("the docs graph deserializes")
    }

    #[test]
    fn docs_suites_are_declared_per_sibling_sdk_in_plan_order() {
        use crate::verify::ContractTestLanguage;
        let plan = Pipeline::new()
            .target(decl::TsSdk::new().module("items").to("gen/ts"))
            .target(
                decl::GoSdk::new()
                    .module("example.com/items/sdk")
                    .to("gen/go"),
            )
            .target(decl::StaticDocs::new().to("gen/docs"))
            .target(
                decl::PySdk::new()
                    .module("example.com/items/sdk")
                    .to("gen/py"),
            )
            .plan();
        let suites = super::docs_suites(&plan, &docs_graph()).unwrap();
        let shape: Vec<(ContractTestLanguage, &str, bool)> = suites
            .iter()
            .map(|suite| {
                (
                    suite.language,
                    suite.sdk_output_path.as_str(),
                    suite.compile_unit.is_some(),
                )
            })
            .collect();
        assert_eq!(
            shape,
            vec![
                // A TypeScript SDK emits no package.json by default, so it has no identity.
                (ContractTestLanguage::TypeScript, "gen/ts", false),
                (ContractTestLanguage::Go, "gen/go", true),
                (ContractTestLanguage::Python, "gen/py", true),
            ]
        );
        for suite in &suites {
            assert_eq!(suite.docs_dir, "gen/docs");
            assert_eq!(suite.cases, 1, "one operation samples");
            assert_eq!(suite.refused, 1, "one operation is refused");
        }
        assert_eq!(suites[1].package, "sdk");
        assert!(suites[1].go_verification.is_some());
        let unit = suites[1].compile_unit.as_ref().unwrap();
        assert_eq!(unit.identity, "example.com/items/sdk");
        assert_eq!(unit.entries.len(), 1);
        assert_eq!(unit.entries[0].page, "operations/list-items.md");
    }

    /// Without `StaticDocs`, an SDK that writes its README and reference has the samples those two
    /// files print checked, in its own directory; one that writes no docs has nothing to check.
    #[test]
    fn without_static_docs_only_sdk_docs_have_suites() {
        let plan = Pipeline::new()
            .target(
                decl::GoSdk::new()
                    .module("example.com/items/sdk")
                    .to("gen/go"),
            )
            .plan();
        let suites = super::docs_suites(&plan, &docs_graph()).unwrap();
        assert_eq!(suites.len(), 1);
        assert_eq!(suites[0].docs_dir, "gen/go");
        let unit = suites[0]
            .compile_unit
            .as_ref()
            .expect("a Go SDK has an identity");
        assert!(unit.entries.iter().all(|entry| entry
            .embeds
            .iter()
            .all(|embed| embed.root == crate::docs::verify::PageRoot::Sdk)));
        let quiet = Pipeline::new()
            .target(
                decl::GoSdk::new()
                    .module("example.com/items/sdk")
                    .to("gen/go")
                    .without_docs(),
            )
            .plan();
        assert!(
            super::docs_suites(&quiet, &docs_graph())
                .unwrap()
                .is_empty(),
            "an SDK that writes no docs has no docs suite"
        );
        let docs_alone = Pipeline::new()
            .target(decl::StaticDocs::new().to("gen/docs"))
            .plan();
        assert!(
            super::docs_suites(&docs_alone, &docs_graph())
                .unwrap()
                .is_empty(),
            "docs alone should still build suites"
        );
    }

    /// Without `StaticDocs` no page file is written, so a name `StaticDocs` would refuse — a
    /// reserved device name, a name with no ASCII letter, two subjects on one slug — never stops the
    /// SDK-only docs suites (and with them `gnr8 verify`).
    #[test]
    fn sdk_only_docs_suites_never_refuse_a_page_name() {
        let mut graph = docs_graph();
        graph.operations[0].id = "con".to_string();
        graph.operations[1].id = "注释".to_string();
        let mut twin = graph.operations[0].clone();
        twin.id = "Con".to_string();
        twin.path = "/con".to_string();
        graph.operations.push(twin);
        let plan = Pipeline::new()
            .target(
                decl::GoSdk::new()
                    .module("example.com/items/sdk")
                    .to("gen/go"),
            )
            .plan();
        let suites = super::docs_suites(&plan, &graph).expect("SDK-only suites build");
        assert_eq!(suites.len(), 1);
        let unit = suites[0].compile_unit.as_ref().unwrap();
        assert!(unit
            .entries
            .iter()
            .all(|entry| entry.page == crate::docs::verify::SDK_REFERENCE));
        let with_site = Pipeline::new()
            .target(
                decl::GoSdk::new()
                    .module("example.com/items/sdk")
                    .to("gen/go"),
            )
            .target(decl::StaticDocs::new().to("gen/docs"))
            .plan();
        let err = super::docs_suites(&with_site, &graph).unwrap_err();
        assert!(err.to_string().contains("reserved"), "{err}");
    }

    struct StaticGraphRunner(ApiGraph);

    impl StageRunner for StaticGraphRunner {
        fn load_source(&mut self, _index: usize) -> Result<ApiGraph, CoreError> {
            Ok(self.0.clone())
        }
        fn apply_transforms(
            &mut self,
            _indices: &[usize],
            graph: ApiGraph,
        ) -> Result<ApiGraph, CoreError> {
            Ok(graph)
        }
        fn freeze_graph(&mut self, _graph: &mut ApiGraph) -> Result<(), CoreError> {
            Ok(())
        }
        fn generate_targets(
            &mut self,
            _indices: &[usize],
            artifacts: Vec<Artifact>,
        ) -> Result<Vec<Artifact>, CoreError> {
            Ok(artifacts)
        }
        fn run_posts(
            &mut self,
            _indices: &[usize],
            artifacts: Vec<Artifact>,
        ) -> Result<Vec<Artifact>, CoreError> {
            Ok(artifacts)
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn run_with_options_gates_verification_suites_and_unreached_models() {
        let root = unique_temp_dir("run-with-options");
        std::fs::create_dir_all(root.join(crate::lifecycle::WORKSPACE_DIR).join("cache")).unwrap();
        let cx = Cx::new(root.clone());

        let graph: ApiGraph = serde_json::from_value(serde_json::json!({
            "module": "example.com/app",
            "base_path": "/v1",
            "title": "App",
            "diagnostics": [],
            "security": [],
            "operations": [
                {
                    "id": "getItem",
                    "method": "GET",
                    "path": "/items/{id}",
                    "handler": "GetItem",
                    "params": [
                        {
                            "name": "id",
                            "location": "path",
                            "required": true,
                            "schema": {"type": "primitive", "of": {"prim": "string"}},
                            "provenance": {"file": "a.go", "start_line": 1, "end_line": 1}
                        }
                    ],
                    "request_body": null,
                    "responses": [
                        {
                            "status": 200,
                            "body": {"ref_id": "pkg.Item"},
                            "body_kind": "json"
                        }
                    ],
                    "provenance": {"file": "a.go", "start_line": 1, "end_line": 1}
                }
            ],
            "schemas": [
                {
                    "id": "pkg.Item",
                    "name": "Item",
                    "body": {
                        "type": "object",
                        "of": [
                            {
                                "json_name": "id",
                                "serializer_may_omit": false,
                                "deserializer_accepts_absent": false,
                                "deserializer_accepts_null": false,
                                "serializer_may_emit_null": false,
                                "validator_requires_presence": true,
                                "validator_rejects_null": true,
                                "schema": {"type": "primitive", "of": {"prim": "string"}}
                            }
                        ]
                    },
                    "provenance": {"file": "a.go", "start_line": 2, "end_line": 2}
                },
                {
                    "id": "pkg.Orphan",
                    "name": "Orphan",
                    "body": {"type": "primitive", "of": {"prim": "string"}},
                    "provenance": {"file": "a.go", "start_line": 3, "end_line": 3}
                }
            ]
        }))
        .unwrap();

        let plan = Pipeline::new()
            .source(Custom(CustomSource))
            .target(decl::TsSdk::new().to("sdk/ts").module("@acme/sdk"))
            .plan();

        let make_runner = || StaticGraphRunner(graph.clone());

        let full = super::run_with_options(
            &plan,
            &cx,
            &mut make_runner(),
            None,
            super::RunOptions::all(),
        )
        .unwrap();
        assert_eq!(full.contract_test_suites.len(), 1);
        assert_eq!(full.unreached_models.len(), 1);
        assert_eq!(full.unreached_models[0].schemas, vec!["pkg.Orphan"]);
        assert_eq!(full.timings.emission_memo_hit, Some(false));

        let none = super::run_with_options(
            &plan,
            &cx,
            &mut make_runner(),
            None,
            super::RunOptions::none(),
        )
        .unwrap();
        assert_eq!(none.contract_test_suites.len(), 0);
        assert_eq!(none.cli_help_suites.len(), 0);
        assert_eq!(none.unreached_models.len(), 0);
        assert_eq!(none.timings.emission_memo_hit, Some(true));
        assert_eq!(none.artifacts, full.artifacts);

        let verify_only = super::run_with_options(
            &plan,
            &cx,
            &mut make_runner(),
            None,
            super::RunOptions {
                verification_suites: true,
                unreached_models: false,
            },
        )
        .unwrap();
        assert_eq!(verify_only.contract_test_suites.len(), 1);
        assert_eq!(verify_only.unreached_models.len(), 0);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Every `BuiltinTransform` variant's mutation mask must cover every large `ApiGraph` vector
    /// (`operations`, `schemas`, `diagnostics`) that executing that transform actually mutates.
    ///
    /// Runs every variant (exhaustive match so a new variant cannot bypass this test) against a
    /// populated graph and asserts that any vector excluded from `builtin_transform_mutation_mask`
    /// is strictly equal before and after execution.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn builtin_transform_mutation_masks_match_actual_mutations() {
        use crate::sdk::builtins;
        use gnr8::sdk::stage::PlanStage;
        use gnr8::sdk::BuiltinTransform;

        let base: ApiGraph = serde_json::from_value(serde_json::json!({
            "module": "m",
            "base_path": "/",
            "title": "Docs",
            "diagnostics": [
                {
                    "severity": "WARN",
                    "code": "test.warn",
                    "category": "source",
                    "message": "sample warning",
                    "file": "a.go",
                    "line": 1,
                    "span": {"file": "a.go", "start_line": 1, "end_line": 1}
                }
            ],
            "security": [],
            "operations": [
                {
                    "id": "listItems",
                    "method": "GET",
                    "path": "/items",
                    "handler": "listItems",
                    "params": [
                        {
                            "name": "cursor",
                            "location": "query",
                            "required": false,
                            "schema": {"type": "primitive", "of": {"prim": "string"}},
                            "provenance": {"file": "a.go", "start_line": 1, "end_line": 1}
                        }
                    ],
                    "request_body": null,
                    "responses": [
                        {
                            "status": 200,
                            "body": {"ref_id": "dto.Page"},
                            "body_kind": "json"
                        }
                    ],
                    "provenance": {"file": "a.go", "start_line": 1, "end_line": 1}
                }
            ],
            "schemas": [
                {
                    "id": "dto.Item",
                    "name": "Item",
                    "body": {
                        "type": "object",
                        "of": [
                            {
                                "json_name": "id",
                                "serializer_may_omit": false,
                                "deserializer_accepts_absent": false,
                                "deserializer_accepts_null": false,
                                "serializer_may_emit_null": false,
                                "validator_requires_presence": true,
                                "validator_rejects_null": true,
                                "schema": {"type": "primitive", "of": {"prim": "string"}}
                            }
                        ]
                    },
                    "provenance": {"file": "a.go", "start_line": 2, "end_line": 2}
                },
                {
                    "id": "dto.Page",
                    "name": "Page",
                    "body": {
                        "type": "object",
                        "of": [
                            {
                                "json_name": "items",
                                "serializer_may_omit": false,
                                "deserializer_accepts_absent": false,
                                "deserializer_accepts_null": false,
                                "serializer_may_emit_null": false,
                                "validator_requires_presence": true,
                                "validator_rejects_null": true,
                                "schema": {"type": "array", "of": {"type": "named", "of": "dto.Item"}}
                            },
                            {
                                "json_name": "next_cursor",
                                "serializer_may_omit": true,
                                "deserializer_accepts_absent": true,
                                "deserializer_accepts_null": false,
                                "serializer_may_emit_null": false,
                                "validator_requires_presence": false,
                                "validator_rejects_null": true,
                                "schema": {"type": "primitive", "of": {"prim": "string"}}
                            }
                        ]
                    },
                    "provenance": {"file": "a.go", "start_line": 3, "end_line": 3}
                },
                {
                    "id": "dto.Status",
                    "name": "Status",
                    "body": {"type": "enum", "of": ["open", "closed"]},
                    "provenance": {"file": "a.go", "start_line": 4, "end_line": 4}
                }
            ]
        }))
        .expect("populated test graph deserializes");

        let plan = Pipeline::new()
            .transform(decl::SetBasePath::new("/api"))
            .transform(decl::SetTitle::new("Updated"))
            .transform(decl::OpenApiMetadata::new().version("2.0.0"))
            .transform(decl::DiagnosticPolicy::new())
            .transform(decl::RequireOperationDocs::new())
            .transform(decl::ConfigureSdkRuntime::new())
            .transform(decl::MarkIdempotent::operation("listItems"))
            .transform(decl::ConfigurePagination::cursor(
                decl::OperationSelector::operation("listItems"),
                "cursor",
                "next_cursor",
                "items",
            ))
            .transform(decl::GroupOperations::new())
            .transform(decl::GroupOperations::new().by_path_prefix("/items", "items"))
            .transform(decl::ApplySecurity::bearer("BearerAuth"))
            .transform(decl::ApplySecurity::bearer("BearerScoped").when_path_prefix("/items"))
            .transform(
                decl::DocumentOperation::when(decl::OperationSelector::operation("listItems"))
                    .summary("List every item."),
            )
            .transform(decl::SetOperationSuccessResponse::for_operation(
                "listItems",
                "dto.Item",
            ))
            .transform(decl::SetSchemaFieldType::new(
                "dto.Item",
                "id",
                crate::graph::Type::Primitive(crate::graph::Prim::String),
            ))
            .transform(decl::ApiOverrides::new())
            .transform(decl::SetEnumOrder::explicit("Status", ["closed", "open"]))
            .transform(decl::RenameOperation::new("listItems", "fetchItems"))
            .transform(decl::RenameType::new("Item", "CatalogItem"))
            .plan();

        let mut covered = std::collections::BTreeSet::new();
        for stage in &plan.transforms {
            let PlanStage::Builtin(spec) = stage else {
                continue;
            };
            let variant_name = match spec {
                BuiltinTransform::SetBasePath(_) => "SetBasePath",
                BuiltinTransform::SetTitle(_) => "SetTitle",
                BuiltinTransform::OpenApiMetadata(_) => "OpenApiMetadata",
                BuiltinTransform::DiagnosticPolicy(_) => "DiagnosticPolicy",
                BuiltinTransform::RequireOperationDocs(_) => "RequireOperationDocs",
                BuiltinTransform::ConfigureSdkRuntime(_) => "ConfigureSdkRuntime",
                BuiltinTransform::MarkIdempotent(_) => "MarkIdempotent",
                BuiltinTransform::ConfigurePagination(_) => "ConfigurePagination",
                BuiltinTransform::GroupOperations(_) => "GroupOperations",
                BuiltinTransform::ApplySecurity(_) => "ApplySecurity",
                BuiltinTransform::DocumentOperation(_) => "DocumentOperation",
                BuiltinTransform::SetOperationSuccessResponse(_) => "SetOperationSuccessResponse",
                BuiltinTransform::SetSchemaFieldType(_) => "SetSchemaFieldType",
                BuiltinTransform::ApiOverrides(_) => "ApiOverrides",
                BuiltinTransform::SetEnumOrder(_) => "SetEnumOrder",
                BuiltinTransform::RenameOperation(_) => "RenameOperation",
                BuiltinTransform::RenameType(_) => "RenameType",
            };
            covered.insert(variant_name);
            let mask = super::builtin_transform_mutation_mask(spec);
            let mut before = base.clone();
            if matches!(spec, BuiltinTransform::RequireOperationDocs(_)) {
                before.operations[0].summary = Some("Existing summary.".to_string());
            }
            let mut graph = before.clone();
            builtins::apply_transform(spec, &mut graph, &cx())
                .unwrap_or_else(|err| panic!("transform {variant_name} failed: {err}"));
            if !mask.operations {
                assert_eq!(
                    graph.operations, before.operations,
                    "transform {variant_name} mutated operations without setting mask.operations"
                );
            }
            if !mask.schemas {
                assert_eq!(
                    graph.schemas, before.schemas,
                    "transform {variant_name} mutated schemas without setting mask.schemas"
                );
            }
            if !mask.diagnostics {
                assert_eq!(
                    graph.diagnostics, before.diagnostics,
                    "transform {variant_name} mutated diagnostics without setting mask.diagnostics"
                );
            }
        }
        assert_eq!(
            covered.len(),
            17,
            "all 17 BuiltinTransform variants must be exercised"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn run_graph_only_matches_full_projected_graph_without_calling_targets_or_posts() {
        use super::RunOptions;
        use gnr8::facts::{FieldFact, FieldMeta, Prim, Type};
        use gnr8::graph::{
            Diagnostic, DiagnosticCategory, Operation, Response, Schema, SchemaRef, SourceSpan,
        };
        use gnr8::sdk::stage::PlanStage;
        use std::time::Duration;

        struct ReusedRunner {
            source_graph: ApiGraph,
            allow_emit: bool,
            frozen_or_emitted: bool,
            queued_diagnostics: Vec<Diagnostic>,
        }

        impl StageRunner for ReusedRunner {
            fn load_source(&mut self, _index: usize) -> Result<ApiGraph, CoreError> {
                self.queued_diagnostics.push(Diagnostic {
                    code: "source.note".to_string(),
                    severity: "WARN".to_string(),
                    category: DiagnosticCategory::Schema,
                    message: "stage warning from source".to_string(),
                    file: "routes.go".to_string(),
                    line: 1,
                    span: SourceSpan {
                        file: "routes.go".to_string(),
                        start_line: 1,
                        end_line: 1,
                    },
                    operation: None,
                    schema: None,
                    subject: None,
                });
                Ok(self.source_graph.clone())
            }

            fn apply_transforms(
                &mut self,
                _indices: &[usize],
                mut graph: ApiGraph,
            ) -> Result<ApiGraph, CoreError> {
                if let Some(op) = graph.operations.first_mut() {
                    op.summary = Some("Custom transformed.".to_string());
                }
                Ok(graph)
            }

            fn freeze_graph(&mut self, _graph: &mut ApiGraph) -> Result<(), CoreError> {
                self.frozen_or_emitted = true;
                if self.allow_emit {
                    Ok(())
                } else {
                    Err(CoreError::Protocol {
                        message: "graph-only run must not freeze_graph".to_string(),
                    })
                }
            }

            fn generate_targets(
                &mut self,
                _indices: &[usize],
                artifacts: Vec<Artifact>,
            ) -> Result<Vec<Artifact>, CoreError> {
                self.frozen_or_emitted = true;
                if self.allow_emit {
                    Ok(artifacts)
                } else {
                    Err(CoreError::Protocol {
                        message: "graph-only run must not generate_targets".to_string(),
                    })
                }
            }

            fn run_posts(
                &mut self,
                _indices: &[usize],
                artifacts: Vec<Artifact>,
            ) -> Result<Vec<Artifact>, CoreError> {
                self.frozen_or_emitted = true;
                if self.allow_emit {
                    Ok(artifacts)
                } else {
                    Err(CoreError::Protocol {
                        message: "graph-only run must not run_posts".to_string(),
                    })
                }
            }

            fn take_stage_diagnostics(&mut self) -> Vec<Diagnostic> {
                std::mem::take(&mut self.queued_diagnostics)
            }
        }

        // Build a populated graph whose schema is used in both request and response with
        // direction-asymmetric field flags so `projection::into_generation` performs real splits.
        let source_graph = ApiGraph {
            operations: vec![Operation {
                id: "createItem".to_string(),
                method: "POST".to_string(),
                path: "/items".to_string(),
                handler: "CreateItem".to_string(),
                summary: None,
                description: None,
                group: None,
                middleware: Vec::new(),
                params: Vec::new(),
                request_body: Some(SchemaRef {
                    ref_id: "dto.Item".to_string(),
                    provenance: None,
                }),
                request_body_required: true,
                request_body_content_type: Some("application/json".to_string()),
                request_body_variants: Vec::new(),
                responses: vec![Response {
                    status: 200,
                    body: Some(SchemaRef {
                        ref_id: "dto.Item".to_string(),
                        provenance: None,
                    }),
                    body_kind: "json".to_string(),
                    content_type: Some("application/json".to_string()),
                    content_types: vec!["application/json".to_string()],
                    headers: Vec::new(),
                }],
                security: Vec::new(),
                security_overrides_global: false,
                provenance: SourceSpan {
                    file: "routes.go".to_string(),
                    start_line: 1,
                    end_line: 2,
                },
            }],
            schemas: vec![Schema {
                id: "dto.Item".to_string(),
                name: "Item".to_string(),
                body: Type::Object(vec![FieldFact {
                    json_name: "id".to_string(),
                    serializer_may_omit: true,
                    deserializer_accepts_absent: false,
                    deserializer_accepts_null: false,
                    serializer_may_emit_null: false,
                    validator_requires_presence: true,
                    validator_rejects_null: true,
                    schema: Type::Primitive(Prim::String),
                    description: None,
                    example: None,
                    meta: FieldMeta::default(),
                }]),
                enum_source_order: Vec::new(),
                provenance: SourceSpan {
                    file: "dto.go".to_string(),
                    start_line: 1,
                    end_line: 2,
                },
            }],
            ..ApiGraph::default()
        };

        let mut plan = StagePlan::default();
        plan.sources.push(PlanStage::Custom {
            index: 0,
            label: "FakeSource".to_string(),
            output_anchors: Vec::new(),
            readiness_targets: Vec::new(),
        });
        plan.transforms.push(PlanStage::Custom {
            index: 0,
            label: "CustomSummary".to_string(),
            output_anchors: Vec::new(),
            readiness_targets: Vec::new(),
        });
        plan.transforms
            .push(PlanStage::Builtin(gnr8::sdk::BuiltinTransform::SetTitle(
                gnr8::sdk::prelude::SetTitle::new("Projected"),
            )));
        plan.targets.push(PlanStage::Custom {
            index: 0,
            label: "CustomTarget".to_string(),
            output_anchors: Vec::new(),
            readiness_targets: Vec::new(),
        });
        plan.posts.push(PlanStage::Custom {
            index: 0,
            label: "CustomPost".to_string(),
            output_anchors: Vec::new(),
            readiness_targets: Vec::new(),
        });

        let mut runner = ReusedRunner {
            source_graph,
            allow_emit: true,
            frozen_or_emitted: false,
            queued_diagnostics: Vec::new(),
        };

        // Consecutive full -> graph-only -> full runs on one reused runner must produce identical
        // projected graphs and drain stage diagnostics cleanly (1, 1, 1 — never 1, 0, 2).
        let full1 = super::run_with_options(&plan, &cx(), &mut runner, None, RunOptions::none())
            .expect("first full run");
        assert_eq!(full1.diagnostics.len(), 1);
        assert!(full1.graph.schemas.len() >= 2, "expected directional split");

        runner.allow_emit = false;
        runner.frozen_or_emitted = false;
        let graph_only = super::run_graph_only(&plan, &cx(), &mut runner, None)
            .expect("graph-only run succeeds without invoking targets or posts");
        assert!(!runner.frozen_or_emitted);
        assert_eq!(graph_only.graph, full1.graph);
        assert_eq!(graph_only.diagnostics, full1.diagnostics);
        assert_eq!(graph_only.timings.emit, Duration::ZERO);
        assert_eq!(graph_only.timings.posts, Duration::ZERO);
        assert_eq!(graph_only.timings.emission_memo_hit, None);

        runner.allow_emit = true;
        let full2 = super::run_with_options(&plan, &cx(), &mut runner, None, RunOptions::none())
            .expect("second full run after graph-only");
        assert_eq!(full2.graph, full1.graph);
        assert_eq!(full2.diagnostics.len(), 1);

        // A failing graph-only run (for example a failing transform after source loaded a
        // diagnostic) must also drain stage diagnostics so a subsequent retry sees only its own.
        let mut failing_plan = plan.clone();
        failing_plan.transforms.push(PlanStage::Builtin(
            gnr8::sdk::BuiltinTransform::SetBasePath(gnr8::sdk::prelude::SetBasePath::new(
                "missing-leading-slash",
            )),
        ));
        runner.allow_emit = false;
        let err = super::run_graph_only(&failing_plan, &cx(), &mut runner, None)
            .expect_err("invalid base path transform must fail");
        assert!(err.to_string().contains("base path"), "{err}");

        let retry = super::run_graph_only(&plan, &cx(), &mut runner, None)
            .expect("retry after failed graph-only run");
        assert_eq!(
            retry.diagnostics.len(),
            1,
            "failed graph-only run must not leak diagnostics into subsequent retries"
        );

        runner.allow_emit = true;
        let full_err =
            super::run_with_options(&failing_plan, &cx(), &mut runner, None, RunOptions::none())
                .expect_err("invalid base path transform must fail in full run too");
        assert!(full_err.to_string().contains("base path"), "{full_err}");
        let full_retry =
            super::run_with_options(&plan, &cx(), &mut runner, None, RunOptions::none())
                .expect("retry after failed full run");
        assert_eq!(
            full_retry.diagnostics.len(),
            1,
            "failed full run must not leak diagnostics into subsequent retries"
        );
    }
}
