//! Execution of the built-in pipeline stages the SDK only *declares*.
//!
//! A project's `.gnr8/` crate composes `GoGin::new().inputs(["."])` — plain configuration data from
//! the thin `gnr8` SDK. Nothing in that crate knows how to run it. This module is where a
//! declaration becomes work: it holds the four execution traits, one implementation per built-in,
//! and the `match` that dispatches a serialized declaration to the right one.
//!
//! CRITICAL (AGENTS.md rules 2 & 3): these NEVER re-implement extraction, lowering, or SDK emission,
//! and they NEVER add a second source for a fact or a fallback path. A source calls
//! [`crate::analyze::build_graph`]; a target reads the graph metadata a transform set and calls the
//! existing [`crate::lower::to_openapi`] / [`crate::gosdk::generate`]; a transform mutates the one
//! graph. One deterministic path per fact.

// User-facing prose dense with proper nouns (Gin, OpenAPI, SDK, apiKey, ...); allow doc_markdown
// module-wide (mirrors the rest of the framework surface).
#![allow(clippy::doc_markdown)]

/// Every built-in declaration, re-exported so `crate::sdk::builtins::GoGin` names the one definition
/// in the SDK rather than a second copy here.
pub use gnr8::sdk::builtins::*;
use gnr8::sdk::{
    Artifacts, BuiltinPost, BuiltinSource, BuiltinTarget, BuiltinTransform, Cx, ReadinessKind,
    ReadinessTarget,
};

use crate::analyze::facts::LiteralValue;
use crate::analyze::helper::ExtractorIdentity;
use crate::graph::direction::SchemaAdjacency;
use crate::graph::exclusion::{
    target_view_with_adjacency, unreached_schema_ids, validate_target_view, Models,
};
use crate::graph::{
    ApiGraph, DiagnosticCategory, Field, MediaExample, OperationDocsPolicy, OperationRuntimePolicy,
    PaginationMode, PaginationPolicy, Response, ResponseDocsPolicy, RuntimeHookKind, Schema,
    SchemaRef, SchemaUse, SchemaUseRoot, Type,
};
use crate::lower::model::{OpenApiDoc, SchemaObject};
use crate::sdk::docs::write_sdk_docs;
use crate::sdk::emit_common::{kebab, quoted_string_literal};
use crate::sdk::model::SdkModel;
use crate::sdk::model_style::PyModelStyle;
use crate::sdk::{
    digest_file_bytes, hash_file_digests, resolved_lexically, UNREADABLE_FILE_DIGEST,
};
use crate::store::{Namespace, Store};
use crate::verify::{
    CliHelpSuite, CliHelpTarget, ContractTestLanguage, ContractTestSuite, GoVerificationModule,
};
use crate::CoreError;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Run a declared source.
pub trait SourceExec {
    /// Load the API graph this declaration describes.
    ///
    /// `store` is the machine's shared cache when this run has one. A source that memoizes its
    /// analysis publishes to it and reads from it under the key it already computes; a source with
    /// nothing to memoize ignores it.
    ///
    /// # Errors
    ///
    /// Returns the source's own typed failure (a missing toolchain, an unreadable tree, …).
    fn load(&self, cx: &Cx, store: Option<&Store>) -> Result<ApiGraph, CoreError>;
}

/// Apply a declared transform.
pub trait TransformExec {
    /// Mutate `ir` in place.
    ///
    /// # Errors
    ///
    /// Returns the transform's own typed failure (an invalid declaration, a rename collision, …).
    fn apply(&self, ir: &mut ApiGraph, cx: &Cx) -> Result<(), CoreError>;
}

/// Generate a declared target.
pub trait TargetExec {
    /// Generate this target's files into `out`.
    ///
    /// # Errors
    ///
    /// Returns the target's own typed failure (a fact it cannot represent, a formatter failure, …).
    ///
    /// `store` is the machine-global store, for a target that keeps a derived record a fresh
    /// checkout would otherwise have to recompute. It is handed to every target for the same reason
    /// [`load_source`] hands it to every source: which of them keep one is their own business, and
    /// a target that keeps none simply ignores it. `None` means sharing is off for this run.
    fn generate(
        &self,
        ir: &ApiGraph,
        out: &mut Artifacts,
        cx: &Cx,
        store: Option<&Store>,
    ) -> Result<(), CoreError>;

    /// The project-relative output path(s) this target writes — its loop-safety anchors.
    fn output_anchors(&self) -> Vec<String> {
        Vec::new()
    }

    /// Generated targets `gnr8 doctor` can validate with a built-in readiness check.
    fn readiness_targets(&self) -> Vec<ReadinessTarget> {
        Vec::new()
    }

    /// The generated contract-test suites `gnr8 verify` can run for this target.
    ///
    /// Takes the graph because a suite reports how many cases the sampler drew from it, and the
    /// sampler is the single place that decides (`crate::verify`).
    ///
    /// # Errors
    ///
    /// Returns the target's own typed failure when the graph carries a fact the planner rejects.
    fn contract_test_suites(&self, ir: &ApiGraph) -> Result<Vec<ContractTestSuite>, CoreError> {
        let _ = ir;
        Ok(Vec::new())
    }
}

/// The built-in target declarations of the plan being run, in plan order.
///
/// A target only ever sees its own declaration, except `StaticDocs`: its code samples cover exactly
/// the SDK targets the same pipeline declares, and it refuses an OpenAPI schema patch that would make
/// the published document disagree with its pages, so it reads those declarations — never their
/// output, which keeps every built-in a pure function of the frozen graph plus declarations.
#[derive(Debug, Clone, Copy)]
pub struct PlanTargets<'a> {
    targets: &'a [(usize, &'a BuiltinTarget)],
}

/// A sibling SDK target a docs page can render calls for.
#[derive(Debug, Clone, Copy)]
pub enum SiblingSdk<'a> {
    /// A Go SDK declaration.
    Go(&'a GoSdk),
    /// A Python SDK declaration.
    Python(&'a PySdk),
    /// A TypeScript SDK declaration.
    TypeScript(&'a TsSdk),
}

impl<'a> SiblingSdk<'a> {
    /// The SDK declaration `spec` is, if it is one.
    #[must_use]
    pub fn of(spec: &'a BuiltinTarget) -> Option<Self> {
        match spec {
            BuiltinTarget::GoSdk(t) => Some(Self::Go(t)),
            BuiltinTarget::PySdk(t) => Some(Self::Python(t)),
            BuiltinTarget::TsSdk(t) => Some(Self::TypeScript(t)),
            BuiltinTarget::OpenApi31(_)
            | BuiltinTarget::OpenApi31Json(_)
            | BuiltinTarget::StaticFiles(_)
            | BuiltinTarget::StaticDocs(_)
            | BuiltinTarget::RustModels(_) => None,
        }
    }

    /// The language is a property of the variant, never a second argument.
    #[must_use]
    pub fn language(&self) -> ContractTestLanguage {
        match self {
            Self::Go(_) => ContractTestLanguage::Go,
            Self::Python(_) => ContractTestLanguage::Python,
            Self::TypeScript(_) => ContractTestLanguage::TypeScript,
        }
    }

    /// The declaration's output directory, exactly as declared.
    #[must_use]
    pub fn dir(&self) -> &str {
        match self {
            Self::Go(t) => &t.dir,
            Self::Python(t) => &t.dir,
            Self::TypeScript(t) => &t.dir,
        }
    }

    /// Whether the target writes its `README.md` and `reference.md` (`SdkDocs`).
    #[must_use]
    pub fn emits_docs(&self) -> bool {
        let docs = match self {
            Self::Go(t) => &t.docs,
            Self::Python(t) => &t.docs,
            Self::TypeScript(t) => &t.docs,
        };
        !docs.is_none()
    }

    /// The operations the declaration leaves out.
    #[must_use]
    pub fn excluded_operations(&self) -> &[OperationSelector] {
        match self {
            Self::Go(t) => &t.excluded_operations,
            Self::Python(t) => &t.excluded_operations,
            Self::TypeScript(t) => &t.excluded_operations,
        }
    }

    /// The declaration's stage name, as host diagnostics spell it.
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::Go(_) => "GoSdk",
            Self::Python(_) => "PySdk",
            Self::TypeScript(_) => "TsSdk",
        }
    }

    fn models(&self) -> Result<Models<'_>, CoreError> {
        let (roots, all_models, registered) = match self {
            Self::Go(t) => (&t.model_roots, t.all_models, t.registered_schema_roots),
            Self::Python(t) => (&t.model_roots, t.all_models, t.registered_schema_roots),
            Self::TypeScript(t) => (&t.model_roots, t.all_models, t.registered_schema_roots),
        };
        match (all_models, roots.as_slice(), registered) {
            (false, roots, registered) => Ok(Models::Reached { roots, registered }),
            (true, [], true) => Ok(Models::All),
            (true, [root, ..], _) => Err(CoreError::Config {
                message: format!(
                    "{} emits every model with `all_models()`, so its model root {root:?} \
                     has no effect; remove one of them",
                    self.label()
                ),
            }),
            (true, [], false) => Err(CoreError::Config {
                message: format!(
                    "{} emits every model with `all_models()`, so \
                     `without_registered_schema_roots()` has no effect; remove one of them",
                    self.label()
                ),
            }),
        }
    }

    /// Whether this SDK target filters models (`!all_models`) or excludes operations.
    #[must_use]
    pub(crate) fn needs_schema_adjacency(&self) -> bool {
        let all_models = match self {
            Self::Go(t) => t.all_models,
            Self::Python(t) => t.all_models,
            Self::TypeScript(t) => t.all_models,
        };
        !all_models || !self.excluded_operations().is_empty()
    }

    /// The graph this SDK reads: the operations it emits and the models they reach, together with
    /// the model roots it declares and, unless it opts out, the registered non-HTTP schemas, or
    /// every model with `all_models`, reusing a precomputed [`SchemaAdjacency`] for `ir` when
    /// available.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::Config`] when an exclusion matches no operation, a model root names no
    /// schema or several, or the declaration sets `all_models` beside a model root or
    /// `without_registered_schema_roots`.
    pub(crate) fn view_with_adjacency<'g>(
        &self,
        ir: &'g ApiGraph,
        adj: Option<&SchemaAdjacency<'g>>,
    ) -> Result<std::borrow::Cow<'g, ApiGraph>, CoreError> {
        target_view_with_adjacency(
            ir,
            self.excluded_operations(),
            self.models()?,
            self.label(),
            adj,
        )
    }

    /// Same as [`Self::view_with_adjacency`], validating exclusions and model roots without
    /// building [`SchemaAdjacency`] or cloning the graph.
    pub(crate) fn validate_view(&self, ir: &ApiGraph) -> Result<(), CoreError> {
        validate_target_view(ir, self.excluded_operations(), self.models()?, self.label())
    }

    /// The schemas this SDK leaves out only because its operations and model roots do not reach
    /// them: those `all_models` would emit and [`Self::view_with_adjacency`] does not. Empty with
    /// `all_models`.
    ///
    /// # Errors
    ///
    /// Returns the same configuration errors as [`Self::view_with_adjacency`].
    pub fn unreached_models(&self, ir: &ApiGraph) -> Result<Vec<String>, CoreError> {
        self.unreached_models_with_adjacency(ir, None)
    }

    /// Same as [`Self::unreached_models`], reusing a precomputed [`SchemaAdjacency`] for `ir`.
    pub(crate) fn unreached_models_with_adjacency<'g>(
        &self,
        ir: &'g ApiGraph,
        adj: Option<&SchemaAdjacency<'g>>,
    ) -> Result<Vec<String>, CoreError> {
        unreached_schema_ids(
            ir,
            self.excluded_operations(),
            self.models()?,
            self.label(),
            adj,
        )
    }
}

impl<'a> PlanTargets<'a> {
    /// The built-in targets of one plan, with their plan positions, in plan order.
    #[must_use]
    pub fn new(targets: &'a [(usize, &'a BuiltinTarget)]) -> Self {
        Self { targets }
    }

    /// Every Go/Python/TypeScript SDK declaration, in plan order.
    pub fn sdks(&self) -> impl Iterator<Item = SiblingSdk<'a>> + 'a {
        self.targets
            .iter()
            .filter_map(|(_, spec)| SiblingSdk::of(spec))
    }

    /// Every schema patch an OpenAPI target declares, with that target's stage name, in plan
    /// order. A docs output (`StaticDocs`, an SDK's `reference.md`) reads these only to refuse a
    /// patch that would make the published document disagree with it; it never applies one.
    pub fn openapi_schema_patches(
        &self,
    ) -> impl Iterator<Item = (&'static str, &'a OpenApiSchemaPatch)> + 'a {
        self.targets
            .iter()
            .flat_map(|(_, spec)| -> Box<dyn Iterator<Item = _> + 'a> {
                match *spec {
                    BuiltinTarget::OpenApi31(t) => {
                        Box::new(t.schema_patches.iter().map(|patch| ("OpenApi31", patch)))
                    }
                    BuiltinTarget::OpenApi31Json(t) => Box::new(
                        t.schema_patches
                            .iter()
                            .map(|patch| ("OpenApi31Json", patch)),
                    ),
                    BuiltinTarget::GoSdk(_)
                    | BuiltinTarget::PySdk(_)
                    | BuiltinTarget::TsSdk(_)
                    | BuiltinTarget::RustModels(_)
                    | BuiltinTarget::StaticFiles(_)
                    | BuiltinTarget::StaticDocs(_) => Box::new(std::iter::empty()),
                }
            })
    }
}

/// Run a declared post-processor.
pub trait PostExec {
    /// Rewrite `out` in place.
    ///
    /// # Errors
    ///
    /// Returns the post-processor's own typed failure.
    fn run(&self, out: &mut Artifacts, cx: &Cx) -> Result<(), CoreError>;
}

/// Validation a pagination declaration must pass before it edits the graph.
trait PaginationChecks {
    fn validate(&self) -> Result<(), CoreError>;
    fn validate_operation_params(&self, op: &crate::graph::Operation) -> Result<(), CoreError>;
    fn required_request_params(&self) -> Vec<&str>;
}

/// Validation an operation-documentation declaration must pass before it edits the graph.
trait DocumentOperationChecks {
    fn validate(&self) -> Result<(), CoreError>;
}

/// Resolution of a static-file declaration's source tree.
trait StaticFilesSources {
    fn static_source_files(&self, cx: &Cx) -> Result<(PathBuf, Vec<String>), CoreError>;
}

/// Execution of a formatter declaration inside a staging directory.
trait FormatCommandRun {
    fn run_in_temp(&self, out: &mut Artifacts, temp: &Path) -> Result<(), CoreError>;
}

// ---------------------------------------------------------------------------------------------------
// Source
// ---------------------------------------------------------------------------------------------------

impl SourceExec for GoGin {
    fn load(&self, cx: &Cx, store: Option<&Store>) -> Result<ApiGraph, CoreError> {
        // Exactly one input dir for now (mirrors the lifecycle single-input PoC restriction): reject
        // zero or many with a clear typed error rather than silently analyzing the first (D-02).
        let input = match self.inputs.as_slice() {
            [single] => single,
            [] => {
                return Err(CoreError::Config {
                    message:
                        "GoGin source has no inputs — call .inputs([\".\"]) with one source dir"
                            .to_string(),
                });
            }
            many => {
                return Err(CoreError::Config {
                    message: format!(
                        "GoGin source lists {} inputs, but multi-input analysis is not yet supported \
                         — configure exactly one source dir",
                        many.len()
                    ),
                });
            }
        };
        // Resolve the input against the project root so a relative input analyzes the PROJECT, not the
        // process cwd (an absolute input is left as-is by `Path::join`). This matches the lifecycle's
        // input-resolution and keeps span provenance relative to the same root.
        let resolved = cx.project_root.join(input);
        // Resolve the target FIRST so a missing input dir reports itself, rather than surfacing as
        // a failed `go env` spawn from inside the identity below.
        let target = crate::analyze::helper::resolve_target(&resolved.to_string_lossy())?;
        let mut all_patterns = Vec::with_capacity(
            self.route_package_patterns.len() + self.schema_package_patterns.len(),
        );
        all_patterns.extend(self.route_package_patterns.iter().cloned());
        all_patterns.extend(self.schema_package_patterns.iter().cloned());
        // ONE resolution of what will extract — the compiled helper plus the module's own `go env`
        // reading — used for the cache key AND for the run. Resolving it twice, or predicting the
        // helper from `go env` rather than naming it, is what let a broken extraction be cached
        // and then reported as up to date (issue #67).
        // Naming the extractor means a `go env` probe and hashing the compiled helper; keying the
        // cache means walking and hashing the analyzed module. Neither needs the other's answer, so
        // they are read at the same time.
        let has_unbounded_pattern = all_patterns
            .iter()
            .any(|pattern| pattern_escapes_or_unbounded(pattern));
        let (extractor, scope_surface) = crate::parallel::join(
            || crate::analyze::helper::goextract_identity(&target, store),
            || {
                if has_unbounded_pattern {
                    Ok(None)
                } else {
                    Ok(go_gin_scope_surface(&resolved, cx))
                }
            },
        )?;
        let cache_key = go_gin_cache_key_for_load(
            &resolved,
            &self.route_package_patterns,
            &self.schema_package_patterns,
            &extractor,
            cx,
            scope_surface.as_ref(),
        );
        let active_surface = cache_key.as_ref().and(scope_surface.as_ref());
        let local_binding = active_surface.map(|surface| {
            LocalProvenanceBinding::new(
                &surface.canon_project_root,
                extractor.goroot(),
                extractor.gomodcache(),
            )
        });
        if let (Some(key), Some(surface)) = (cache_key.as_ref(), active_surface) {
            if let Some(cached) =
                load_go_gin_cache(cx, &key.key, store, Some(surface), local_binding.as_ref())
            {
                return Ok(cached);
            }
        }
        let pre_rep_digests = active_surface
            .and_then(|surface| snapshot_external_replacement_digests(surface, &cx.project_root));
        let loaded = crate::analyze::build_go_graph_with_package_scopes(
            &target,
            &extractor,
            &self.route_package_patterns,
            &self.schema_package_patterns,
        )?;
        if loaded.env_bracket_valid {
            if let (Some(key), Some(surface)) = (cache_key.as_ref(), active_surface) {
                commit_go_gin_cache(
                    &resolved,
                    cx,
                    store,
                    surface,
                    key,
                    pre_rep_digests.as_ref(),
                    &extractor,
                    local_binding.as_ref(),
                    &loaded,
                    &self.route_package_patterns,
                    &self.schema_package_patterns,
                );
            }
        }
        Ok(loaded.graph)
    }
}

#[allow(clippy::too_many_arguments)]
fn commit_go_gin_cache(
    resolved: &Path,
    cx: &Cx,
    store: Option<&Store>,
    surface: &GoScopeSurface,
    key: &GoGinCacheKey,
    pre_rep_digests: Option<&HashMap<(String, String), String>>,
    extractor: &ExtractorIdentity,
    local_binding: Option<&LocalProvenanceBinding>,
    loaded: &crate::analyze::LoadedGoGraph,
    route_package_patterns: &[String],
    schema_package_patterns: &[String],
) {
    if loaded.loaded_has_embed || loaded.loaded_external_deps_digest.is_empty() {
        return;
    }
    let Some((resolved_closure, used_replacements)) = verify_go_gin_cache_bracket(
        resolved,
        cx,
        surface,
        &key.rel_pattern_dirs,
        pre_rep_digests,
        &loaded.graph.module,
        &loaded.loaded_modules,
        &loaded.loaded_package_dirs,
        &loaded.loaded_route_root_dirs,
        &loaded.loaded_schema_root_dirs,
        &loaded.loaded_package_paths,
        &loaded.loaded_parsed_local_files,
        &loaded.graph.diagnostics,
        loaded.loaded_has_cgo,
        loaded.loaded_vendor_dir_present,
        &loaded.loaded_rel_pattern_dirs_digest,
        route_package_patterns,
        schema_package_patterns,
    ) else {
        return;
    };
    let Some(external_root_deps) = compute_external_root_deps_digest(
        extractor.goroot(),
        &loaded.loaded_goroot_rel_dirs,
        extractor.gomodcache(),
        &loaded.loaded_gomodcache_rel_dirs,
        &loaded.loaded_gomodcache_meta_rel_paths,
        &loaded.loaded_package_paths,
        &loaded.loaded_gomodcache_shadow_rel_paths,
    ) else {
        return;
    };
    if external_root_deps.digest != loaded.loaded_external_deps_digest {
        return;
    }
    save_go_gin_cache_with_replacements(
        cx,
        &key.key,
        store,
        resolved_closure,
        &used_replacements,
        &external_root_deps,
        local_binding,
        loaded.loaded_has_adjusted_positions,
        &loaded.graph,
    );
}

fn single_input_cache_root(
    project_root: &Path,
    inputs: &[String],
) -> Option<Vec<std::path::PathBuf>> {
    let [single] = inputs else {
        return None;
    };
    Some(vec![project_root.join(single)])
}

/// The envelope schema version for a stored Go source-analysis graph.
const GO_GIN_SOURCE_CACHE_VERSION: u32 = 8;

/// Relative path segments beneath `project_root` for project-local Go source cache entries.
const GO_GIN_LOCAL_CACHE_SEGMENTS: [&str; 4] = [
    crate::lifecycle::WORKSPACE_DIR,
    "cache",
    "sources",
    "go-gin",
];

/// Maximum serialized Go source cache entry size (128 MiB) accepted from disk or `Store`.
const MAX_GO_GIN_SOURCE_CACHE_BYTES: u64 = 128 * 1024 * 1024;

/// One local `replace` module directory whose full contents contributed to a cached extraction.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct RecordedReplacementDigest {
    module_path: String,
    dir: String,
    digest: String,
}

/// Local machine environment bindings for a project-local Go source cache entry whose graph
/// carries non-portable absolute provenance (stored only in `.gnr8/cache`, never in `Store`).
///
/// Captures `checkout_root`, `goroot`, and `gomodcache` (plus their canonical paths when present)
/// so moving the checkout or switching `GOMODCACHE`/`GOROOT` never reuses stale absolute spans.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct LocalProvenanceBinding {
    checkout_root: String,
    goroot: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    canon_goroot: Option<String>,
    gomodcache: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    canon_gomodcache: Option<String>,
}

impl LocalProvenanceBinding {
    fn new(canon_checkout_root: &Path, goroot: &str, gomodcache: &str) -> Self {
        let canon_opt = |p: &str| {
            (!p.is_empty())
                .then(|| std::fs::canonicalize(p).ok())
                .flatten()
                .map(|c| c.to_string_lossy().into_owned())
        };
        Self {
            checkout_root: canon_checkout_root.to_string_lossy().into_owned(),
            goroot: goroot.to_string(),
            canon_goroot: canon_opt(goroot),
            gomodcache: gomodcache.to_string(),
            canon_gomodcache: canon_opt(gomodcache),
        }
    }
}

/// Digests of the loaded package directories under `GOROOT` and `GOMODCACHE`, downloaded module
/// cache metadata (`.mod`, `.ziphash`, absent `.partial`), and `GOROOT` shadowing probes for every
/// loaded package import path (all stored as portable root-relative paths) so cache hits verify
/// that external toolchain/module-cache state still matches on disk before returning a cached graph.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ExternalRootDepsDigest {
    goroot_rel_dirs: Vec<String>,
    gomodcache_rel_dirs: Vec<String>,
    gomodcache_meta_rel_paths: Vec<String>,
    goroot_shadow_paths: Vec<String>,
    gomodcache_shadow_rel_paths: Vec<String>,
    digest: String,
}

impl ExternalRootDepsDigest {
    fn empty() -> Self {
        let mut h = Sha256::new();
        h.update(b"gnr8-go-ext-deps-v6\0");
        h.update(b"goroot-dirs\0");
        h.update(b"gomodcache-dirs\0");
        h.update(b"gomodcache-meta\0");
        h.update(b"goroot-shadow\0");
        h.update(b"gomodcache-shadow\0");
        Self {
            goroot_rel_dirs: Vec::new(),
            gomodcache_rel_dirs: Vec::new(),
            gomodcache_meta_rel_paths: Vec::new(),
            goroot_shadow_paths: Vec::new(),
            gomodcache_shadow_rel_paths: Vec::new(),
            digest: h.finalize_hex(),
        }
    }
}

/// One stored Go source-analysis result, with the key and resolved local replacement digests it was
/// computed under.
///
/// The key is recorded INSIDE the entry, not just in its file name, so a restored or rewritten
/// cache directory cannot present an entry as an answer to a question it did not answer.
#[derive(Debug, serde::Deserialize)]
struct GoGinSourceCacheEntry {
    version: u32,
    key: String,
    resolved_closure: bool,
    used_replacements: Vec<RecordedReplacementDigest>,
    external_root_deps: ExternalRootDepsDigest,
    /// Local checkout/toolchain binding for entries whose graph contains non-portable absolute
    /// provenance (stored in project-local `.gnr8/cache` only, never in `Store`). `None` for
    /// checkout-independent entries.
    #[serde(default)]
    local_binding: Option<LocalProvenanceBinding>,
    graph: ApiGraph,
}

/// The write side of [`GoGinSourceCacheEntry`], borrowing the graph it stores.
#[derive(Debug, serde::Serialize)]
struct GoGinSourceCacheRecord<'a> {
    version: u32,
    key: &'a str,
    resolved_closure: bool,
    used_replacements: &'a [RecordedReplacementDigest],
    external_root_deps: &'a ExternalRootDepsDigest,
    #[serde(skip_serializing_if = "Option::is_none")]
    local_binding: Option<&'a LocalProvenanceBinding>,
    graph: &'a ApiGraph,
}

/// One local filesystem `replace` directive in the main module's `go.mod`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct LocalReplacement {
    module_path: String,
    dir: PathBuf,
    raw_target: String,
}

/// One external local replacement tracked independently of `main_digest`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ExternalReplacement {
    rep: LocalReplacement,
    /// When true, the replacement cannot be safely omitted even if absent from `loaded_modules`
    /// (for example, it lives under a skipped/symlinked directory inside `scope` or traverses a
    /// symlink whose reachability cannot be bounded strictly by module closure).
    must_hash_conservatively: bool,
}

/// The bounded Go module input surface computed prior to looking up the source cache.
#[derive(Debug, Clone)]
struct GoScopeSurface {
    scope: PathBuf,
    canon_project_root: PathBuf,
    main_module_path: Option<String>,
    remote_module_paths: Vec<String>,
    main_digest: String,
    /// Whether any non-test source or companion file in `scope` may invoke cgo (requiring full
    /// hashing of `*_test.go` files across both `scope` and used replacements).
    main_has_cgo: bool,
    /// Whether `scope/vendor` existed as a real non-symlink directory when `main_digest` was taken.
    main_vendor_dir_present: bool,
    /// Directories actually visited while hashing `main_digest` (both lexical and root-canonical),
    /// used to prove every loaded local package directory was enumerated and never skipped beneath
    /// e.g. `.git`, `.gnr8`, or an unwalked directory symlink.
    main_visited_dirs: Vec<PathBuf>,
    /// Symlinked directories encountered under `scope` that were NOT walked (recorded in
    /// `main_digest` so removal/retargeting/replacement still invalidates).
    main_unwalked_symlink_dirs: Vec<PathBuf>,
    /// Every local replacement declared in the main module's `go.mod` (including those covered by
    /// `main_digest`), so unwalked symlinks inside in-scope replacements are checked under
    /// the replacement's Go module path as well as the main module's path.
    all_local_replacements: Vec<LocalReplacement>,
    /// Local replacement directories not proven to be enumerated by `main_digest` (either outside
    /// `scope` or reached through a symlinked/skipped directory inside `scope`).
    external_replacements: Vec<ExternalReplacement>,
    /// Digest over all local replacement declarations, resolved canonical targets, and each
    /// replacement's `go.mod` manifest.
    replacement_manifests_digest: String,
    /// Per-file SHA-256 hex digests of Go sources, test files, and manifests under `scope`
    /// (populated only during post-extraction cache bracketing to reject ABA source/manifest edits).
    main_full_go_file_sha256: HashMap<PathBuf, String>,
    /// Local `.go` files (both non-test and `*_test.go`, excluding `.`/`_`-prefixed names) under
    /// `scope` as `(parent_dir, file_path)` pairs (populated only during post-extraction cache
    /// bracketing to reject temporary-deletion ABA races).
    main_local_go_files: Vec<(PathBuf, PathBuf)>,
}

/// Whether `ancestor` itself and every path component down to `descendant` are real, non-symlinked
/// directories not in the skipped set (`.git`, `.gnr8`).
///
/// Only inspects `ancestor` and descendants below it (never parent directories above `ancestor`),
/// so OS temp symlinks above `project_root` (such as `/var -> /private/var` on macOS) stay valid
/// while symlinked project/module roots or inputs beneath `.git`/`.gnr8` are rejected.
fn path_from_ancestor_is_real_unskipped(ancestor: &Path, descendant: &Path) -> bool {
    let Ok(rel) = descendant.strip_prefix(ancestor) else {
        return false;
    };
    let mut cur = ancestor.to_path_buf();
    let Ok(anc_meta) = std::fs::symlink_metadata(&cur) else {
        return false;
    };
    if anc_meta.file_type().is_symlink() || !anc_meta.file_type().is_dir() {
        return false;
    }
    for comp in rel.components() {
        let Component::Normal(seg) = comp else {
            return false;
        };
        let Some(name) = seg.to_str() else {
            return false;
        };
        if matches!(name, ".git" | ".gnr8") {
            return false;
        }
        cur.push(seg);
        let Ok(meta) = std::fs::symlink_metadata(&cur) else {
            return false;
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            return false;
        }
    }
    true
}

/// The Go module directory whose full contents are the extractor's provable input surface.
///
/// `go/packages` type-checks the input packages together with everything they import, so the
/// analyzed facts depend on the whole enclosing module — not only on the configured input dir. The
/// scope is therefore the nearest `go.mod` at or above `input`, and the walk stops at the project
/// root: a module rooted ABOVE the project has inputs gnr8 cannot enumerate, so it gets no cache
/// (slower, never wrong) rather than a key that silently ignores them.
fn go_gin_cache_scope(project_root: &Path, input: &Path) -> Option<PathBuf> {
    // Containment must be provable from the path itself: a `..` component, symlinked module/project
    // root, or skipped-dir input means the input surface cannot be bounded lexically.
    if input.components().any(|part| part == Component::ParentDir)
        || !input.starts_with(project_root)
        || !path_from_ancestor_is_real_unskipped(project_root, input)
        || in_go_workspace(input)
    {
        return None;
    }
    let mut dir = input;
    loop {
        if dir.join("go.mod").is_file() {
            return Some(dir.to_path_buf());
        }
        if dir == project_root {
            return None;
        }
        dir = dir.parent()?;
    }
}

/// Tokenize one `go.mod` line (stripping `//` comments outside quotes) supporting Go double-quoted
/// (`"..."`) and raw backtick-quoted (`` `...` ``) strings. Returns `None` on malformed quoting.
struct GoModToken {
    text: String,
    quoted: bool,
}

impl GoModToken {
    fn is_lparen(&self) -> bool {
        !self.quoted && self.text == "("
    }

    fn is_rparen(&self) -> bool {
        !self.quoted && self.text == ")"
    }

    fn is_arrow(&self) -> bool {
        !self.quoted && self.text == "=>"
    }

    fn is_keyword(&self, kw: &str) -> bool {
        !self.quoted && self.text == kw
    }
}

fn tokenize_go_mod_line(line: &str) -> Option<Vec<GoModToken>> {
    let bytes = line.as_bytes();
    let mut pos = 0;
    let mut tokens = Vec::new();
    while pos < bytes.len() {
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }
        if bytes[pos] == b'/' && pos + 1 < bytes.len() && bytes[pos + 1] == b'/' {
            break;
        }
        if bytes[pos] == b'(' || bytes[pos] == b')' {
            tokens.push(GoModToken {
                text: (bytes[pos] as char).to_string(),
                quoted: false,
            });
            pos += 1;
            continue;
        }
        if bytes[pos] == b'"' {
            let out = read_go_import_path(line, &mut pos)?;
            tokens.push(GoModToken {
                text: out.into_owned(),
                quoted: true,
            });
            continue;
        }
        if bytes[pos] == b'`' {
            pos += 1;
            let start = pos;
            while pos < bytes.len() && bytes[pos] != b'`' {
                pos += 1;
            }
            if pos >= bytes.len() {
                return None;
            }
            tokens.push(GoModToken {
                text: line[start..pos].to_string(),
                quoted: true,
            });
            pos += 1;
            continue;
        }
        let start = pos;
        while pos < bytes.len()
            && !bytes[pos].is_ascii_whitespace()
            && bytes[pos] != b'('
            && bytes[pos] != b')'
            && !(bytes[pos] == b'/' && pos + 1 < bytes.len() && bytes[pos + 1] == b'/')
        {
            if bytes[pos] == b'"' || bytes[pos] == b'`' {
                return None;
            }
            pos += 1;
        }
        tokens.push(GoModToken {
            text: line[start..pos].to_string(),
            quoted: false,
        });
    }
    Some(tokens)
}

enum ParsedReplaceSpec {
    Local(LocalReplacement),
    Remote,
    Malformed,
}

fn parse_replace_spec(tokens: &[GoModToken], scope: &Path) -> ParsedReplaceSpec {
    if tokens.iter().any(|tok| tok.is_lparen() || tok.is_rparen()) {
        return ParsedReplaceSpec::Malformed;
    }
    let Some(arrow) = tokens.iter().position(GoModToken::is_arrow) else {
        return ParsedReplaceSpec::Malformed;
    };
    let Some(lhs) = tokens.get(..arrow) else {
        return ParsedReplaceSpec::Malformed;
    };
    let Some(rhs) = tokens.get(arrow + 1..) else {
        return ParsedReplaceSpec::Malformed;
    };
    if lhs.is_empty() || lhs.len() > 2 || rhs.is_empty() || rhs.len() > 2 {
        return ParsedReplaceSpec::Malformed;
    }
    let module_path = lhs[0].text.clone();
    let target = &rhs[0].text;
    if !is_local_module_path(target) {
        return ParsedReplaceSpec::Remote;
    }
    if rhs.len() > 1 {
        return ParsedReplaceSpec::Malformed;
    }
    let path = Path::new(target);
    let dir = if path.is_absolute() {
        normalize_lexical_go_path(path)
    } else {
        resolved_lexically(scope, path)
    };
    ParsedReplaceSpec::Local(LocalReplacement {
        module_path,
        dir,
        raw_target: target.clone(),
    })
}

enum NonblockingFileRead {
    Bytes(Vec<u8>),
    NotFound,
    UnreadableRegular,
    SpecialOrDirectory,
}

/// Read `path` only if it resolves to a regular file, using a nonblocking open on Unix so a
/// FIFO or special file (direct, symlinked, or swapped in concurrently) never hangs caching.
fn read_regular_file_nonblocking(path: &Path) -> NonblockingFileRead {
    // Stat first so device nodes (char/block/tty) are rejected without calling `open`.
    match std::fs::metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return NonblockingFileRead::NotFound;
        }
        Err(_) => {
            return match std::fs::symlink_metadata(path) {
                Ok(meta) if meta.file_type().is_file() => NonblockingFileRead::UnreadableRegular,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    NonblockingFileRead::NotFound
                }
                _ => NonblockingFileRead::SpecialOrDirectory,
            };
        }
        Ok(meta) if !meta.is_file() => return NonblockingFileRead::SpecialOrDirectory,
        Ok(_) => {}
    }

    #[cfg(unix)]
    {
        use rustix::fs::{openat, Mode, OFlags, CWD};
        use std::io::Read;

        let fd = match openat(
            CWD,
            path,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(err) => {
                let io_err = std::io::Error::from(err);
                return if io_err.kind() == std::io::ErrorKind::NotFound {
                    NonblockingFileRead::NotFound
                } else if io_err.kind() == std::io::ErrorKind::PermissionDenied {
                    NonblockingFileRead::UnreadableRegular
                } else {
                    NonblockingFileRead::SpecialOrDirectory
                };
            }
        };
        let mut file = std::fs::File::from(fd);
        let Ok(fd_meta) = file.metadata() else {
            return NonblockingFileRead::SpecialOrDirectory;
        };
        if !fd_meta.is_file() {
            return NonblockingFileRead::SpecialOrDirectory;
        }
        let mut bytes = Vec::new();
        match file.read_to_end(&mut bytes) {
            Ok(_) => NonblockingFileRead::Bytes(bytes),
            Err(_) => NonblockingFileRead::UnreadableRegular,
        }
    }
    #[cfg(not(unix))]
    {
        match std::fs::read(path) {
            Ok(bytes) => NonblockingFileRead::Bytes(bytes),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => NonblockingFileRead::NotFound,
            Err(_) => NonblockingFileRead::UnreadableRegular,
        }
    }
}

/// Every local-directory `replace` directive in `scope/go.mod`, sorted and deduplicated.
///
/// Supports both single-line `replace` statements and `replace (...)` blocks, including quoted
/// paths (`"..."` and `` `...` ``). Returns `None` if `go.mod` cannot be read or contains malformed
/// `replace` syntax (fail-closed: decline caching rather than miss an input).
fn parse_local_replacements_in_file(
    go_mod_path: &Path,
    scope: &Path,
) -> Option<Vec<LocalReplacement>> {
    let NonblockingFileRead::Bytes(bytes) = read_regular_file_nonblocking(go_mod_path) else {
        return None;
    };
    let raw = String::from_utf8(bytes).ok()?;
    let text = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw);
    let mut replacements = Vec::new();
    let mut in_replace_block = false;
    for line in text.lines() {
        let tokens = tokenize_go_mod_line(line)?;
        if tokens.is_empty() {
            continue;
        }
        if in_replace_block {
            if tokens[0].is_rparen() {
                if tokens.len() != 1 {
                    return None;
                }
                in_replace_block = false;
                continue;
            }
            match parse_replace_spec(&tokens, scope) {
                ParsedReplaceSpec::Local(rep) => replacements.push(rep),
                ParsedReplaceSpec::Remote => {}
                ParsedReplaceSpec::Malformed => return None,
            }
            continue;
        }
        if tokens[0].is_keyword("replace") {
            if tokens.len() == 2 && tokens[1].is_lparen() {
                in_replace_block = true;
                continue;
            }
            if tokens.len() >= 3
                && tokens[1].is_lparen()
                && tokens.last().is_some_and(GoModToken::is_rparen)
            {
                let inner = &tokens[2..tokens.len() - 1];
                if !inner.is_empty() {
                    match parse_replace_spec(inner, scope) {
                        ParsedReplaceSpec::Local(rep) => replacements.push(rep),
                        ParsedReplaceSpec::Remote => {}
                        ParsedReplaceSpec::Malformed => return None,
                    }
                }
                continue;
            }
            match parse_replace_spec(&tokens[1..], scope) {
                ParsedReplaceSpec::Local(rep) => replacements.push(rep),
                ParsedReplaceSpec::Remote => {}
                ParsedReplaceSpec::Malformed => return None,
            }
        }
    }
    if in_replace_block {
        return None;
    }
    replacements.sort();
    replacements.dedup();
    Some(replacements)
}

fn parse_local_replacements(scope: &Path) -> Option<Vec<LocalReplacement>> {
    parse_local_replacements_in_file(&scope.join("go.mod"), scope)
}

/// Parse all versioned remote module `(module_path, version)` pairs from `require` directives and
/// versioned `replace` targets in `go_mod_path` (stripping any leading UTF-8 BOM).
pub(crate) fn parse_go_mod_remote_requires(go_mod_path: &Path) -> Option<Vec<(String, String)>> {
    let NonblockingFileRead::Bytes(bytes) = read_regular_file_nonblocking(go_mod_path) else {
        return None;
    };
    let raw = String::from_utf8(bytes).ok()?;
    let text = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw);
    let mut out = Vec::new();
    let mut in_require = false;
    let mut in_replace = false;
    let record_replace_remote = |toks: &[GoModToken], out: &mut Vec<(String, String)>| {
        if let Some(arrow) = toks.iter().position(GoModToken::is_arrow) {
            let rhs = &toks[arrow + 1..];
            if rhs.len() == 2 && !is_local_module_path(&rhs[0].text) {
                out.push((rhs[0].text.clone(), rhs[1].text.clone()));
                if let Some(lhs_mod) = toks.first() {
                    // Map the original module path to the replaced versioned target too so import
                    // lookups by the original module path resolve into GOMODCACHE.
                    out.push((
                        lhs_mod.text.clone(),
                        format!("{}@{}", rhs[0].text, rhs[1].text),
                    ));
                }
            }
        }
    };
    for line in text.lines() {
        let tokens = tokenize_go_mod_line(line)?;
        if tokens.is_empty() {
            continue;
        }
        if in_require {
            if tokens[0].is_rparen() {
                in_require = false;
            } else if tokens.len() >= 2 {
                out.push((tokens[0].text.clone(), tokens[1].text.clone()));
            }
            continue;
        }
        if in_replace {
            if tokens[0].is_rparen() {
                in_replace = false;
            } else {
                record_replace_remote(&tokens, &mut out);
            }
            continue;
        }
        if tokens[0].is_keyword("require") {
            if tokens.len() == 2 && tokens[1].is_lparen() {
                in_require = true;
            } else if tokens.len() >= 5
                && tokens[1].is_lparen()
                && tokens.last().is_some_and(GoModToken::is_rparen)
            {
                out.push((tokens[2].text.clone(), tokens[3].text.clone()));
            } else if tokens.len() >= 3 && !tokens[1].is_lparen() {
                out.push((tokens[1].text.clone(), tokens[2].text.clone()));
            }
        } else if tokens[0].is_keyword("replace") {
            if tokens.len() == 2 && tokens[1].is_lparen() {
                in_replace = true;
            } else if tokens.len() >= 3
                && tokens[1].is_lparen()
                && tokens.last().is_some_and(GoModToken::is_rparen)
            {
                record_replace_remote(&tokens[2..tokens.len() - 1], &mut out);
            } else {
                record_replace_remote(&tokens[1..], &mut out);
            }
        }
    }
    Some(out)
}

/// Read the declared `module <path>` directive from a `go.mod` file, or `None` if missing/malformed.
///
/// Supports line form (`module example.org/a`), single-line parenthesized form
/// (`module ( example.org/a )`), and block form (`module (\n\texample.org/a\n)`). Fails closed
/// (`None`) on malformed syntax, unclosed blocks, or multiple module declarations.
pub(crate) fn parse_go_mod_module_path(go_mod_path: &Path) -> Option<String> {
    let NonblockingFileRead::Bytes(bytes) = read_regular_file_nonblocking(go_mod_path) else {
        return None;
    };
    let raw = String::from_utf8(bytes).ok()?;
    let text = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw);
    let mut found: Option<String> = None;
    let mut in_module_block = false;
    for line in text.lines() {
        let tokens = tokenize_go_mod_line(line)?;
        if tokens.is_empty() {
            continue;
        }
        if in_module_block {
            if tokens[0].is_rparen() {
                if tokens.len() != 1 {
                    return None;
                }
                in_module_block = false;
                continue;
            }
            if tokens.len() != 1 || tokens[0].is_lparen() || found.is_some() {
                return None;
            }
            found = Some(tokens[0].text.clone());
            continue;
        }
        if tokens[0].is_keyword("module") {
            if found.is_some() {
                return None;
            }
            if tokens.len() == 2 && tokens[1].is_lparen() {
                in_module_block = true;
                continue;
            }
            if tokens.len() == 2 && !tokens[1].is_rparen() {
                found = Some(tokens[1].text.clone());
                continue;
            }
            if tokens.len() == 4
                && tokens[1].is_lparen()
                && tokens[3].is_rparen()
                && !tokens[2].is_lparen()
                && !tokens[2].is_rparen()
            {
                found = Some(tokens[2].text.clone());
                continue;
            }
            return None;
        }
    }
    if in_module_block {
        return None;
    }
    found
}

/// Whether a `replace` target names a directory rather than a module version.
///
/// Matches Go's exact `modfile.IsDirectoryPath` rule across Unix and Windows path syntaxes:
/// `.`, `..`, leading `./`, `../`, `/`, `.\`, `..\`, `\`, a Windows drive prefix (`[A-Za-z]:`), or
/// any platform-absolute path. Everything else is a module path, which the module graph resolves
/// and `go.sum` verifies.
fn is_local_module_path(target: &str) -> bool {
    let bytes = target.as_bytes();
    let has_windows_drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    target == "."
        || target == ".."
        || target.starts_with("./")
        || target.starts_with("../")
        || target.starts_with('/')
        || target.starts_with(".\\")
        || target.starts_with("..\\")
        || target.starts_with('\\')
        || has_windows_drive
        || Path::new(target).is_absolute()
}

/// Whether a Go workspace governs `input`, which puts modules outside the enclosing one in scope.
///
/// In workspace mode `go` resolves imports across every module the workspace lists, so the input
/// surface is no longer bounded by one module directory. gnr8 looks for the workspace exactly where
/// `go` does — `GOWORK`, then `go.work` in the directory and its parents — and declines to cache when
/// it finds one.
fn in_go_workspace(input: &Path) -> bool {
    match std::env::var("GOWORK") {
        Ok(value) if value.trim() == "off" => return false,
        Ok(value) if value.trim().is_empty() || value.trim() == "auto" => {}
        Ok(_) => return true,
        Err(_) => {}
    }
    let mut dir = Some(input);
    while let Some(current) = dir {
        if current.join("go.work").is_file() {
            return true;
        }
        dir = current.parent();
    }
    false
}

/// Whether a file name is part of what a Go build reads for the module's typed surface.
///
/// The extractor's facts come from compiled sources and the module manifests, so those are exactly
/// what the key hashes. Everything else in the tree (generated SDK output, images, lockfiles of
/// other ecosystems) is not an extraction input and must not churn the key.
fn is_go_module_input(name: &str) -> bool {
    if matches!(name, "go.mod" | "go.sum" | "go.work" | "go.work.sum") {
        return true;
    }
    // vendor/modules.txt selects which vendored packages a vendored build compiles.
    if name == "modules.txt" {
        return true;
    }
    // The compiled-source extensions `go/build` accepts, including assembly, cgo, Fortran, and SWIG.
    is_go_package_build_input_name(name)
}

fn is_go_package_build_input_name(name: &str) -> bool {
    matches!(
        name.rsplit_once('.').map(|(_, extension)| extension),
        Some(
            "go" | "s"
                | "S"
                | "sx"
                | "c"
                | "h"
                | "cc"
                | "cpp"
                | "cxx"
                | "hh"
                | "hpp"
                | "hxx"
                | "m"
                | "mm"
                | "f"
                | "F"
                | "for"
                | "f90"
                | "syso"
                | "swig"
                | "swigcxx"
        )
    )
}

fn is_go_package_build_input_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            !name.starts_with('.') && !name.starts_with('_') && is_go_package_build_input_name(name)
        })
}

/// The files, relative directories, visited directories, vendor-directory presence, unwalked
/// symlinked directory edges, and dangling symlinks discovered while walking one Go module scope.
struct GoScopeWalk {
    canon_scope: PathBuf,
    vendor_dir_present: bool,
    files: Vec<PathBuf>,
    /// Scope-relative component sequences of every non-root real directory walked under `scope`,
    /// sorted. Preserving native component boundaries prevents Unix directory names containing
    /// literal backslashes (e.g. `a\sub`) from colliding with nested paths (`a/sub`), while
    /// hashing directory structure catches empty directories that shadow packages in overlapping
    /// replacements or satisfy explicit directory patterns.
    rel_dirs: Vec<Vec<String>>,
    /// Symlinked directories encountered under `scope` that were not descended into:
    /// `(link_path, raw_target, canon_target)`.
    unwalked_symlink_dirs: Vec<(PathBuf, PathBuf, PathBuf)>,
    /// Dangling symlinks encountered outside `<scope>/vendor`: `(link_path, raw_target)`.
    dangling_symlinks: Vec<(PathBuf, PathBuf)>,
    visited_dirs: Vec<PathBuf>,
}

fn is_scope_vendor_path(scope_root: &Path, path: &Path) -> bool {
    let vendor_root = scope_root.join("vendor");
    path == vendor_root || path.starts_with(&vendor_root)
}

fn normalize_lexical_go_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(windows)]
fn strip_windows_verbatim_prefix(path: &Path) -> Option<PathBuf> {
    let raw = path.to_str()?;
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        Some(PathBuf::from(format!(r"\\{unc}")))
    } else {
        raw.strip_prefix(r"\\?\").map(PathBuf::from)
    }
}

fn record_visited_dir_forms(
    dir: &Path,
    scope_root: &Path,
    canon_scope: &Path,
    visited_dirs: &mut Vec<PathBuf>,
) {
    let norm = normalize_lexical_go_path(dir);
    visited_dirs.push(norm.clone());
    if let Ok(rel) = dir.strip_prefix(scope_root) {
        let with_canon_root = normalize_lexical_go_path(&canon_scope.join(rel));
        #[cfg(windows)]
        if let Some(stripped) = strip_windows_verbatim_prefix(&with_canon_root) {
            if stripped != norm && stripped != with_canon_root {
                visited_dirs.push(stripped);
            }
        }
        if with_canon_root != norm {
            visited_dirs.push(with_canon_root);
        }
    }
}

/// Every Go build input under `scope`, or `None` when the tree cannot be enumerated exactly.
///
/// An unreadable directory, cyclic or unreadable symlink, symlinked `vendor` entry, or an entry
/// that cannot be classified makes the membership of the tree unprovable, and an unprovable input
/// set must never key a cache entry. Dangling symlinks outside `<scope>/vendor` (such as editor
/// lock files or broken `node_modules/.bin` links) are recorded in `dangling_symlinks` and hashed
/// so creating or retargeting their target invalidates the digest. Directory symlinks (both
/// in-scope and external, such as pnpm/npm links in `node_modules`) are NOT descended into because
/// Go's wildcard walks (`./...`, `mod/...`) ignore directory symlinks; they are recorded in
/// `unwalked_symlink_dirs` and validated against `loaded_package_dirs`, `loaded_package_paths`,
/// and configured patterns before any cache write. Only `.git` and `.gnr8` are skipped (Go's
/// `./...` walks non-dot directories such as `node_modules`, and `loaded_package_dirs` /
/// `loaded_package_paths` / load diagnostics decline caching if any loaded or unresolved package
/// references a skipped dir).
fn go_gin_cache_scope_walk(scope: &Path) -> Option<GoScopeWalk> {
    /// How many directories the frontier has to hold before the rest of the walk is handed out.
    ///
    /// Descending costs one `read_dir` per directory, so a narrow frontier is cheaper to widen here
    /// than to spread; a Go module's top level is a handful of directories and its second is dozens.
    const SPREAD_AT: usize = 32;

    let canon_scope = std::fs::canonicalize(scope).ok()?;
    let vendor_dir_present = match std::fs::symlink_metadata(scope.join("vendor")) {
        Ok(meta) if meta.file_type().is_symlink() => return None,
        Ok(meta) if meta.file_type().is_dir() => true,
        Ok(meta) if meta.file_type().is_file() => false,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Ok(_) | Err(_) => return None,
    };

    // Reading one directory says nothing about any other, and a module is hundreds of them holding
    // thousands of files. So the walk descends a level at a time, in one place, only until the
    // frontier is wide enough to be worth handing out — and then walks what is left of the tree at
    // once. What comes back is a SET, sorted before it is returned, so how the walk was spread
    // cannot reach the digest taken over it.
    let mut files = Vec::new();
    let mut rel_dirs = Vec::new();
    let mut unwalked_symlink_dirs = Vec::new();
    let mut dangling_symlinks = Vec::new();
    let mut visited_dirs = Vec::new();
    let mut frontier = vec![scope.to_path_buf()];
    while !frontier.is_empty() && frontier.len() < SPREAD_AT {
        let mut deeper = Vec::new();
        for dir in &frontier {
            read_go_module_dir(
                dir,
                scope,
                &canon_scope,
                &mut files,
                &mut rel_dirs,
                &mut unwalked_symlink_dirs,
                &mut dangling_symlinks,
                &mut visited_dirs,
                &mut deeper,
            )?;
        }
        frontier = deeper;
    }
    let subtrees = crate::parallel::map_ordered_blocks(&frontier, |dir| {
        Ok(walk_go_module_subtree(dir, scope, &canon_scope))
    })
    .ok()?;
    for subtree in subtrees {
        let mut subtree = subtree?;
        files.append(&mut subtree.files);
        rel_dirs.append(&mut subtree.rel_dirs);
        unwalked_symlink_dirs.append(&mut subtree.unwalked_symlink_dirs);
        dangling_symlinks.append(&mut subtree.dangling_symlinks);
        visited_dirs.append(&mut subtree.visited_dirs);
    }
    files.sort();
    rel_dirs.sort();
    unwalked_symlink_dirs.sort();
    dangling_symlinks.sort();
    Some(GoScopeWalk {
        canon_scope,
        vendor_dir_present,
        files,
        rel_dirs,
        unwalked_symlink_dirs,
        dangling_symlinks,
        visited_dirs,
    })
}

/// Sort one directory's entries into this module's build inputs and the directories below it.
///
/// `None` for anything the walk cannot account for — an unreadable directory, a name that is not
/// UTF-8, a cyclic or unreadable symlink, a symlink beneath `<scope>/vendor`, or an entry that is
/// neither file, directory, nor symlink. Dangling symlinks outside `<scope>/vendor` are recorded
/// with their raw link target so they do not disable caching while any target creation invalidates.
fn relative_normal_components(rel: &Path) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for comp in rel.components() {
        let Component::Normal(seg) = comp else {
            return None;
        };
        out.push(seg.to_str()?.to_string());
    }
    Some(out)
}

#[allow(clippy::too_many_arguments)]
fn read_go_module_dir(
    dir: &Path,
    scope_root: &Path,
    canon_scope: &Path,
    files: &mut Vec<PathBuf>,
    rel_dirs: &mut Vec<Vec<String>>,
    unwalked_symlink_dirs: &mut Vec<(PathBuf, PathBuf, PathBuf)>,
    dangling_symlinks: &mut Vec<(PathBuf, PathBuf)>,
    visited_dirs: &mut Vec<PathBuf>,
    deeper: &mut Vec<PathBuf>,
) -> Option<()> {
    record_visited_dir_forms(dir, scope_root, canon_scope, visited_dirs);
    if let Ok(rel) = dir.strip_prefix(scope_root) {
        if !rel.as_os_str().is_empty() {
            rel_dirs.push(relative_normal_components(rel)?);
        }
    }
    for entry in std::fs::read_dir(dir).ok()? {
        let entry = entry.ok()?;
        let path = entry.path();
        let name = path.file_name().and_then(|name| name.to_str())?;
        let kind = entry.file_type().ok()?;
        if kind.is_symlink() {
            // Symlinks at `<scope>/vendor` or beneath `<scope>/vendor/` can supply vendored
            // packages or `modules.txt` outside the walked tree; decline caching cleanly.
            if is_scope_vendor_path(scope_root, &path) {
                return None;
            }
            // A symlinked file is read like any other build input. A symlinked directory (in-scope
            // or external, such as pnpm/npm links in `node_modules`) is not descended into because
            // Go's wildcard walks (`./...`, `mod/...`) ignore directory symlinks; it is recorded in
            // `unwalked_symlink_dirs` and validated against `loaded_package_dirs`,
            // `loaded_package_paths`, and configured patterns before any cache write. A dangling
            // symlink (e.g. an editor lock file or broken `node_modules/.bin` link) has no current
            // target on disk; record `(path, raw_target)` so creating its target moves it out of
            // `dangling_symlinks` and invalidates the digest.
            match std::fs::metadata(&path) {
                Ok(meta) if meta.is_file() => {
                    if is_go_module_input(name) {
                        files.push(path);
                    }
                    continue;
                }
                Ok(meta) if meta.is_dir() => {
                    let raw_target = std::fs::read_link(&path).ok()?;
                    let canon_target = std::fs::canonicalize(&path).ok()?;
                    unwalked_symlink_dirs.push((path, raw_target, canon_target));
                    continue;
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    let raw_target = std::fs::read_link(&path).ok()?;
                    dangling_symlinks.push((path, raw_target));
                    continue;
                }
                _ => return None,
            }
        }
        if kind.is_dir() {
            if matches!(name, ".git" | ".gnr8") {
                continue;
            }
            deeper.push(path);
        } else if kind.is_file() {
            if is_go_module_input(name) {
                files.push(path);
            }
        } else {
            return None;
        }
    }
    Some(())
}

/// Every build input under one subtree, walked in one thread.
fn walk_go_module_subtree(
    root: &Path,
    scope_root: &Path,
    canon_scope: &Path,
) -> Option<GoScopeWalk> {
    let mut files = Vec::new();
    let mut rel_dirs = Vec::new();
    let mut unwalked_symlink_dirs = Vec::new();
    let mut dangling_symlinks = Vec::new();
    let mut visited_dirs = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        read_go_module_dir(
            &dir,
            scope_root,
            canon_scope,
            &mut files,
            &mut rel_dirs,
            &mut unwalked_symlink_dirs,
            &mut dangling_symlinks,
            &mut visited_dirs,
            &mut pending,
        )?;
    }
    Some(GoScopeWalk {
        canon_scope: canon_scope.to_path_buf(),
        vendor_dir_present: false,
        files,
        rel_dirs,
        unwalked_symlink_dirs,
        dangling_symlinks,
        visited_dirs,
    })
}

fn skip_go_ws_comments(text: &str, pos: &mut usize) -> Option<bool> {
    let mut saw_newline = false;
    let b = text.as_bytes();
    while *pos < b.len() {
        match b[*pos] {
            b' ' | b'\t' | b'\r' => *pos += 1,
            b'\n' => {
                saw_newline = true;
                *pos += 1;
            }
            b'/' if *pos + 1 < b.len() && b[*pos + 1] == b'/' => {
                *pos += 2;
                while *pos < b.len() && b[*pos] != b'\n' {
                    *pos += 1;
                }
            }
            b'/' if *pos + 1 < b.len() && b[*pos + 1] == b'*' => {
                *pos += 2;
                let mut closed = false;
                while *pos + 1 < b.len() {
                    if b[*pos] == b'\n' {
                        saw_newline = true;
                    }
                    if b[*pos] == b'*' && b[*pos + 1] == b'/' {
                        *pos += 2;
                        closed = true;
                        break;
                    }
                    *pos += 1;
                }
                if !closed {
                    return None;
                }
            }
            _ => break,
        }
    }
    Some(saw_newline)
}

fn read_go_ident<'a>(text: &'a str, pos: &mut usize, allow_unicode: bool) -> Option<&'a str> {
    let rest = text.get(*pos..)?;
    if allow_unicode {
        let mut chars = rest.char_indices();
        let (_, first) = chars.next()?;
        if !(first == '_' || first.is_alphabetic()) {
            return None;
        }
        let mut end = first.len_utf8();
        for (idx, ch) in chars {
            if ch == '_' || ch.is_alphabetic() || ch.is_numeric() {
                end = idx + ch.len_utf8();
            } else {
                break;
            }
        }
        let ident = &rest[..end];
        *pos += end;
        return Some(ident);
    }
    let bytes = rest.as_bytes();
    let first = *bytes.first()?;
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return None;
    }
    let mut end = 1;
    while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
        end += 1;
    }
    // Reject immediately following non-ASCII identifier-like bytes (e.g. `package p²`) instead of
    // splitting a malformed token into an ASCII prefix plus trailing garbage.
    if end < bytes.len() && !bytes[end].is_ascii() {
        return None;
    }
    let ident = &text[*pos..*pos + end];
    *pos += end;
    Some(ident)
}

fn decode_go_hex_digits(bytes: &[u8], pos: &mut usize, count: usize) -> Option<u32> {
    let slice = bytes.get(*pos..*pos + count)?;
    let mut val = 0u32;
    for &b in slice {
        let digit = match b {
            b'0'..=b'9' => u32::from(b - b'0'),
            b'a'..=b'f' => u32::from(b - b'a') + 10,
            b'A'..=b'F' => u32::from(b - b'A') + 10,
            _ => return None,
        };
        val = (val << 4) | digit;
    }
    *pos += count;
    Some(val)
}

fn decode_go_interpreted_escape(bytes: &[u8], pos: &mut usize, out: &mut Vec<u8>) -> Option<()> {
    let esc = *bytes.get(*pos)?;
    *pos += 1;
    match esc {
        b'a' => out.push(0x07),
        b'b' => out.push(0x08),
        b'f' => out.push(0x0C),
        b'n' => out.push(b'\n'),
        b'r' => out.push(b'\r'),
        b't' => out.push(b'\t'),
        b'v' => out.push(0x0B),
        b'\\' => out.push(b'\\'),
        b'"' => out.push(b'"'),
        b'x' => {
            let val = decode_go_hex_digits(bytes, pos, 2)?;
            out.push(u8::try_from(val).ok()?);
        }
        b'0'..=b'7' => {
            let d1 = u16::from(esc - b'0');
            let b2 = *bytes.get(*pos)?;
            let b3 = *bytes.get(*pos + 1)?;
            if !matches!(b2, b'0'..=b'7') || !matches!(b3, b'0'..=b'7') {
                return None;
            }
            *pos += 2;
            let val = (d1 << 6) | (u16::from(b2 - b'0') << 3) | u16::from(b3 - b'0');
            out.push(u8::try_from(val).ok()?);
        }
        b'u' | b'U' => {
            let digits = if esc == b'u' { 4 } else { 8 };
            let ch = char::from_u32(decode_go_hex_digits(bytes, pos, digits)?)?;
            let mut buf = [0u8; 4];
            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
        }
        _ => return None,
    }
    Some(())
}

fn read_go_import_path<'a>(text: &'a str, pos: &mut usize) -> Option<std::borrow::Cow<'a, str>> {
    let b = text.as_bytes();
    let quote = *b.get(*pos)?;
    if quote == b'"' {
        *pos += 1;
        let start = *pos;
        let mut decoded: Option<Vec<u8>> = None;
        while *pos < b.len() {
            match b[*pos] {
                b'"' => {
                    let end = *pos;
                    *pos += 1;
                    return match decoded {
                        None => Some(std::borrow::Cow::Borrowed(&text[start..end])),
                        Some(buf) => String::from_utf8(buf).ok().map(std::borrow::Cow::Owned),
                    };
                }
                b'\n' => return None,
                b'\\' => {
                    let buf = decoded.get_or_insert_with(|| b[start..*pos].to_vec());
                    *pos += 1;
                    decode_go_interpreted_escape(b, pos, buf)?;
                }
                _ => {
                    let ch = text.get(*pos..)?.chars().next()?;
                    let len = ch.len_utf8();
                    if let Some(buf) = decoded.as_mut() {
                        buf.extend_from_slice(&b[*pos..*pos + len]);
                    }
                    *pos += len;
                }
            }
        }
        None
    } else if quote == b'`' {
        *pos += 1;
        let start = *pos;
        let mut saw_cr = false;
        while *pos < b.len() {
            if b[*pos] == b'`' {
                let inner = &text[start..*pos];
                *pos += 1;
                return if saw_cr {
                    Some(std::borrow::Cow::Owned(inner.replace('\r', "")))
                } else {
                    Some(std::borrow::Cow::Borrowed(inner))
                };
            }
            if b[*pos] == b'\r' {
                saw_cr = true;
            }
            *pos += 1;
        }
        None
    } else {
        None
    }
}

fn is_go_keyword(ident: &str) -> bool {
    matches!(
        ident,
        "break"
            | "case"
            | "chan"
            | "const"
            | "continue"
            | "default"
            | "defer"
            | "else"
            | "fallthrough"
            | "for"
            | "func"
            | "go"
            | "goto"
            | "if"
            | "import"
            | "interface"
            | "map"
            | "package"
            | "range"
            | "return"
            | "select"
            | "struct"
            | "switch"
            | "type"
            | "var"
    )
}

fn is_valid_go_import_path(path: &str) -> bool {
    !path.is_empty()
        && path.bytes().all(|b| {
            b.is_ascii_graphic()
                && !matches!(
                    b,
                    b'!' | b'"'
                        | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'('
                        | b')'
                        | b'*'
                        | b','
                        | b':'
                        | b';'
                        | b'<'
                        | b'='
                        | b'>'
                        | b'?'
                        | b'['
                        | b'\\'
                        | b']'
                        | b'^'
                        | b'`'
                        | b'{'
                        | b'|'
                        | b'}'
                )
        })
}

/// Classification of a Go source file's leading `package` + `import` header.
///
/// One deterministic parser derived strictly from Go's lexical grammar (never inspecting comment
/// bodies): decodes standard Go string escapes in `import` specs so both `*_test.go` header
/// narrowing and non-test cgo detection share the exact same import classification.
enum GoHeaderClass<'a> {
    Valid {
        prefix: &'a [u8],
        imports_cgo: bool,
        imports_embed: bool,
    },
    Malformed,
}

fn read_go_import_spec(text: &str, pos: &mut usize, allow_unicode: bool) -> Option<String> {
    let b = text.as_bytes();
    let first = *b.get(*pos)?;
    let import_path = if first == b'"' || first == b'`' {
        read_go_import_path(text, pos)?
    } else if first == b'.' {
        *pos += 1;
        // `.` does not trigger Go's automatic semicolon insertion on newline.
        skip_go_ws_comments(text, pos)?;
        read_go_import_path(text, pos)?
    } else {
        let alias = read_go_ident(text, pos, allow_unicode)?;
        if is_go_keyword(alias) {
            return None;
        }
        if skip_go_ws_comments(text, pos)? {
            return None;
        }
        read_go_import_path(text, pos)?
    };
    if !is_valid_go_import_path(&import_path) {
        return None;
    }
    Some(import_path.into_owned())
}

fn consume_go_stmt_sep(text: &str, pos: &mut usize) -> Option<bool> {
    let saw_nl = skip_go_ws_comments(text, pos)?;
    if saw_nl {
        return Some(true);
    }
    if text.as_bytes().get(*pos) == Some(&b';') {
        *pos += 1;
        skip_go_ws_comments(text, pos)?;
        return Some(true);
    }
    Some(false)
}

fn read_go_import_decl(
    text: &str,
    pos: &mut usize,
    mut imports_out: Option<&mut Vec<String>>,
    allow_unicode: bool,
) -> Option<(bool, bool)> {
    // `import` does not trigger automatic semicolon insertion on newline.
    skip_go_ws_comments(text, pos)?;
    if text.as_bytes().get(*pos) != Some(&b'(') {
        let path = read_go_import_spec(text, pos, allow_unicode)?;
        let res = (path == "C", path == "embed");
        if let Some(out) = imports_out {
            out.push(path);
        }
        return Some(res);
    }
    *pos += 1;
    let mut imports_cgo = false;
    let mut imports_embed = false;
    loop {
        skip_go_ws_comments(text, pos)?;
        if text.as_bytes().get(*pos) == Some(&b')') {
            *pos += 1;
            return Some((imports_cgo, imports_embed));
        }
        let path = read_go_import_spec(text, pos, allow_unicode)?;
        imports_cgo |= path == "C";
        imports_embed |= path == "embed";
        if let Some(out) = imports_out.as_deref_mut() {
            out.push(path);
        }
        let saw_sep = consume_go_stmt_sep(text, pos)?;
        if text.as_bytes().get(*pos) == Some(&b')') {
            *pos += 1;
            return Some((imports_cgo, imports_embed));
        }
        if !saw_sep {
            return None;
        }
    }
}

/// Classify the header prefix of a Go source file up to the first non-import top-level declaration
/// (`func`/`type`/`var`/`const`), tracking whether any decoded `import` path is `"C"` or `"embed"`.
///
/// Returns [`GoHeaderClass::Malformed`] on invalid UTF-8, NUL bytes, unterminated comments or
/// strings, missing or malformed `package`/`import` clauses (including Go keywords, non-ASCII or
/// invalid identifier characters, invalid escape sequences, extra/leading semicolons, or
/// invalid/empty import paths), missing statement separators, or unexpected tokens.
fn classify_go_file_header(bytes: &[u8]) -> GoHeaderClass<'_> {
    classify_go_file_header_with(bytes, None, false)
}

fn classify_go_file_header_with<'a>(
    bytes: &'a [u8],
    mut imports_out: Option<&mut Vec<String>>,
    allow_unicode: bool,
) -> GoHeaderClass<'a> {
    if bytes.contains(&0) {
        return GoHeaderClass::Malformed;
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return GoHeaderClass::Malformed;
    };
    let mut pos = if text.starts_with('\u{FEFF}') {
        '\u{FEFF}'.len_utf8()
    } else {
        0
    };

    // 1. `package <ident>` (`package` does not trigger automatic semicolon insertion on newline).
    if skip_go_ws_comments(text, &mut pos).is_none()
        || read_go_ident(text, &mut pos, false) != Some("package")
        || skip_go_ws_comments(text, &mut pos).is_none()
    {
        return GoHeaderClass::Malformed;
    }
    let Some(pkg_name) = read_go_ident(text, &mut pos, allow_unicode) else {
        return GoHeaderClass::Malformed;
    };
    if pkg_name == "_" || is_go_keyword(pkg_name) {
        return GoHeaderClass::Malformed;
    }

    // 2. Zero or more `import` declarations, then first non-import top-level keyword.
    let mut imports_cgo = false;
    let mut imports_embed = false;
    loop {
        let Some(saw_sep) = consume_go_stmt_sep(text, &mut pos) else {
            return GoHeaderClass::Malformed;
        };
        if pos >= text.len() {
            return GoHeaderClass::Valid {
                prefix: bytes,
                imports_cgo,
                imports_embed,
            };
        }
        if !saw_sep {
            return GoHeaderClass::Malformed;
        }
        let decl_start = pos;
        match read_go_ident(text, &mut pos, false) {
            Some("import") => {
                let Some((cgo, embed)) =
                    read_go_import_decl(text, &mut pos, imports_out.as_deref_mut(), allow_unicode)
                else {
                    return GoHeaderClass::Malformed;
                };
                imports_cgo |= cgo;
                imports_embed |= embed;
            }
            Some("func" | "type" | "var" | "const") => {
                return GoHeaderClass::Valid {
                    prefix: &bytes[..decl_start],
                    imports_cgo,
                    imports_embed,
                };
            }
            _ => return GoHeaderClass::Malformed,
        }
    }
}

/// Extract the header prefix of a `*_test.go` file that `go/build` reads even when `Tests: false`
/// (build tags, comments, `package <ident>`, and all leading `import` declarations up to the first
/// non-import top-level declaration `func`/`type`/`var`/`const`).
///
/// Fails closed (`None` => full-file hash) whenever the header is malformed or imports `"C"` or
/// `"embed"` (which cause `go/build` to scan the file body for cgo preambles or `//go:embed`).
fn go_test_file_header_prefix(bytes: &[u8]) -> Option<&[u8]> {
    match classify_go_file_header(bytes) {
        GoHeaderClass::Valid {
            prefix,
            imports_cgo: false,
            imports_embed: false,
        } => Some(prefix),
        GoHeaderClass::Valid { .. } | GoHeaderClass::Malformed => None,
    }
}

fn is_go_test_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with("_test.go"))
}

fn is_go_source_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            name.rsplit_once('.').is_some_and(|(_, ext)| ext == "go") && !name.ends_with("_test.go")
        })
}

/// Whether a file name is a SWIG interface that `cmd/go` preprocesses directly (like cgo).
///
/// Standalone `.c`/`.h`/`.cc`/etc. files do NOT trigger cgo in Go (`cmd/go` only invokes cgo when
/// a non-test `.go` file imports `"C"`, or SWIG when `.swig`/`.swigcxx` files exist); treating
/// stray `.c`/`.h` files under `testdata/` or `node_modules/` as cgo would falsely disable test
/// narrowing and caching in pure-Go monorepos.
fn is_go_swig_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.rsplit_once('.').map(|(_, ext)| ext))
        .is_some_and(|ext| matches!(ext, "swig" | "swigcxx"))
}

fn digest_full_go_bytes(bytes: &[u8]) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"full\0");
    hasher.update(bytes);
    hasher.finalize().to_hex().to_string()
}

fn digest_go_test_header_bytes(header: &[u8]) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"test-header\0");
    hasher.update(header);
    hasher.finalize().to_hex().to_string()
}

struct GoScopeHash {
    digest: String,
    has_cgo: bool,
    full_go_file_sha256: HashMap<PathBuf, String>,
    local_go_files: Vec<(PathBuf, PathBuf)>,
}

fn update_len_prefixed_bytes(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    hasher.update(&len.to_le_bytes());
    hasher.update(bytes);
}

fn update_str_components(hasher: &mut blake3::Hasher, components: &[String]) {
    let count = u64::try_from(components.len()).unwrap_or(u64::MAX);
    hasher.update(&count.to_le_bytes());
    for seg in components {
        update_len_prefixed_bytes(hasher, seg.as_bytes());
    }
}

fn update_rel_path_components(hasher: &mut blake3::Hasher, rel: &Path) {
    let segs: Vec<&[u8]> = rel
        .components()
        .map(|comp| {
            comp.as_os_str()
                .to_str()
                .map_or_else(|| comp.as_os_str().as_encoded_bytes(), str::as_bytes)
        })
        .collect();
    let count = u64::try_from(segs.len()).unwrap_or(u64::MAX);
    hasher.update(&count.to_le_bytes());
    for seg in segs {
        update_len_prefixed_bytes(hasher, seg);
    }
}

fn update_relativized_link_path(hasher: &mut blake3::Hasher, root: &Path, path: &Path) {
    if let Ok(rel) = path.strip_prefix(root) {
        hasher.update(b"rel\0");
        update_rel_path_components(hasher, rel);
    } else {
        hasher.update(b"abs\0");
        update_len_prefixed_bytes(hasher, path.as_os_str().as_encoded_bytes());
    }
}

fn update_relativized_canonical_target(
    hasher: &mut blake3::Hasher,
    canon_project_root: &Path,
    canon_scope: &Path,
    canon_target: &Path,
) {
    if let Ok(rel) = canon_target.strip_prefix(canon_project_root) {
        hasher.update(b"proj\0");
        update_rel_path_components(hasher, rel);
    } else if let Ok(rel) = canon_target.strip_prefix(canon_scope) {
        hasher.update(b"scope\0");
        update_rel_path_components(hasher, rel);
    } else {
        hasher.update(b"abs\0");
        update_len_prefixed_bytes(hasher, canon_target.as_os_str().as_encoded_bytes());
    }
    hasher.update(b"\0");
}

#[allow(clippy::too_many_lines)]
fn hash_go_scope_walk(
    walk: &GoScopeWalk,
    scope_dir: &Path,
    root: &Path,
    canon_project_root: &Path,
    allow_test_header_narrowing: bool,
    record_file_sha256: bool,
) -> Option<GoScopeHash> {
    let mut sorted = walk.files.clone();
    sorted.sort();
    let has_swig = sorted.iter().any(|path| is_go_swig_file(path));
    let narrow_tests_initially = allow_test_header_narrowing && !has_swig;

    let mut per_file = crate::parallel::map_ordered(&sorted, |path| {
        let bytes = match read_regular_file_nonblocking(path) {
            NonblockingFileRead::Bytes(bytes) => bytes,
            NonblockingFileRead::SpecialOrDirectory => {
                return Err(CoreError::Config {
                    message: "non-regular Go build input encountered".to_string(),
                });
            }
            NonblockingFileRead::NotFound | NonblockingFileRead::UnreadableRegular => {
                let unreadable_may_invoke_cgo = is_go_source_file(path) || is_go_swig_file(path);
                return Ok((
                    UNREADABLE_FILE_DIGEST.to_string(),
                    false,
                    unreadable_may_invoke_cgo,
                    None,
                ));
            }
        };
        if is_go_test_file(path) {
            let full_sha = record_file_sha256.then(|| sha256_hex(&bytes));
            if narrow_tests_initially {
                if let Some(header) = go_test_file_header_prefix(&bytes) {
                    return Ok((digest_go_test_header_bytes(header), true, false, full_sha));
                }
            }
            return Ok((digest_full_go_bytes(&bytes), false, false, full_sha));
        }
        let is_go_src = is_go_source_file(path);
        let file_has_cgo = is_go_swig_file(path)
            || (is_go_src
                && matches!(
                    classify_go_file_header(&bytes),
                    GoHeaderClass::Valid {
                        imports_cgo: true,
                        ..
                    }
                ));
        let full_sha = record_file_sha256.then(|| sha256_hex(&bytes));
        Ok((digest_full_go_bytes(&bytes), false, file_has_cgo, full_sha))
    })
    .ok()?;

    let has_cgo = has_swig || per_file.iter().any(|(_, _, cgo, _)| *cgo);
    if has_cgo && per_file.iter().any(|(_, used_hdr, _, _)| *used_hdr) {
        // Production cgo/SWIG preambles can `#include` sibling `*_test.go` files, so hash every
        // test file in full whenever any non-test source or SWIG file in the scope may invoke cgo.
        let full_test_indices: Vec<usize> = per_file
            .iter()
            .enumerate()
            .filter_map(|(idx, (_, used_hdr, _, _))| (*used_hdr).then_some(idx))
            .collect();
        let full_digests = crate::parallel::map_ordered(&full_test_indices, |&idx| {
            let (digest, sha) = match read_regular_file_nonblocking(&sorted[idx]) {
                NonblockingFileRead::Bytes(bytes) => (
                    digest_full_go_bytes(&bytes),
                    record_file_sha256.then(|| sha256_hex(&bytes)),
                ),
                NonblockingFileRead::SpecialOrDirectory => {
                    return Err(CoreError::Config {
                        message: "non-regular Go test input encountered".to_string(),
                    });
                }
                NonblockingFileRead::NotFound | NonblockingFileRead::UnreadableRegular => {
                    (UNREADABLE_FILE_DIGEST.to_string(), None)
                }
            };
            Ok((digest, sha))
        })
        .ok()?;
        for (idx, (digest, sha)) in full_test_indices.into_iter().zip(full_digests) {
            per_file[idx].0 = digest;
            per_file[idx].3 = sha;
        }
    }

    let mut full_go_file_sha256 = HashMap::new();
    let mut local_go_files = Vec::new();
    if record_file_sha256 {
        for (path, (_, _, _, opt_sha)) in sorted.iter().zip(per_file.iter()) {
            let norm = normalize_lexical_go_path(path);
            let canon_opt = path
                .strip_prefix(scope_dir)
                .ok()
                .map(|rel| normalize_lexical_go_path(&walk.canon_scope.join(rel)));
            if let Some(sha) = opt_sha {
                full_go_file_sha256.insert(norm.clone(), sha.clone());
                if let Some(canon) = canon_opt.as_ref() {
                    full_go_file_sha256.insert(canon.clone(), sha.clone());
                }
            }
            if is_go_package_build_input_file(path) {
                if let Some(parent) = norm.parent() {
                    local_go_files.push((parent.to_path_buf(), norm.clone()));
                }
                if let Some(canon) = canon_opt {
                    if canon != norm {
                        if let Some(parent) = canon.parent() {
                            local_go_files.push((parent.to_path_buf(), canon));
                        }
                    }
                }
            }
        }
    }

    let digests: Vec<String> = per_file
        .into_iter()
        .map(|(digest, _, _, _)| digest)
        .collect();
    let files_digest = hash_file_digests(&sorted, &digests, root);

    let mut hasher = blake3::Hasher::new();
    hasher.update(b"go-scope-walk-v6\0");
    hasher.update(files_digest.as_bytes());
    hasher.update(b"\0vendor\0");
    hasher.update(&[u8::from(walk.vendor_dir_present)]);
    hasher.update(b"\0dirs\0");
    for rel_dir in &walk.rel_dirs {
        update_str_components(&mut hasher, rel_dir);
    }
    hasher.update(b"\0unwalked-symlink-dirs\0");
    for (link_path, raw_target, canon_target) in &walk.unwalked_symlink_dirs {
        update_relativized_link_path(&mut hasher, root, link_path);
        update_len_prefixed_bytes(&mut hasher, raw_target.as_os_str().as_encoded_bytes());
        update_relativized_canonical_target(
            &mut hasher,
            canon_project_root,
            &walk.canon_scope,
            canon_target,
        );
    }
    hasher.update(b"\0dangling-symlinks\0");
    for (link_path, raw_target) in &walk.dangling_symlinks {
        update_relativized_link_path(&mut hasher, root, link_path);
        update_len_prefixed_bytes(&mut hasher, raw_target.as_os_str().as_encoded_bytes());
    }
    Some(GoScopeHash {
        digest: hasher.finalize().to_hex().to_string(),
        has_cgo,
        full_go_file_sha256,
        local_go_files,
    })
}

fn hash_go_scope_dir_with(
    dir: &Path,
    project_root: &Path,
    canon_project_root: &Path,
    allow_test_header_narrowing: bool,
) -> Option<GoScopeHash> {
    let walk = go_gin_cache_scope_walk(dir)?;
    hash_go_scope_walk(
        &walk,
        dir,
        project_root,
        canon_project_root,
        allow_test_header_narrowing,
        false,
    )
}

#[cfg(all(test, unix))]
fn hash_go_scope_dir(dir: &Path, project_root: &Path) -> Option<String> {
    let canon_project_root = std::fs::canonicalize(project_root).ok()?;
    hash_go_scope_dir_with(dir, project_root, &canon_project_root, true).map(|h| h.digest)
}

/// Whether `dir` is provably enumerated by `go_gin_cache_scope_walk(scope)`.
///
/// `read_go_module_dir` skips symlinked directories outside `scope` as well as `.git` and `.gnr8`.
/// A replacement nested inside `scope` is covered by `main_digest` ONLY when every intermediate
/// component from `scope` to `dir` is a real non-symlinked directory not in that skip list.
fn is_covered_by_main_scope_walk(scope: &Path, dir: &Path) -> bool {
    let Ok(rel) = dir.strip_prefix(scope) else {
        return false;
    };
    let mut cur = scope.to_path_buf();
    for comp in rel.components() {
        let Component::Normal(seg) = comp else {
            return false;
        };
        let Some(name) = seg.to_str() else {
            return false;
        };
        if matches!(name, ".git" | ".gnr8") {
            return false;
        }
        cur.push(seg);
        let Ok(meta) = std::fs::symlink_metadata(&cur) else {
            return false;
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            return false;
        }
    }
    true
}

/// Whether resolving `raw_target` from `scope` traverses any symlink (or cannot be inspected).
fn replace_target_traverses_symlink(scope: &Path, raw_target: &str) -> bool {
    let target = Path::new(raw_target);
    let mut cur = if target.is_absolute() {
        PathBuf::new()
    } else {
        scope.to_path_buf()
    };
    for comp in target.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                let Ok(meta) = std::fs::symlink_metadata(&cur) else {
                    return true;
                };
                if meta.file_type().is_symlink() {
                    return true;
                }
                if !cur.pop() {
                    return true;
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                cur.push(comp.as_os_str());
            }
            Component::Normal(seg) => {
                cur.push(seg);
                let Ok(meta) = std::fs::symlink_metadata(&cur) else {
                    return true;
                };
                if meta.file_type().is_symlink() {
                    return true;
                }
            }
        }
    }
    false
}

/// Whether two Go module paths are equal or one is a slash-delimited prefix of the other.
///
/// When a local replacement overlaps any loaded module (in either direction), adding or removing a
/// package under the unused replacement can steal or ambiguously conflict with an import in the
/// loaded module, so the replacement must be hashed conservatively.
fn module_paths_overlap(left: &str, right: &str) -> bool {
    left == right
        || left
            .strip_prefix(right)
            .is_some_and(|rest| rest.starts_with('/'))
        || right
            .strip_prefix(left)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Whether `pattern` uses filesystem-escaping syntax, `go/packages` query syntax, unnormalized
/// slashes/dots (which Go's `search.CleanPatterns` rewrites before matching), or explicitly targets
/// a skipped directory (`.git`, `.gnr8`, or a dot-prefixed wildcard like `.g...`).
fn pattern_escapes_or_unbounded(pattern: &str) -> bool {
    pattern.is_empty()
        || pattern == ".."
        || pattern.starts_with("../")
        || pattern.starts_with('/')
        || pattern.ends_with('/')
        || pattern.contains('\\')
        || pattern.contains('=')
        || pattern.contains(':')
        || pattern.contains('@')
        || pattern.contains("//")
        || pattern.split('/').any(|seg| {
            seg == ".."
                || seg == ".git"
                || seg == ".gnr8"
                || (seg.starts_with('.') && seg != "." && seg != "..." && seg.contains("..."))
        })
        || pattern.split('/').skip(1).any(|seg| seg == ".")
}

/// Whether a configured Go package pattern might match packages inside `module_path`.
///
/// Mirrors Go's `TreeCanMatchPattern` semantics: when a wildcard `...` is present, the prefix
/// before `...` does not need to end at a `/` boundary (so `example.org/a...` can match
/// `example.org/abc`). Fails closed (`true`) for any escaping, unnormalized, query, or
/// skipped-directory pattern.
pub(crate) fn pattern_may_match_module(pattern: &str, module_path: &str) -> bool {
    if pattern_escapes_or_unbounded(pattern) {
        return true;
    }
    if pattern == "." || pattern.starts_with("./") {
        return false;
    }
    if pattern == "all" || pattern == "..." || pattern.starts_with("...") {
        return true;
    }
    if let Some((head, _)) = pattern.split_once("...") {
        if head.is_empty() {
            return true;
        }
        let trimmed = head.trim_end_matches('/');
        if trimmed.is_empty() {
            return true;
        }
        return module_path.starts_with(head) || module_paths_overlap(trimmed, module_path);
    }
    module_paths_overlap(pattern.trim_end_matches('/'), module_path)
}

/// Compute the main module surface and replacement manifest summary for `input`, without eagerly
/// walking unused external local replacement directories.
fn go_gin_scope_surface(input: &Path, cx: &Cx) -> Option<GoScopeSurface> {
    go_gin_scope_surface_with(input, cx, false)
}

fn go_gin_scope_surface_with(
    input: &Path,
    cx: &Cx,
    record_file_sha256: bool,
) -> Option<GoScopeSurface> {
    let scope = go_gin_cache_scope(&cx.project_root, input)?;
    let canon_project_root = std::fs::canonicalize(&cx.project_root).ok()?;
    let main_walk = go_gin_cache_scope_walk(&scope)?;
    let main_hash = hash_go_scope_walk(
        &main_walk,
        &scope,
        &cx.project_root,
        &canon_project_root,
        true,
        record_file_sha256,
    )?;
    let replacements = parse_local_replacements(&scope)?;

    let mut manifest_hasher = blake3::Hasher::new();
    manifest_hasher.update(b"gnr8-go-replace-manifests-v2\n");
    let mut external_replacements = Vec::new();
    for rep in &replacements {
        // Every local replacement directory must exist and be readable to prove the surface.
        std::fs::read_dir(&rep.dir).ok()?;
        let canon_dir = std::fs::canonicalize(&rep.dir).ok()?;
        // Go both `stat`s the raw `replace` target (OS physical path) AND cleans it lexically via
        // `filepath.Clean` before loading packages (relative targets against `canon_scope`). When
        // a symlinked intermediate directory combined with `..` (e.g. `via/../sub`) causes lexical
        // and physical resolution to diverge, decline caching rather than watch the wrong tree.
        let raw_target_path = Path::new(&rep.raw_target);
        if raw_target_path.is_absolute() {
            if std::fs::canonicalize(raw_target_path).ok()? != canon_dir {
                return None;
            }
        } else {
            let lex_canon_dir = resolved_lexically(&main_walk.canon_scope, raw_target_path);
            let phys_scope_dir = scope.join(raw_target_path);
            let phys_canon_dir = main_walk.canon_scope.join(raw_target_path);
            if std::fs::canonicalize(&lex_canon_dir).ok()? != canon_dir
                || std::fs::canonicalize(&phys_scope_dir).ok()? != canon_dir
                || std::fs::canonicalize(&phys_canon_dir).ok()? != canon_dir
            {
                return None;
            }
        }
        let rel_dir = project_relative_key_path(&cx.project_root, &rep.dir);
        let canon_rel_dir = project_relative_key_path(&canon_project_root, &canon_dir);
        manifest_hasher.update(rep.module_path.as_bytes());
        manifest_hasher.update(b"\0");
        manifest_hasher.update(rel_dir.as_bytes());
        manifest_hasher.update(b"\0");
        manifest_hasher.update(canon_rel_dir.as_bytes());
        manifest_hasher.update(b"\0");
        let go_mod_digest = match read_regular_file_nonblocking(&rep.dir.join("go.mod")) {
            NonblockingFileRead::Bytes(b) => digest_file_bytes(&b),
            NonblockingFileRead::NotFound => UNREADABLE_FILE_DIGEST.to_string(),
            NonblockingFileRead::UnreadableRegular | NonblockingFileRead::SpecialOrDirectory => {
                return None;
            }
        };
        manifest_hasher.update(go_mod_digest.as_bytes());
        manifest_hasher.update(b"\0");
        if !is_covered_by_main_scope_walk(&scope, &rep.dir) {
            let must_hash_conservatively = rep.dir.starts_with(&scope)
                || replace_target_traverses_symlink(&scope, &rep.raw_target);
            external_replacements.push(ExternalReplacement {
                rep: rep.clone(),
                must_hash_conservatively,
            });
        }
    }

    let main_module_path = parse_go_mod_module_path(&scope.join("go.mod"));
    let local_rep_mods: std::collections::HashSet<&str> = replacements
        .iter()
        .map(|r| r.module_path.as_str())
        .collect();
    let remote_module_paths: Vec<String> = parse_go_mod_remote_requires(&scope.join("go.mod"))
        .unwrap_or_default()
        .into_iter()
        .map(|(mod_path, _)| mod_path)
        .filter(|mod_path| !local_rep_mods.contains(mod_path.as_str()))
        .collect();
    let main_unwalked_symlink_dirs = main_walk
        .unwalked_symlink_dirs
        .into_iter()
        .map(|(link_path, _, _)| link_path)
        .collect();
    Some(GoScopeSurface {
        scope,
        canon_project_root,
        main_module_path,
        remote_module_paths,
        main_digest: main_hash.digest,
        main_has_cgo: main_hash.has_cgo,
        main_vendor_dir_present: main_walk.vendor_dir_present,
        main_visited_dirs: main_walk.visited_dirs,
        main_unwalked_symlink_dirs,
        all_local_replacements: replacements,
        external_replacements,
        replacement_manifests_digest: manifest_hasher.finalize().to_hex().to_string(),
        main_full_go_file_sha256: main_hash.full_go_file_sha256,
        main_local_go_files: main_hash.local_go_files,
    })
}

/// Digest the filesystem presence and entry kind along the fixed directory prefixes of configured
/// relative patterns (`./extra/...`, `./a/b`), so creating, removing, or retargeting an empty
/// target directory invalidates the key (matching Go's `lstat ./extra/: no such file or directory`).
///
/// Uses the exact same SHA-256 framing as `goextract`'s `computeRelPatternDirsDigest` so
/// `verify_go_gin_cache_bracket` can verify the helper-observed state directly against the host
/// snapshot and reject temporary-directory ABA races during extraction.
fn relative_pattern_dir_presence_digest(
    input: &Path,
    route_package_patterns: &[String],
    schema_package_patterns: &[String],
) -> Option<String> {
    let mut buf = Vec::new();
    buf.extend_from_slice(b"gnr8-go-rel-pattern-dirs-v1\0");
    for (tag, patterns) in [
        (b"routes\0".as_slice(), route_package_patterns),
        (b"schemas\0".as_slice(), schema_package_patterns),
    ] {
        buf.extend_from_slice(tag);
        for pattern in patterns {
            let Some(rel) = pattern.strip_prefix("./") else {
                continue;
            };
            let head = rel.split("...").next().unwrap_or(rel);
            let mut cur = input.to_path_buf();
            for seg in head.split('/').filter(|s| !s.is_empty() && *s != ".") {
                if seg == ".." {
                    return None;
                }
                cur.push(seg);
                let code: u8 = match std::fs::symlink_metadata(&cur) {
                    Ok(meta) if meta.file_type().is_symlink() => match std::fs::metadata(&cur) {
                        Ok(target) if target.file_type().is_dir() => 3,
                        Ok(target) if target.file_type().is_file() => 4,
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => 5,
                        _ => return None,
                    },
                    Ok(meta) if meta.file_type().is_dir() => 1,
                    Ok(meta) if meta.file_type().is_file() => 2,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => 0,
                    _ => return None,
                };
                buf.extend_from_slice(seg.as_bytes());
                buf.extend_from_slice(&[0, code]);
            }
            buf.push(b'\n');
        }
    }
    Some(sha256_hex(&buf))
}

/// Whether `go/packages` would consult an external `GOPACKAGESDRIVER` binary instead of `go list`.
fn dir_has_gopackagesdriver(dir: &Path) -> bool {
    #[cfg(windows)]
    {
        dir.join("gopackagesdriver").is_file()
            || [".exe", ".bat", ".cmd", ".com"]
                .iter()
                .any(|ext| dir.join(format!("gopackagesdriver{ext}")).is_file())
    }
    #[cfg(not(windows))]
    {
        // Match Go's Unix `exec.LookPath` (`!m.IsDir()`), so an executable non-directory special
        // file such as an executable FIFO declines caching without ever being opened.
        std::fs::metadata(dir.join("gopackagesdriver")).is_ok_and(|meta| !meta.is_dir())
    }
}

fn go_packages_driver_active_from(
    env_val: Option<&std::ffi::OsStr>,
    path_env: Option<&std::ffi::OsStr>,
) -> bool {
    match env_val {
        Some(v) if v == std::ffi::OsStr::new("off") => false,
        Some(v) if !v.is_empty() => true,
        _ => path_env.is_some_and(|paths| {
            if paths.is_empty() {
                return false;
            }
            std::env::split_paths(paths).any(|dir| {
                if dir.as_os_str().is_empty() || !dir.is_absolute() {
                    return true;
                }
                // Match Go's `exec.LookPath` (`filepath.Join`), which lexically cleans `..`
                // segments (such as `missing/..` or `symlink/..`), and also check the uncleaned
                // physical path when they differ.
                let cleaned = crate::analyze::helper::lexical_clean_path(&dir);
                dir_has_gopackagesdriver(&cleaned)
                    || (cleaned != dir && dir_has_gopackagesdriver(&dir))
            })
        }),
    }
}

fn go_packages_driver_active() -> bool {
    let env_val = crate::analyze::helper::test_go_env_override("GOPACKAGESDRIVER")
        .or_else(|| std::env::var_os("GOPACKAGESDRIVER"));
    let path_env =
        crate::analyze::helper::test_go_env_override("PATH").or_else(|| std::env::var_os("PATH"));
    go_packages_driver_active_from(env_val.as_deref(), path_env.as_deref())
}

/// The computed Go source cache key paired with the exact relative-pattern directory-presence
/// snapshot embedded inside it, so post-extraction TOCTOU bracketing always validates against the
/// exact snapshot that produced the key.
#[derive(Debug, Clone, PartialEq, Eq)]
struct GoGinCacheKey {
    key: String,
    rel_pattern_dirs: String,
}

fn go_gin_base_cache_key(
    input: &Path,
    route_package_patterns: &[String],
    schema_package_patterns: &[String],
    rel_pattern_dirs: &str,
    extractor: &ExtractorIdentity,
    cx: &Cx,
    surface: &GoScopeSurface,
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"gnr8-go-gin-source-cache-v13\n");
    hasher.update(env!("CARGO_PKG_VERSION").as_bytes());
    hasher.update(b"\n");
    hasher.update(b"extractor\n");
    hasher.update(extractor.binary_hash().as_bytes());
    hasher.update(b"\n");
    hasher.update(b"go-binary\n");
    hasher.update(extractor.go_binary_digest().as_bytes());
    hasher.update(b"\n");
    hasher.update(b"toolchain\n");
    hasher.update(extractor.module_toolchain().as_bytes());
    hasher.update(b"\n");
    hasher.update(b"scope\n");
    update_len_prefixed_bytes(
        &mut hasher,
        project_relative_key_path(&cx.project_root, &surface.scope).as_bytes(),
    );
    hasher.update(b"\n");
    hasher.update(b"input\n");
    update_len_prefixed_bytes(
        &mut hasher,
        project_relative_key_path(&cx.project_root, input).as_bytes(),
    );
    hasher.update(b"\n");
    hasher.update(b"routes\n");
    for pattern in route_package_patterns {
        hasher.update(pattern.as_bytes());
        hasher.update(b"\0");
    }
    hasher.update(b"schemas\n");
    for pattern in schema_package_patterns {
        hasher.update(pattern.as_bytes());
        hasher.update(b"\0");
    }
    hasher.update(b"rel-pattern-dirs\n");
    hasher.update(rel_pattern_dirs.as_bytes());
    hasher.update(b"\nmain\n");
    hasher.update(surface.main_digest.as_bytes());
    hasher.update(b"\nreplace-manifests\n");
    hasher.update(surface.replacement_manifests_digest.as_bytes());
    hasher.finalize().to_hex().to_string()
}

/// Compute the production Go source cache key for one load, returning `None` whenever caching must
/// be declined (unbounded/escaping package patterns, active `GOWORK` including `go env -w GOWORK`,
/// external `GOFLAGS` such as `-overlay`/`-modfile`/`-toolexec`/`-C`, active `GOPACKAGESDRIVER`,
/// production cgo/SWIG in the main module whose `#include` / `CGO_*` inputs cannot be bounded by
/// the Go module tree, or an unprovable module surface).
/// Whether a non-relative wildcard Go package pattern (`...`, `all`, `std`, `cmd`) can match
/// packages outside the recursively hashed main module and local replacements (such as remote
/// `GOMODCACHE` modules or `GOROOT` stdlib subpackages).
fn wildcard_pattern_may_escape_local_modules(
    pattern: &str,
    surface: &GoScopeSurface,
    goroot: &str,
) -> bool {
    if pattern == "." || pattern.starts_with("./") {
        return false;
    }
    if matches!(pattern, "all" | "std" | "cmd") {
        return true;
    }
    let Some((head, _)) = pattern.split_once("...") else {
        return false;
    };
    let trimmed = head.trim_end_matches('/');
    if trimmed.is_empty() {
        return true;
    }
    let strictly_under_local = |local_mod: &str| {
        local_mod
            .split('/')
            .next()
            .is_some_and(|first| first.contains('.'))
            && (head == local_mod
                || head.starts_with(&format!("{local_mod}/"))
                || trimmed == local_mod)
    };
    let covered_by_main = surface
        .main_module_path
        .as_deref()
        .is_some_and(strictly_under_local);
    let covered_by_local_rep = surface
        .all_local_replacements
        .iter()
        .any(|r| strictly_under_local(&r.module_path));
    if !covered_by_main && !covered_by_local_rep {
        return true;
    }
    if surface
        .remote_module_paths
        .iter()
        .any(|remote| pattern_may_match_module(pattern, remote))
    {
        return true;
    }
    if !goroot.is_empty() {
        if let Some(first_seg) = trimmed.split('/').next() {
            let gr = Path::new(goroot);
            if gr.join("src").join(first_seg).exists()
                || gr.join("src").join("vendor").join(first_seg).exists()
            {
                return true;
            }
        }
    }
    false
}

fn go_gin_cache_key_for_load(
    input: &Path,
    route_package_patterns: &[String],
    schema_package_patterns: &[String],
    extractor: &ExtractorIdentity,
    cx: &Cx,
    surface: Option<&GoScopeSurface>,
) -> Option<GoGinCacheKey> {
    if route_package_patterns
        .iter()
        .chain(schema_package_patterns.iter())
        .any(|pattern| pattern_escapes_or_unbounded(pattern))
    {
        return None;
    }
    let gowork_active = !extractor.gowork().is_empty() && extractor.gowork() != "off";
    if gowork_active
        || extractor.has_uncacheable_goflags()
        || extractor.has_uncacheable_cgo_env()
        || go_packages_driver_active()
    {
        return None;
    }
    let surface = surface?;
    if surface.main_has_cgo {
        return None;
    }
    if route_package_patterns
        .iter()
        .chain(schema_package_patterns.iter())
        .any(|pattern| {
            wildcard_pattern_may_escape_local_modules(pattern, surface, extractor.goroot())
        })
    {
        return None;
    }
    if let Some(effective_gomod) = extractor.gomod() {
        let expected_gomod = std::fs::canonicalize(surface.scope.join("go.mod")).ok()?;
        if effective_gomod.is_empty()
            || std::fs::canonicalize(effective_gomod).ok()? != expected_gomod
        {
            return None;
        }
    }
    let rel_pattern_dirs = relative_pattern_dir_presence_digest(
        input,
        route_package_patterns,
        schema_package_patterns,
    )?;
    let key = go_gin_base_cache_key(
        input,
        route_package_patterns,
        schema_package_patterns,
        &rel_pattern_dirs,
        extractor,
        cx,
        surface,
    );
    Some(GoGinCacheKey {
        key,
        rel_pattern_dirs,
    })
}

fn snapshot_external_replacement_digests(
    surface: &GoScopeSurface,
    project_root: &Path,
) -> Option<HashMap<(String, String), String>> {
    if surface.external_replacements.is_empty() {
        return Some(HashMap::new());
    }
    let allow_test_header_narrowing = !surface.main_has_cgo;
    let pairs = crate::parallel::map_ordered(&surface.external_replacements, |ext| {
        let digest = hash_go_scope_dir_with(
            &ext.rep.dir,
            project_root,
            &surface.canon_project_root,
            allow_test_header_narrowing,
        )
        .map(|h| h.digest);
        Ok((
            ext.rep.module_path.clone(),
            project_relative_key_path(project_root, &ext.rep.dir),
            digest,
        ))
    })
    .ok()?;
    let mut out = HashMap::with_capacity(pairs.len());
    for (module_path, rel_dir, digest) in pairs {
        if let Some(digest) = digest {
            out.insert((module_path, rel_dir), digest);
        }
    }
    Some(out)
}

struct ReplacementWalkSummary {
    resolved_closure: bool,
    used_replacements: Vec<RecordedReplacementDigest>,
    visited_dirs: Vec<PathBuf>,
    /// Unwalked directory symlinks encountered inside used replacement modules.
    unwalked_symlinks: Vec<PathBuf>,
    /// Whether any used external replacement contains cgo sources or companion files.
    any_replacement_has_cgo: bool,
    /// Per-file SHA-256 hex digests of Go sources, test files, and manifests inside used
    /// external replacements.
    full_go_file_sha256: HashMap<PathBuf, String>,
    /// Local `.go` files (non-test and `*_test.go`) inside used external replacements as
    /// `(parent_dir, file_path)`.
    local_go_files: Vec<(PathBuf, PathBuf)>,
}

/// Module-relative Go import paths corresponding to an unwalked external symlinked directory
/// `link_path` inside `root`, or `None` when they cannot be proven.
fn unwalked_symlink_import_paths(
    root: &Path,
    module_paths: Option<&[String]>,
    link_path: &Path,
) -> Option<Vec<String>> {
    let norm_root = normalize_lexical_go_path(root);
    let norm_link = normalize_lexical_go_path(link_path);
    let rel_to_root = relative_path_key(norm_link.strip_prefix(&norm_root).ok()?);
    if rel_to_root.is_empty() {
        return None;
    }
    let mod_paths = module_paths.filter(|paths| !paths.is_empty())?;
    Some(
        mod_paths
            .iter()
            .map(|mod_path| format!("{mod_path}/{rel_to_root}"))
            .collect(),
    )
}

/// Whether an unwalked symlinked directory `link_path` inside `root` could shadow any
/// loaded Go package import path (for example, `mod-a/b` shadowing a loaded `example.org/a/b`
/// package from an overlapping module `mod-a-b` once Go files are added under `mod-a/b`'s target).
///
/// `sorted_loaded_package_paths` MUST be sorted lexically.
fn unwalked_symlink_shadows_loaded_import(
    root: &Path,
    module_paths: Option<&[String]>,
    link_path: &Path,
    sorted_loaded_package_paths: &[&str],
) -> bool {
    let Some(link_imports) = unwalked_symlink_import_paths(root, module_paths, link_path) else {
        return true;
    };
    link_imports.iter().any(|link_import| {
        if sorted_loaded_package_paths
            .binary_search(&link_import.as_str())
            .is_ok()
        {
            return true;
        }
        let prefix = format!("{link_import}/");
        let idx = sorted_loaded_package_paths.partition_point(|pkg| *pkg < prefix.as_str());
        sorted_loaded_package_paths
            .get(idx)
            .is_some_and(|pkg| pkg.starts_with(prefix.as_str()))
    })
}

/// Whether a non-relative import-path pattern's fixed prefix before `...` reaches or enters
/// `link_import`.
///
/// Go's wildcard walks (`all`, `...`, `example.org/p/...`) do not follow directory symlinks, so a
/// pattern rooted ABOVE `link_import` (such as `example.org/p` or `example.org/p/...`) does not
/// traverse an unrelated symlink under `web/node_modules/pkg`, whereas an explicit target AT or
/// BENEATH `link_import` (`example.org/p/web/node_modules/pkg`, `.../pkg/sub`, `.../pkg/...`) does
/// reach the symlink and must decline caching.
fn import_pattern_may_traverse_symlink(pattern: &str, link_import: &str) -> bool {
    if pattern == "all" || pattern == "..." || pattern.starts_with("...") {
        return false;
    }
    let fixed = pattern
        .split("...")
        .next()
        .unwrap_or(pattern)
        .trim_end_matches('/');
    !fixed.is_empty()
        && (fixed == link_import
            || fixed
                .strip_prefix(link_import)
                .is_some_and(|rest| rest.starts_with('/')))
}

/// Whether `pattern` may explicitly traverse or target an unwalked symlinked directory
/// `link_path` inside `root`.
///
/// Relative patterns (`.` / `./...` / `./sub/...`) are resolved against `pattern_base` (the actual
/// extraction input directory Go receives in `packages.Config.Dir`, NOT necessarily the module
/// root!). Unsupported or ambiguous pattern spellings (`..`, `../`, leading `/`, `\`, `=`, etc.)
/// fail closed.
fn pattern_may_traverse_unwalked_symlink(
    pattern_base: &Path,
    root: &Path,
    module_paths: Option<&[String]>,
    link_path: &Path,
    pattern: &str,
) -> bool {
    if pattern_escapes_or_unbounded(pattern) {
        return true;
    }
    let norm_base = normalize_lexical_go_path(pattern_base);
    let norm_link = normalize_lexical_go_path(link_path);
    if pattern == "." || pattern == "./..." {
        return norm_base.starts_with(&norm_link);
    }
    if let Some(rel_pat) = pattern.strip_prefix("./") {
        if norm_base.starts_with(&norm_link) {
            return true;
        }
        let Ok(rel_to_base_path) = norm_link.strip_prefix(&norm_base) else {
            return false;
        };
        let rel_to_base = relative_path_key(rel_to_base_path);
        let fixed = rel_pat
            .split("...")
            .next()
            .unwrap_or(rel_pat)
            .split('/')
            .filter(|seg| !seg.is_empty() && *seg != ".")
            .collect::<Vec<_>>()
            .join("/");
        return !fixed.is_empty()
            && (fixed == rel_to_base
                || fixed
                    .strip_prefix(&rel_to_base)
                    .is_some_and(|rest| rest.starts_with('/')));
    }
    let Some(link_imports) = unwalked_symlink_import_paths(root, module_paths, link_path) else {
        return true;
    };
    link_imports
        .iter()
        .any(|link_import| import_pattern_may_traverse_symlink(pattern, link_import))
}

fn path_has_skipped_go_segment(path: &str) -> bool {
    path.split(['/', '\\'])
        .any(|seg| matches!(seg, ".git" | ".gnr8"))
}

fn replace_non_trailing_vendor(path: &str) -> String {
    if !path.contains("vendor") {
        return path.to_string();
    }
    let mut elems: Vec<&str> = path.split('/').collect();
    if let Some(last) = elems.len().checked_sub(1) {
        for elem in &mut elems[..last] {
            if *elem == "vendor" {
                *elem = "\0";
            }
        }
    }
    elems.join("/")
}

fn match_simple_go_wildcard(pattern: &str, candidate: &str) -> bool {
    if !pattern.contains("...") {
        return pattern == candidate;
    }
    let parts: Vec<&str> = pattern.split("...").collect();
    let mut pos = 0usize;
    for (idx, part) in parts.iter().enumerate() {
        if idx == 0 {
            if !candidate.starts_with(part) {
                return false;
            }
            pos = part.len();
            continue;
        }
        if idx == parts.len() - 1 {
            if part.is_empty() {
                return true;
            }
            return candidate.len().saturating_sub(pos) >= part.len()
                && candidate[pos..].ends_with(part);
        }
        if part.is_empty() {
            continue;
        }
        let Some(found) = candidate[pos..].find(part) else {
            return false;
        };
        pos += found + part.len();
    }
    true
}

fn match_vendor_excluded_go_wildcard(pat: &str, cand: &str) -> bool {
    let mut p_iter = pat.split('\0');
    let mut c_iter = cand.split('\0');
    loop {
        match (p_iter.next(), c_iter.next()) {
            (Some(p), Some(c)) => {
                if !match_simple_go_wildcard(p, c) {
                    return false;
                }
            }
            (None, None) => return true,
            _ => return false,
        }
    }
}

/// Matches `cmd/internal/pkgpattern.MatchPattern`:
/// only a trailing `/...` is optional (intermediate `/.../` never collapses to `/`), and
/// wildcards never match a non-trailing `vendor` segment unless written explicitly.
fn match_go_wildcard_pattern(pattern: &str, candidate: &str) -> bool {
    if pattern.contains('\0') || candidate.contains('\0') {
        return false;
    }
    let pat = replace_non_trailing_vendor(pattern);
    let cand = replace_non_trailing_vendor(candidate);
    if let Some(base) = pat.strip_suffix("/\0/...") {
        return match_vendor_excluded_go_wildcard(&format!("{base}/vendor"), &cand)
            || match_vendor_excluded_go_wildcard(&pat, &cand);
    }
    if pat == "\0/..." {
        return match_vendor_excluded_go_wildcard("/vendor", &cand)
            || match_vendor_excluded_go_wildcard(&pat, &cand);
    }
    if let Some(base) = pat.strip_suffix("/...") {
        if match_vendor_excluded_go_wildcard(base, &cand) {
            return true;
        }
    }
    match_vendor_excluded_go_wildcard(&pat, &cand)
}

fn has_non_trailing_vendor_segment(dir_prefix: &str) -> bool {
    if dir_prefix.is_empty() || !dir_prefix.contains("vendor") {
        return false;
    }
    let elems: Vec<&str> = dir_prefix.split('/').collect();
    elems.len() > 1 && elems[..elems.len() - 1].contains(&"vendor")
}

fn wildcard_fixed_dir_prefix(rest: &str) -> &str {
    let before_dots = rest.split("...").next().unwrap_or("");
    before_dots.rsplit_once('/').map_or("", |(dir, _)| dir)
}

#[derive(Default)]
struct GoModIgnorePatterns {
    relative_patterns: Vec<String>,
    any_patterns: Vec<String>,
}

impl GoModIgnorePatterns {
    /// Matches `cmd/go/internal/search.normalizePath`: convert OS separators (`\` only on Windows)
    /// and add leading/trailing `/` without collapsing repeated slashes.
    fn normalize_path(raw: &str) -> String {
        let mut s = if cfg!(windows) {
            raw.replace('\\', "/")
        } else {
            raw.to_string()
        };
        if !s.starts_with('/') {
            s.insert(0, '/');
        }
        if !s.ends_with('/') {
            s.push('/');
        }
        s
    }

    fn from_go_mod(go_mod_path: &Path) -> Self {
        let NonblockingFileRead::Bytes(bytes) = read_regular_file_nonblocking(go_mod_path) else {
            return Self::default();
        };
        let Ok(raw) = String::from_utf8(bytes) else {
            return Self::default();
        };
        let text = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw);
        let mut out = Self::default();
        let mut in_ignore = false;
        let mut push_pat = |pat: &str| {
            if let Some(rest) = pat.strip_prefix("./") {
                out.relative_patterns.push(Self::normalize_path(rest));
            } else {
                out.any_patterns.push(Self::normalize_path(pat));
            }
        };
        for line in text.lines() {
            let Some(tokens) = tokenize_go_mod_line(line) else {
                continue;
            };
            if tokens.is_empty() {
                continue;
            }
            if in_ignore {
                if tokens[0].is_rparen() {
                    in_ignore = false;
                } else {
                    push_pat(&tokens[0].text);
                }
                continue;
            }
            if tokens[0].is_keyword("ignore") {
                if tokens.len() == 2 && tokens[1].is_lparen() {
                    in_ignore = true;
                } else if tokens.len() >= 4
                    && tokens[1].is_lparen()
                    && tokens.last().is_some_and(GoModToken::is_rparen)
                {
                    for tok in &tokens[2..tokens.len() - 1] {
                        push_pat(&tok.text);
                    }
                } else if tokens.len() >= 2 && !tokens[1].is_lparen() && !tokens[1].is_rparen() {
                    push_pat(&tokens[1].text);
                }
            }
        }
        out
    }

    /// Matches `cmd/go/internal/search.IgnorePatterns.ShouldIgnore`:
    /// `./x` ignores only `x` rooted at the module root; `x` ignores `x` at any depth.
    fn should_ignore(&self, rel_slash: &str) -> bool {
        if (self.relative_patterns.is_empty() && self.any_patterns.is_empty())
            || rel_slash.is_empty()
        {
            return false;
        }
        let norm = Self::normalize_path(rel_slash);
        self.relative_patterns
            .iter()
            .any(|pat| norm.starts_with(pat))
            || self.any_patterns.iter().any(|pat| norm.contains(pat))
    }
}

/// Canonicalize ONLY the parent directory of `p` while preserving the exact leaf filename so
/// distinct symlinked filenames (e.g. `Thing_test.go -> thing_test.go` or `dupe.go -> p.go`)
/// never collapse onto their target's path in `reported_paths`.
fn canonicalize_parent_keep_leaf(p: &Path) -> Option<PathBuf> {
    let parent = p.parent()?;
    let leaf = p.file_name()?;
    let canon_parent = std::fs::canonicalize(parent).ok()?;
    Some(normalize_lexical_go_path(&canon_parent).join(leaf))
}

#[allow(clippy::too_many_lines)]
fn collect_go_pattern_covered_dirs(
    resolved_input: &Path,
    surface: &GoScopeSurface,
    scope_patterns: &[String],
) -> std::collections::HashSet<PathBuf> {
    let mut covered = std::collections::HashSet::new();
    let insert_dir = |set: &mut std::collections::HashSet<PathBuf>, dir: &Path| {
        let norm = normalize_lexical_go_path(dir);
        if let Ok(canon) = std::fs::canonicalize(&norm) {
            set.insert(normalize_lexical_go_path(&canon));
        }
        set.insert(norm);
    };
    let walk_matching = |covered: &mut std::collections::HashSet<PathBuf>,
                         root: &Path,
                         start_dir: &Path,
                         ignores: &GoModIgnorePatterns,
                         prune_vendor_descendants: bool,
                         prune_vendor_from_start: bool,
                         check_root_ignore: bool,
                         keep: &dyn Fn(&Path) -> bool| {
        let Ok(meta) = std::fs::metadata(start_dir) else {
            return;
        };
        if !meta.is_dir() {
            return;
        }
        let clean_start = normalize_lexical_go_path(start_dir);
        let mut stack = vec![clean_start.clone()];
        let mut visited = std::collections::HashSet::new();
        while let Some(dir) = stack.pop() {
            if !visited.insert(dir.clone()) {
                continue;
            }
            if dir == root {
                if check_root_ignore && ignores.should_ignore(".") {
                    continue;
                }
            } else if let Ok(rel) = dir.strip_prefix(root) {
                let rel_key = relative_path_key(rel);
                if ignores.should_ignore(&rel_key) {
                    continue;
                }
            }
            if keep(&dir) {
                insert_dir(covered, &dir);
            }
            // Match `cmd/go/internal/modload/search.go`: evaluate `vendor` itself as a package
            // directory, then prune descendants inside `vendor/` when vendor pruning applies.
            if prune_vendor_descendants
                && dir.file_name().is_some_and(|n| n == "vendor")
                && ((prune_vendor_from_start && dir != clean_start)
                    || (!prune_vendor_from_start && dir != root))
            {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(name_str) = name.to_str() else {
                    continue;
                };
                if name_str.is_empty()
                    || name_str.starts_with('.')
                    || name_str.starts_with('_')
                    || name_str == "testdata"
                {
                    continue;
                }
                let full = dir.join(&name);
                let Ok(lmeta) = std::fs::symlink_metadata(&full) else {
                    continue;
                };
                if lmeta.file_type().is_symlink() || !lmeta.file_type().is_dir() {
                    continue;
                }
                if full != root && full.join("go.mod").is_file() {
                    continue;
                }
                if full != root {
                    if let Ok(rel) = full.strip_prefix(root) {
                        let rel_key = relative_path_key(rel);
                        if ignores.should_ignore(&rel_key) {
                            continue;
                        }
                    }
                }
                stack.push(full);
            }
        }
    };

    let clean_target = normalize_lexical_go_path(resolved_input);
    let norm_scope = normalize_lexical_go_path(&surface.scope);
    let main_ignores = GoModIgnorePatterns::from_go_mod(&surface.scope.join("go.mod"));
    let main_mod_root = surface
        .main_module_path
        .as_ref()
        .map(|m| (m.clone(), norm_scope.clone()));
    let mut mod_roots: Vec<(String, PathBuf, bool, GoModIgnorePatterns)> = Vec::new();
    if let Some((main_mod, main_dir)) = main_mod_root.as_ref() {
        mod_roots.push((
            main_mod.clone(),
            main_dir.clone(),
            true,
            GoModIgnorePatterns::from_go_mod(&surface.scope.join("go.mod")),
        ));
    }
    for rep in &surface.all_local_replacements {
        mod_roots.push((
            rep.module_path.clone(),
            normalize_lexical_go_path(&rep.dir),
            false,
            GoModIgnorePatterns::from_go_mod(&rep.dir.join("go.mod")),
        ));
    }
    let cand_shadowed_by_main = |cand: &str, is_main: bool| -> bool {
        if is_main {
            return false;
        }
        let Some((main_mod, main_dir)) = main_mod_root.as_ref() else {
            return false;
        };
        let prefix = format!("{main_mod}/");
        let Some(sub) = cand.strip_prefix(&prefix) else {
            return false;
        };
        if sub.is_empty() {
            return false;
        }
        // Match `cmd/go` native `ignore` directives in the main module's `go.mod`: an ignored
        // directory in the main module is skipped during wildcard traversal and does not shadow
        // an overlapping replacement.
        if main_ignores.should_ignore(sub) {
            return false;
        }
        // Match `cmd/go`'s per-directory main-module shadowing for wildcard patterns:
        // a candidate directory under a local replacement is shadowed only when every segment
        // from `main_dir` down to `main_dir/sub` is a real non-symlink directory not inside a
        // nested `go.mod` submodule.
        let mut cur = main_dir.clone();
        for seg in sub.split('/') {
            if seg.is_empty() {
                return false;
            }
            cur.push(seg);
            let Ok(lmeta) = std::fs::symlink_metadata(&cur) else {
                return false;
            };
            if lmeta.file_type().is_symlink() || !lmeta.file_type().is_dir() {
                return false;
            }
            if cur.join("go.mod").is_file() {
                return false;
            }
        }
        true
    };

    let rel_walk_root = if clean_target.starts_with(&norm_scope) {
        &norm_scope
    } else {
        &clean_target
    };
    let default_patterns = ["./..."];
    let patterns: Vec<&str> = if scope_patterns.is_empty() {
        default_patterns.to_vec()
    } else {
        scope_patterns.iter().map(String::as_str).collect()
    };

    for pat in patterns {
        if pat == "." {
            insert_dir(&mut covered, &clean_target);
            continue;
        }
        if pat == "./..." {
            walk_matching(
                &mut covered,
                rel_walk_root,
                &clean_target,
                &main_ignores,
                true,
                true,
                true,
                &|_| true,
            );
            continue;
        }
        if let Some(rest) = pat.strip_prefix("./") {
            if rest.contains("...") {
                let dir_prefix = wildcard_fixed_dir_prefix(rest);
                let sub = if dir_prefix.is_empty() {
                    clean_target.clone()
                } else {
                    normalize_lexical_go_path(&clean_target.join(dir_prefix))
                };
                let prune_vendor = !pat.contains("vendor");
                walk_matching(
                    &mut covered,
                    rel_walk_root,
                    &sub,
                    &main_ignores,
                    prune_vendor,
                    true,
                    true,
                    &|dir| {
                        let Ok(rel) = dir.strip_prefix(&clean_target) else {
                            return false;
                        };
                        let rel_key = relative_path_key(rel);
                        let cand = if rel_key.is_empty() {
                            ".".to_string()
                        } else {
                            format!("./{rel_key}")
                        };
                        match_go_wildcard_pattern(pat, &cand)
                    },
                );
            } else {
                let sub = normalize_lexical_go_path(&clean_target.join(rest));
                if sub.is_dir() {
                    insert_dir(&mut covered, &sub);
                }
            }
            continue;
        }
        for (mod_path, mod_dir, is_main, mod_ignores) in &mod_roots {
            if pat == mod_path {
                if mod_dir.is_dir() {
                    insert_dir(&mut covered, mod_dir);
                }
                continue;
            }
            let prefix = format!("{mod_path}/");
            if let Some(rest) = pat.strip_prefix(&prefix) {
                if rest.contains("...") {
                    let dir_prefix = wildcard_fixed_dir_prefix(rest);
                    if has_non_trailing_vendor_segment(dir_prefix) {
                        continue;
                    }
                    let sub = if dir_prefix.is_empty() {
                        mod_dir.clone()
                    } else {
                        normalize_lexical_go_path(&mod_dir.join(dir_prefix))
                    };
                    walk_matching(
                        &mut covered,
                        mod_dir,
                        &sub,
                        mod_ignores,
                        true,
                        false,
                        false,
                        &|dir| {
                            let Ok(rel) = dir.strip_prefix(mod_dir) else {
                                return false;
                            };
                            let rel_key = relative_path_key(rel);
                            let cand = if rel_key.is_empty() {
                                mod_path.clone()
                            } else {
                                format!("{mod_path}/{rel_key}")
                            };
                            if cand_shadowed_by_main(&cand, *is_main) {
                                return false;
                            }
                            match_go_wildcard_pattern(pat, &cand)
                        },
                    );
                } else {
                    let sub = normalize_lexical_go_path(&mod_dir.join(rest));
                    if sub.is_dir() {
                        insert_dir(&mut covered, &sub);
                    }
                }
                continue;
            }
            if pat.contains("...") && pattern_may_match_module(pat, mod_path) {
                walk_matching(
                    &mut covered,
                    mod_dir,
                    mod_dir,
                    mod_ignores,
                    true,
                    false,
                    false,
                    &|dir| {
                        let Ok(rel) = dir.strip_prefix(mod_dir) else {
                            return false;
                        };
                        let rel_key = relative_path_key(rel);
                        let cand = if rel_key.is_empty() {
                            mod_path.clone()
                        } else {
                            format!("{mod_path}/{rel_key}")
                        };
                        if cand_shadowed_by_main(&cand, *is_main) {
                            return false;
                        }
                        match_go_wildcard_pattern(pat, &cand)
                    },
                );
            }
        }
    }
    covered
}

/// Bracket a completed `goextract` run against pre-extraction snapshots before writing to cache or
/// `Store`.
///
/// Returns `None` if ANY input in `main_digest`, `replacement_manifests_digest`,
/// `before_pattern_dirs`, or any used external replacement changed while `goextract` was executing
/// (or lacked a pre-extraction snapshot), or if loading encountered any `source.load.*` failure,
/// empty module closure, production cgo/SWIG, skipped-directory package import, or per-scope root
/// mismatch.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn verify_go_gin_cache_bracket(
    resolved_input: &Path,
    cx: &Cx,
    before: &GoScopeSurface,
    before_pattern_dirs: &str,
    pre_rep_digests: Option<&HashMap<(String, String), String>>,
    loaded_module: &str,
    loaded_modules: &[String],
    loaded_package_dirs: &[String],
    loaded_route_root_dirs: &[String],
    loaded_schema_root_dirs: &[String],
    loaded_package_paths: &[String],
    loaded_parsed_local_files: &[crate::analyze::helper::ParsedLocalFileDigest],
    loaded_diagnostics: &[crate::graph::Diagnostic],
    loaded_has_cgo: bool,
    loaded_vendor_dir_present: Option<bool>,
    loaded_rel_pattern_dirs_digest: &str,
    route_package_patterns: &[String],
    schema_package_patterns: &[String],
) -> Option<(bool, Vec<RecordedReplacementDigest>)> {
    if route_package_patterns
        .iter()
        .chain(schema_package_patterns.iter())
        .any(|pat| pattern_escapes_or_unbounded(pat))
    {
        return None;
    }
    // Decline caching whenever any non-GOROOT package in the loaded dependency closure invokes
    // cgo/SWIG (including versioned GOMODCACHE dependencies, which can `#include` via CGO_CFLAGS),
    // or whenever `go/packages` reported any loader failure (`source.load.*`) or empty closure.
    if loaded_has_cgo
        || loaded_modules.is_empty()
        || loaded_diagnostics
            .iter()
            .any(|diag| diag.code.starts_with("source.load."))
    {
        return None;
    }
    // Decline caching whenever any loaded package import path touches a directory skipped by the
    // walk (`.git` or `.gnr8`), preventing clean-to-ambiguous transitions across overlapping
    // replacements.
    if loaded_package_paths
        .iter()
        .any(|pkg| path_has_skipped_go_segment(pkg))
    {
        return None;
    }
    let after_pattern_dirs = relative_pattern_dir_presence_digest(
        resolved_input,
        route_package_patterns,
        schema_package_patterns,
    )?;
    if after_pattern_dirs != before_pattern_dirs
        || loaded_rel_pattern_dirs_digest != after_pattern_dirs
    {
        return None;
    }
    let after = go_gin_scope_surface_with(resolved_input, cx, true)?;
    if after.main_has_cgo
        || after.main_digest != before.main_digest
        || after.replacement_manifests_digest != before.replacement_manifests_digest
        || after.main_vendor_dir_present != before.main_vendor_dir_present
        || loaded_vendor_dir_present != Some(after.main_vendor_dir_present)
    {
        return None;
    }
    // Reject concurrent `go.mod` module-rename ABA edits (`orig -> temp -> orig`) where the
    // loaded graph carries a different module identity than the committed `go.mod` on disk.
    if !loaded_module.is_empty()
        && after
            .main_module_path
            .as_deref()
            .is_some_and(|declared| declared != loaded_module)
    {
        return None;
    }
    let summary = compute_used_replacement_digests(
        &after,
        loaded_modules,
        loaded_package_paths,
        route_package_patterns,
        schema_package_patterns,
        &cx.project_root,
    )?;
    if summary.any_replacement_has_cgo {
        // Production cgo/SWIG preambles can `#include` arbitrary extensions or symlinked headers
        // and depend on `CGO_*` env flags outside the Go module tree; decline caching cleanly.
        return None;
    }
    let has_unwalked_symlinks =
        !after.main_unwalked_symlink_dirs.is_empty() || !summary.unwalked_symlinks.is_empty();
    if has_unwalked_symlinks {
        // Symlinked directories are not walked. Caching is sound only when the Go load completed
        // with zero loader/parse/type errors (`!loaded_modules.is_empty()`), reported loaded local
        // package dirs and import paths, every loaded dir was visited outside unwalked symlinks,
        // no unwalked symlink could shadow a loaded Go package import path, and no configured
        // package pattern traverses or matches any unwalked symlink.
        if loaded_modules.is_empty()
            || loaded_package_dirs.is_empty()
            || loaded_package_paths.is_empty()
        {
            return None;
        }
        let mut sorted_loaded_package_paths: Vec<&str> =
            loaded_package_paths.iter().map(String::as_str).collect();
        sorted_loaded_package_paths.sort_unstable();

        let main_mod_paths = parse_go_mod_module_path(&after.scope.join("go.mod")).map(|m| vec![m]);
        // Every module root that could claim an unwalked symlink's directory: the main module PLUS
        // every local replacement (including in-scope replacements covered by `main_digest`).
        let mut module_roots: Vec<(PathBuf, Option<Vec<String>>)> =
            Vec::with_capacity(1 + after.all_local_replacements.len());
        module_roots.push((normalize_lexical_go_path(&after.scope), main_mod_paths));
        for rep in &after.all_local_replacements {
            let declared_mod = parse_go_mod_module_path(&rep.dir.join("go.mod"));
            let mod_paths = declared_mod.map(|m| {
                if m == rep.module_path {
                    vec![m]
                } else {
                    vec![rep.module_path.clone(), m]
                }
            });
            module_roots.push((normalize_lexical_go_path(&rep.dir), mod_paths));
        }

        let default_patterns = ["./..."];
        let effective_route_patterns: Vec<&str> = if route_package_patterns.is_empty() {
            default_patterns.to_vec()
        } else {
            route_package_patterns.iter().map(String::as_str).collect()
        };
        let effective_schema_patterns: Vec<&str> = if schema_package_patterns.is_empty() {
            default_patterns.to_vec()
        } else {
            schema_package_patterns.iter().map(String::as_str).collect()
        };

        let all_unwalked_links: Vec<&Path> = after
            .main_unwalked_symlink_dirs
            .iter()
            .chain(summary.unwalked_symlinks.iter())
            .map(PathBuf::as_path)
            .collect();
        for link in all_unwalked_links {
            let norm_link = normalize_lexical_go_path(link);
            let mut matched_any_root = false;
            for (root, mod_paths) in &module_roots {
                if !norm_link.starts_with(root) || norm_link == *root {
                    continue;
                }
                matched_any_root = true;
                if unwalked_symlink_shadows_loaded_import(
                    root,
                    mod_paths.as_deref(),
                    &norm_link,
                    &sorted_loaded_package_paths,
                ) {
                    return None;
                }
                if effective_route_patterns
                    .iter()
                    .chain(effective_schema_patterns.iter())
                    .any(|pat| {
                        pattern_may_traverse_unwalked_symlink(
                            resolved_input,
                            root,
                            mod_paths.as_deref(),
                            &norm_link,
                            pat,
                        )
                    })
                {
                    return None;
                }
            }
            if !matched_any_root {
                return None;
            }
        }
    }
    if !loaded_package_dirs.is_empty() {
        let mut visited: std::collections::HashSet<PathBuf> =
            after.main_visited_dirs.iter().cloned().collect();
        visited.extend(summary.visited_dirs);
        for pkg_dir in loaded_package_dirs {
            let norm = normalize_lexical_go_path(Path::new(pkg_dir));
            if !visited.contains(&norm) {
                return None;
            }
        }
        // Every extraction that loaded local packages must supply verified parsed-byte digests so
        // concurrent ABA edits (`OnDisk -> Temporary -> OnDisk`) or temporary deletions cannot
        // persist a graph that never matched the committed snapshot.
        if loaded_parsed_local_files.is_empty() {
            return None;
        }
    }
    let mut verified_sha256 = after.main_full_go_file_sha256.clone();
    verified_sha256.extend(summary.full_go_file_sha256);
    let mut reported_paths: std::collections::HashSet<PathBuf> =
        std::collections::HashSet::with_capacity(loaded_parsed_local_files.len() * 2);
    for entry in loaded_parsed_local_files {
        let norm = normalize_lexical_go_path(Path::new(&entry.path));
        let parent_canon = canonicalize_parent_keep_leaf(&norm);
        let matched = verified_sha256
            .get(&norm)
            .or_else(|| parent_canon.as_ref().and_then(|c| verified_sha256.get(c)))
            .is_some_and(|actual| actual == &entry.sha256);
        if !matched {
            return None;
        }
        reported_paths.insert(norm);
        if let Some(c) = parent_canon {
            reported_paths.insert(c);
        }
    }
    let path_reported = |p: &Path| {
        let norm = normalize_lexical_go_path(p);
        reported_paths.contains(&norm)
            || canonicalize_parent_keep_leaf(&norm).is_some_and(|c| reported_paths.contains(&c))
    };
    // Unconditionally require `go.mod`, `go.sum`, and `vendor/modules.txt` (when present on disk)
    // to have been verified and reported by `goextract`, and unconditionally validate pattern
    // coverage even when `loaded_package_dirs` is empty (e.g. a remote package loaded while the
    // sole local `.go` file temporarily disappeared).
    for manifest in [
        after.scope.join("go.mod"),
        after.scope.join("go.sum"),
        after.scope.join("vendor").join("modules.txt"),
    ] {
        if manifest.is_file() && !path_reported(&manifest) {
            return None;
        }
    }
    // Reject any loaded package directory that resides inside an undeclared nested `go.mod`
    // submodule beneath `after.scope`, and require every actually-loaded local replacement's
    // `go.mod` to be verified in `reported_paths`.
    let norm_scope = normalize_lexical_go_path(&after.scope);
    let canon_scope = std::fs::canonicalize(&norm_scope)
        .ok()
        .map(|c| normalize_lexical_go_path(&c));
    let mut declared_rep_roots: std::collections::HashSet<PathBuf> =
        std::collections::HashSet::new();
    declared_rep_roots.insert(norm_scope.clone());
    if let Some(cs) = canon_scope.as_ref() {
        declared_rep_roots.insert(cs.clone());
    }
    for rep in &after.all_local_replacements {
        let nr = normalize_lexical_go_path(&rep.dir);
        if let Ok(cr) = std::fs::canonicalize(&nr) {
            declared_rep_roots.insert(normalize_lexical_go_path(&cr));
        }
        declared_rep_roots.insert(nr);
    }
    for pkg_dir in loaded_package_dirs {
        let norm = normalize_lexical_go_path(Path::new(pkg_dir));
        let canon = std::fs::canonicalize(&norm)
            .ok()
            .map(|c| normalize_lexical_go_path(&c));
        let under_main = norm.starts_with(&norm_scope)
            || canon
                .as_ref()
                .zip(canon_scope.as_ref())
                .is_some_and(|(c, cs)| c.starts_with(cs));
        if under_main {
            let base = if norm.starts_with(&norm_scope) {
                &norm_scope
            } else {
                canon_scope.as_deref().unwrap_or(&norm_scope)
            };
            let mut cur = if norm.starts_with(base) {
                norm.clone()
            } else {
                canon.clone().unwrap_or_else(|| norm.clone())
            };
            while cur != *base && cur.starts_with(base) {
                if cur.join("go.mod").is_file() && !declared_rep_roots.contains(&cur) {
                    return None;
                }
                if !cur.pop() {
                    break;
                }
            }
        }
        for rep in &after.all_local_replacements {
            let rep_norm = normalize_lexical_go_path(&rep.dir);
            let rep_canon = std::fs::canonicalize(&rep_norm)
                .ok()
                .map(|c| normalize_lexical_go_path(&c));
            let in_rep = norm.starts_with(&rep_norm)
                || canon
                    .as_ref()
                    .zip(rep_canon.as_ref())
                    .is_some_and(|(c, rc)| c.starts_with(rc));
            if in_rep {
                let rep_mod = rep.dir.join("go.mod");
                if rep_mod.is_file() && !path_reported(&rep_mod) {
                    return None;
                }
                // Also reject any loaded package directory inside an undeclared nested
                // `go.mod` submodule beneath this local replacement root.
                let rep_base = if norm.starts_with(&rep_norm) {
                    &rep_norm
                } else {
                    rep_canon.as_deref().unwrap_or(&rep_norm)
                };
                let mut cur = if norm.starts_with(rep_base) {
                    norm.clone()
                } else {
                    canon.clone().unwrap_or_else(|| norm.clone())
                };
                while cur != *rep_base && cur.starts_with(rep_base) {
                    if cur.join("go.mod").is_file() && !declared_rep_roots.contains(&cur) {
                        return None;
                    }
                    if !cur.pop() {
                        break;
                    }
                }
            }
        }
    }
    // Validate per-scope root membership separately for route and schema patterns so a
    // transitively imported package (such as an overlapping replacement shadowed during
    // extraction and unshadowed before commit) cannot conceal a missing route/schema root.
    let route_covered_dirs =
        collect_go_pattern_covered_dirs(resolved_input, &after, route_package_patterns);
    let schema_covered_dirs =
        collect_go_pattern_covered_dirs(resolved_input, &after, schema_package_patterns);
    let build_dir_set = |dirs: &[String]| {
        let mut set = std::collections::HashSet::with_capacity(dirs.len() * 2);
        for d in dirs {
            let norm = normalize_lexical_go_path(Path::new(d));
            if let Ok(canon) = std::fs::canonicalize(&norm) {
                set.insert(normalize_lexical_go_path(&canon));
            }
            set.insert(norm);
        }
        set
    };
    let route_root_set = build_dir_set(loaded_route_root_dirs);
    let schema_root_set = build_dir_set(loaded_schema_root_dirs);
    let dir_in_set = |dir: &str, set: &std::collections::HashSet<PathBuf>| {
        let norm = normalize_lexical_go_path(Path::new(dir));
        set.contains(&norm)
            || std::fs::canonicalize(&norm)
                .is_ok_and(|c| set.contains(&normalize_lexical_go_path(&c)))
    };
    for pkg_dir in loaded_package_dirs {
        if dir_in_set(pkg_dir, &route_covered_dirs) && !dir_in_set(pkg_dir, &route_root_set) {
            return None;
        }
        if dir_in_set(pkg_dir, &schema_covered_dirs) && !dir_in_set(pkg_dir, &schema_root_set) {
            return None;
        }
    }
    for root_dir in loaded_route_root_dirs {
        if !dir_in_set(root_dir, &route_covered_dirs) {
            return None;
        }
    }
    for root_dir in loaded_schema_root_dirs {
        if !dir_in_set(root_dir, &schema_covered_dirs) {
            return None;
        }
    }

    // Cover BOTH loaded package directories AND every directory matched by the configured
    // route/schema patterns so temporary deletion of an independent package's sole `.go`
    // file, a conflicting `*_test.go` file, or a symlinked filename cannot persist a stale
    // graph (even when zero local packages were loaded).
    let mut covered_dirs = route_covered_dirs;
    covered_dirs.extend(schema_covered_dirs);
    for pkg_dir in loaded_package_dirs {
        let norm = normalize_lexical_go_path(Path::new(pkg_dir));
        if let Ok(canon) = std::fs::canonicalize(&norm) {
            covered_dirs.insert(normalize_lexical_go_path(&canon));
        }
        covered_dirs.insert(norm);
    }
    for (parent_dir, file_path) in after
        .main_local_go_files
        .into_iter()
        .chain(summary.local_go_files)
    {
        if covered_dirs.contains(&parent_dir) && !path_reported(&file_path) {
            return None;
        }
    }
    if !summary.used_replacements.is_empty() {
        let pre = pre_rep_digests?;
        for used in &summary.used_replacements {
            let expected = pre.get(&(used.module_path.clone(), used.dir.clone()))?;
            if expected != &used.digest {
                return None;
            }
        }
    }
    Some((summary.resolved_closure, summary.used_replacements))
}

fn compute_used_replacement_digests(
    surface: &GoScopeSurface,
    loaded_modules: &[String],
    loaded_package_paths: &[String],
    route_package_patterns: &[String],
    schema_package_patterns: &[String],
    project_root: &Path,
) -> Option<ReplacementWalkSummary> {
    if surface.external_replacements.is_empty() {
        return Some(ReplacementWalkSummary {
            resolved_closure: true,
            used_replacements: Vec::new(),
            visited_dirs: Vec::new(),
            unwalked_symlinks: Vec::new(),
            any_replacement_has_cgo: false,
            full_go_file_sha256: HashMap::new(),
            local_go_files: Vec::new(),
        });
    }
    // When the main module uses cgo/SWIG, C preambles can `#include` files from an otherwise
    // unimported local replacement directory; decline replacement narrowing and retain every
    // external replacement conservatively.
    let resolved_closure = !loaded_modules.is_empty() && !surface.main_has_cgo;
    let allow_test_header_narrowing = !surface.main_has_cgo;
    let mut out = Vec::new();
    let mut visited_dirs = Vec::new();
    let mut unwalked_symlinks = Vec::new();
    let mut any_replacement_has_cgo = false;
    let mut full_go_file_sha256 = HashMap::new();
    let mut local_go_files = Vec::new();
    for ext in &surface.external_replacements {
        let rep = &ext.rep;
        let declared_mod = parse_go_mod_module_path(&rep.dir.join("go.mod"));
        let needed = if resolved_closure && !ext.must_hash_conservatively {
            // Check overlap against BOTH `loaded_modules` AND `loaded_package_paths` so a local
            // replacement targeting a standard-library import path (e.g. `replace fmt => ../ext`,
            // where stdlib `fmt` has no module identity) is still tracked conservatively.
            let overlaps_loaded = |candidate: &str| {
                loaded_modules
                    .iter()
                    .chain(loaded_package_paths.iter())
                    .any(|loaded| module_paths_overlap(candidate, loaded))
            };
            let overlaps_patterns = |candidate: &str| {
                route_package_patterns
                    .iter()
                    .chain(schema_package_patterns.iter())
                    .any(|pattern| pattern_may_match_module(pattern, candidate))
            };
            overlaps_loaded(&rep.module_path)
                || overlaps_patterns(&rep.module_path)
                || declared_mod
                    .as_deref()
                    .is_none_or(|m| overlaps_loaded(m) || overlaps_patterns(m))
        } else {
            true
        };
        if !needed {
            continue;
        }
        let walk = go_gin_cache_scope_walk(&rep.dir)?;
        let scope_hash = hash_go_scope_walk(
            &walk,
            &rep.dir,
            project_root,
            &surface.canon_project_root,
            allow_test_header_narrowing,
            true,
        )?;
        any_replacement_has_cgo |= scope_hash.has_cgo;
        full_go_file_sha256.extend(scope_hash.full_go_file_sha256);
        local_go_files.extend(scope_hash.local_go_files);
        visited_dirs.extend(walk.visited_dirs);
        if !walk.unwalked_symlink_dirs.is_empty() {
            unwalked_symlinks.extend(
                walk.unwalked_symlink_dirs
                    .into_iter()
                    .map(|(link_path, _, _)| link_path),
            );
        }
        out.push(RecordedReplacementDigest {
            module_path: rep.module_path.clone(),
            dir: project_relative_key_path(project_root, &rep.dir),
            digest: scope_hash.digest,
        });
    }
    Some(ReplacementWalkSummary {
        resolved_closure,
        used_replacements: out,
        visited_dirs,
        unwalked_symlinks,
        any_replacement_has_cgo,
        full_go_file_sha256,
        local_go_files,
    })
}

fn verify_replacement_digests(
    entry: &GoGinSourceCacheEntry,
    surface: &GoScopeSurface,
    project_root: &Path,
) -> bool {
    if surface.main_has_cgo {
        return false;
    }
    let mut by_key: HashMap<(&str, String), &Path> =
        HashMap::with_capacity(surface.external_replacements.len());
    for ext in &surface.external_replacements {
        by_key.insert(
            (
                ext.rep.module_path.as_str(),
                project_relative_key_path(project_root, &ext.rep.dir),
            ),
            ext.rep.dir.as_path(),
        );
    }
    let recorded_keys: BTreeSet<(&str, &str)> = entry
        .used_replacements
        .iter()
        .map(|r| (r.module_path.as_str(), r.dir.as_str()))
        .collect();
    if entry.resolved_closure && !surface.main_has_cgo {
        // Any external replacement marked conservative (symlinked or under a skipped directory)
        // must also be recorded and verified.
        for ext in &surface.external_replacements {
            if ext.must_hash_conservatively {
                let rel_dir = project_relative_key_path(project_root, &ext.rep.dir);
                if !recorded_keys.contains(&(ext.rep.module_path.as_str(), rel_dir.as_str())) {
                    return false;
                }
            }
        }
    } else {
        // Incomplete loads or cgo-enabled main modules decline narrowed caching: every external
        // replacement must be recorded and verified.
        if by_key
            .keys()
            .any(|(module_path, dir)| !recorded_keys.contains(&(*module_path, dir.as_str())))
        {
            return false;
        }
    }
    let allow_test_header_narrowing = !surface.main_has_cgo;
    for recorded in &entry.used_replacements {
        let Some(&dir) = by_key.get(&(recorded.module_path.as_str(), recorded.dir.clone())) else {
            return false;
        };
        let Some(current) = hash_go_scope_dir_with(
            dir,
            project_root,
            &surface.canon_project_root,
            allow_test_header_narrowing,
        ) else {
            return false;
        };
        if current.has_cgo || current.digest != recorded.digest {
            return false;
        }
    }
    true
}

/// Join a relative path's native components with `'/'`.
///
/// On Windows, `Path::components()` splits on `'\\'` so portable trees produce the same
/// forward-slash keys as Unix. On Unix, `'\\'` is preserved verbatim inside each
/// `Component::Normal` segment so `a/sub` (`"a/sub"`) and literal `a\sub` (`"a\\sub"`) never
/// collide.
fn relative_path_key(rel: &Path) -> String {
    let mut parts: Vec<std::borrow::Cow<'_, str>> = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => parts.push(seg.to_string_lossy()),
            other => parts.push(other.as_os_str().to_string_lossy()),
        }
    }
    parts.join("/")
}

fn project_relative_key_path(project_root: &Path, path: &Path) -> String {
    if let Ok(rel) = path.strip_prefix(project_root) {
        return relative_path_key(rel);
    }
    #[cfg(windows)]
    {
        path.to_string_lossy().replace('\\', "/")
    }
    #[cfg(not(windows))]
    {
        path.to_string_lossy().into_owned()
    }
}

enum CacheDecodeOutcome {
    Hit(Box<ApiGraph>),
    /// Entry matched `key` and schema version, but a referenced local replacement changed on disk.
    ReplacementMismatch,
    /// Entry was corrupt, wrong version, or belonged to another key — safe to discard.
    Invalid,
}

fn is_portable_provenance_file(file: &str) -> bool {
    file.is_empty() || crate::graph::is_module_relative(file)
}

/// Whether `graph` carries only checkout-independent provenance and diagnostics, making it safe to
/// publish to or restore from the cross-checkout `Store`.
///
/// Graphs with absolute provenance spans (for example when `inputs(["sub"])` loads a sibling
/// package `example.org/p/other` or a local `replace` schema whose file path is outside `input`) or
/// loader diagnostics (whose messages can embed absolute checkout paths) remain cached in the
/// project-local `.gnr8/cache` but are never shared across checkouts via `Store`.
fn graph_is_store_portable(
    graph: &ApiGraph,
    project_root: &Path,
    canon_project_root: Option<&Path>,
    local_binding: Option<&LocalProvenanceBinding>,
) -> bool {
    let portable_ref = |r: &crate::graph::SchemaRef| {
        r.provenance
            .as_ref()
            .is_none_or(|span| is_portable_provenance_file(&span.file))
    };
    for op in &graph.operations {
        if !is_portable_provenance_file(&op.provenance.file)
            || op
                .params
                .iter()
                .any(|p| !is_portable_provenance_file(&p.provenance.file))
            || op.request_body.as_ref().is_some_and(|r| !portable_ref(r))
            || op
                .request_body_variants
                .iter()
                .any(|v| !portable_ref(&v.body))
            || op
                .responses
                .iter()
                .any(|r| r.body.as_ref().is_some_and(|sr| !portable_ref(sr)))
        {
            return false;
        }
    }
    if graph
        .schemas
        .iter()
        .any(|s| !is_portable_provenance_file(&s.provenance.file))
    {
        return false;
    }
    let root_str = project_root.to_string_lossy();
    let canon_str = canon_project_root.map(|p| p.to_string_lossy());
    for diag in &graph.diagnostics {
        if diag.code.starts_with("source.load.")
            || !is_portable_provenance_file(&diag.file)
            || !is_portable_provenance_file(&diag.span.file)
        {
            return false;
        }
        if (!root_str.is_empty() && diag.message.contains(root_str.as_ref()))
            || canon_str
                .as_deref()
                .is_some_and(|c| !c.is_empty() && diag.message.contains(c))
            || local_binding.is_some_and(|b| {
                (!b.goroot.is_empty() && diag.message.contains(&b.goroot))
                    || b.canon_goroot
                        .as_deref()
                        .is_some_and(|g| !g.is_empty() && diag.message.contains(g))
                    || (!b.gomodcache.is_empty() && diag.message.contains(&b.gomodcache))
                    || b.canon_gomodcache
                        .as_deref()
                        .is_some_and(|m| !m.is_empty() && diag.message.contains(m))
            })
        {
            return false;
        }
    }
    true
}

fn go_gin_cache_file_name(key: &str) -> String {
    format!("{key}.json")
}

/// Read the stored analysis for `key`, discarding any entry that cannot prove it belongs to it.
///
/// A cache may only make a run faster. An entry whose recorded schema version or key does not match
/// this run is untrusted input — it is deleted and the analysis is recomputed, never reported.
///
/// The project's own cache is read first and the machine's store second. That is one memo in two
/// places, not two ways to derive a graph: both are read under the SAME key, both are checked by the
/// SAME rule, and a hit in either is the answer this key already had. A store hit is written into the
/// project's cache on the way through, so the checkout ends the run in exactly the state a local
/// recompute would have left it in.
fn load_go_gin_cache(
    cx: &Cx,
    key: &str,
    store: Option<&Store>,
    surface: Option<&GoScopeSurface>,
    local_binding: Option<&LocalProvenanceBinding>,
) -> Option<ApiGraph> {
    let file_name = go_gin_cache_file_name(key);
    if let Some(bytes) = crate::store::read_bounded_under(
        &cx.project_root,
        &GO_GIN_LOCAL_CACHE_SEGMENTS,
        &file_name,
        MAX_GO_GIN_SOURCE_CACHE_BYTES,
    ) {
        match decode_go_gin_cache(&bytes, key, surface, &cx.project_root, local_binding, false) {
            CacheDecodeOutcome::Hit(graph) => return Some(*graph),
            CacheDecodeOutcome::ReplacementMismatch => {}
            CacheDecodeOutcome::Invalid => {
                crate::store::remove_file_under(
                    &cx.project_root,
                    &GO_GIN_LOCAL_CACHE_SEGMENTS,
                    &file_name,
                );
            }
        }
    }
    let store = store?;
    let bytes = store.read_bounded(Namespace::GoGinSource, key, MAX_GO_GIN_SOURCE_CACHE_BYTES)?;
    match decode_go_gin_cache(&bytes, key, surface, &cx.project_root, local_binding, true) {
        CacheDecodeOutcome::Hit(graph) => {
            write_go_gin_cache_file(cx, key, &bytes);
            Some(*graph)
        }
        CacheDecodeOutcome::ReplacementMismatch => None,
        CacheDecodeOutcome::Invalid => {
            store.discard(Namespace::GoGinSource, key);
            None
        }
    }
}

/// The graph an entry holds, if the entry proves it answers `key` under a schema this gnr8 reads,
/// respects local checkout/toolchain binding for non-portable provenance, and every local
/// replacement module it depends on still matches on disk.
fn decode_go_gin_cache(
    bytes: &[u8],
    key: &str,
    surface: Option<&GoScopeSurface>,
    project_root: &Path,
    local_binding: Option<&LocalProvenanceBinding>,
    require_portable: bool,
) -> CacheDecodeOutcome {
    let Ok(entry) = serde_json::from_slice::<GoGinSourceCacheEntry>(bytes) else {
        return CacheDecodeOutcome::Invalid;
    };
    if entry.version != GO_GIN_SOURCE_CACHE_VERSION || entry.key != key {
        return CacheDecodeOutcome::Invalid;
    }
    let canon_root_owned = if surface.is_some() {
        None
    } else {
        std::fs::canonicalize(project_root).ok()
    };
    let canon_root = surface
        .map(|s| s.canon_project_root.as_path())
        .or(canon_root_owned.as_deref());
    let portable = graph_is_store_portable(&entry.graph, project_root, canon_root, local_binding);
    if require_portable {
        if entry.local_binding.is_some() || !portable {
            return CacheDecodeOutcome::ReplacementMismatch;
        }
    } else if let Some(recorded_binding) = entry.local_binding.as_ref() {
        if local_binding != Some(recorded_binding) {
            return CacheDecodeOutcome::ReplacementMismatch;
        }
    } else if !portable {
        return CacheDecodeOutcome::ReplacementMismatch;
    }
    if let Some(surface) = surface {
        if !verify_replacement_digests(&entry, surface, project_root) {
            return CacheDecodeOutcome::ReplacementMismatch;
        }
    } else if !entry.used_replacements.is_empty() {
        return CacheDecodeOutcome::ReplacementMismatch;
    }
    if !verify_external_root_deps(&entry.external_root_deps, local_binding) {
        return CacheDecodeOutcome::ReplacementMismatch;
    }
    CacheDecodeOutcome::Hit(Box::new(entry.graph))
}

/// Minimal FIPS 180-4 SHA-256 incremental hasher used to match Go's `crypto/sha256` output
/// byte-for-byte across the `goextract` external-dependency bracket without adding a dependency.
struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha256 {
    const H0: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];

    const fn new() -> Self {
        Self {
            state: Self::H0,
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    #[allow(clippy::many_single_char_names)]
    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, chunk) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for (&k, &word) in Self::K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(k)
                .wrapping_add(word);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        let next = [a, b, c, d, e, f, g, h];
        for (dst, add) in self.state.iter_mut().zip(next) {
            *dst = dst.wrapping_add(add);
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let need = 64 - self.buf_len;
            let take = data.len().min(need);
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        let mut chunks = data.chunks_exact(64);
        for chunk in chunks.by_ref() {
            let mut block = [0u8; 64];
            block.copy_from_slice(chunk);
            self.compress(&block);
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            self.buf[..rem.len()].copy_from_slice(rem);
            self.buf_len = rem.len();
        }
    }

    fn finalize_hex(mut self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let bit_len = self.total_len.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..].fill(0);
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        self.compress(&block);

        let mut out = String::with_capacity(64);
        for word in self.state {
            for byte in word.to_be_bytes() {
                out.push(HEX[(byte >> 4) as usize] as char);
                out.push(HEX[(byte & 0x0f) as usize] as char);
            }
        }
        out
    }
}

fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize_hex()
}

fn valid_rel_segments_str(rel: &str) -> Option<Vec<&str>> {
    if rel.is_empty() || rel.starts_with('/') || rel.contains('\\') {
        return None;
    }
    let parts: Vec<&str> = rel.split('/').collect();
    if parts
        .iter()
        .any(|p| p.is_empty() || *p == "." || *p == "..")
    {
        return None;
    }
    Some(parts)
}

fn path_shadow_code(path: &Path) -> Option<u8> {
    let lmeta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Some(b'0'),
        Err(_) => return None,
    };
    if lmeta.file_type().is_symlink() {
        match std::fs::metadata(path) {
            Ok(meta) if meta.is_dir() => Some(b'4'),
            Ok(meta) if meta.is_file() => Some(b'5'),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(b'3'),
            _ => None,
        }
    } else if lmeta.is_dir() {
        Some(b'1')
    } else if lmeta.is_file() {
        Some(b'2')
    } else {
        None
    }
}

fn shadow_dir_go_input_entries(dir: &Path) -> Option<Vec<(String, String)>> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries {
        let entry = entry.ok()?;
        let os_name = entry.file_name();
        let Some(name) = os_name.to_str() else {
            if is_go_module_input(&os_name.to_string_lossy()) {
                return None;
            }
            continue;
        };
        if !is_go_module_input(name) {
            continue;
        }
        let path = entry.path();
        let lmeta = std::fs::symlink_metadata(&path).ok()?;
        if lmeta.is_dir() {
            continue;
        }
        if lmeta.file_type().is_symlink() {
            match std::fs::metadata(&path) {
                Ok(meta) if meta.is_dir() => continue,
                Ok(meta) if meta.is_file() => {}
                _ => return None,
            }
        } else if !lmeta.is_file() {
            return None;
        }
        files.push((name.to_string(), path));
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = Vec::with_capacity(files.len());
    for (name, path) in files {
        let NonblockingFileRead::Bytes(bytes) = read_regular_file_nonblocking(&path) else {
            return None;
        };
        out.push((name, sha256_hex(&bytes)));
    }
    Some(out)
}

fn hash_external_root_dirs_into(
    hasher: &mut Sha256,
    tag: &[u8],
    root: &Path,
    rel_dirs: &[String],
) -> Option<()> {
    hasher.update(tag);
    if rel_dirs.is_empty() {
        return Some(());
    }
    if root.as_os_str().is_empty() {
        return None;
    }
    let mut normalized = Vec::with_capacity(rel_dirs.len());
    for rel in rel_dirs {
        let segs = valid_rel_segments_str(rel)?;
        normalized.push((rel.as_str(), segs));
    }
    let per_dir_chunks = crate::parallel::map_ordered(&normalized, |(rel, segs)| {
        let mut dir = root.to_path_buf();
        for seg in segs {
            dir.push(seg);
        }
        let entries = std::fs::read_dir(&dir).map_err(|_| CoreError::Config {
            message: format!("unreadable Go dependency directory '{}'", dir.display()),
        })?;
        let mut files: Vec<(String, PathBuf)> = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|_| CoreError::Config {
                message: format!("unreadable entry under '{}'", dir.display()),
            })?;
            let os_name = entry.file_name();
            let Some(name) = os_name.to_str() else {
                if is_go_module_input(&os_name.to_string_lossy()) {
                    return Err(CoreError::Config {
                        message: format!("non-UTF-8 Go dependency input under '{}'", dir.display()),
                    });
                }
                continue;
            };
            if !is_go_module_input(name) {
                continue;
            }
            let path = entry.path();
            let lmeta = std::fs::symlink_metadata(&path).map_err(|_| CoreError::Config {
                message: format!("unreadable Go dependency metadata '{}'", path.display()),
            })?;
            if lmeta.is_dir() {
                continue;
            }
            if lmeta.file_type().is_symlink() {
                match std::fs::metadata(&path) {
                    Ok(meta) if meta.is_dir() => continue,
                    Ok(meta) if meta.is_file() => {}
                    _ => {
                        return Err(CoreError::Config {
                            message: format!(
                                "non-regular Go dependency input '{}'",
                                path.display()
                            ),
                        });
                    }
                }
            } else if !lmeta.is_file() {
                return Err(CoreError::Config {
                    message: format!("non-regular Go dependency input '{}'", path.display()),
                });
            }
            files.push((name.to_string(), path));
        }
        files.sort_by(|a, b| a.0.cmp(&b.0));
        let mut buf = Vec::new();
        buf.extend_from_slice(b"dir\0");
        buf.extend_from_slice(rel.as_bytes());
        buf.push(0);
        for (name, path) in files {
            let NonblockingFileRead::Bytes(bytes) = read_regular_file_nonblocking(&path) else {
                return Err(CoreError::Config {
                    message: format!("unreadable Go dependency input '{}'", path.display()),
                });
            };
            buf.extend_from_slice(name.as_bytes());
            buf.push(0);
            buf.extend_from_slice(sha256_hex(&bytes).as_bytes());
            buf.push(b'\n');
        }
        Ok(buf)
    })
    .ok()?;
    for chunk in per_dir_chunks {
        hasher.update(&chunk);
    }
    Some(())
}

enum GoModCacheMetaFileState {
    Absent,
    Regular(String),
}

fn inspect_gomodcache_meta_file(path: &Path) -> Option<GoModCacheMetaFileState> {
    match std::fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Some(GoModCacheMetaFileState::Absent);
        }
        Ok(lmeta) if lmeta.file_type().is_symlink() || lmeta.is_file() => {}
        Err(_) | Ok(_) => return None,
    }
    match read_regular_file_nonblocking(path) {
        NonblockingFileRead::Bytes(bytes) => {
            Some(GoModCacheMetaFileState::Regular(sha256_hex(&bytes)))
        }
        NonblockingFileRead::NotFound
        | NonblockingFileRead::UnreadableRegular
        | NonblockingFileRead::SpecialOrDirectory => None,
    }
}

fn hash_gomodcache_meta_into(
    hasher: &mut Sha256,
    gomodcache: &Path,
    meta_rel_paths: &[String],
) -> Option<()> {
    hasher.update(b"gomodcache-meta\0");
    if meta_rel_paths.is_empty() {
        return Some(());
    }
    if gomodcache.as_os_str().is_empty() {
        return None;
    }
    for base in meta_rel_paths {
        let segs = valid_rel_segments_str(base)?;
        let mut full_base = gomodcache.to_path_buf();
        for seg in segs {
            full_base.push(seg);
        }
        if let Some(parent) = full_base.parent() {
            match std::fs::metadata(parent) {
                Ok(meta) if meta.is_dir() => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                _ => return None,
            }
        }
        let with_suffix = |suffix: &str| {
            let mut os = full_base.clone().into_os_string();
            os.push(suffix);
            PathBuf::from(os)
        };
        let partial_path = with_suffix(".partial");
        match std::fs::symlink_metadata(&partial_path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            _ => return None,
        }
        let mod_state = inspect_gomodcache_meta_file(&with_suffix(".mod"))?;
        let zip_state = inspect_gomodcache_meta_file(&with_suffix(".ziphash"))?;
        let mod_str = match &mod_state {
            GoModCacheMetaFileState::Absent => "absent",
            GoModCacheMetaFileState::Regular(hex) => hex.as_str(),
        };
        let zip_str = match &zip_state {
            GoModCacheMetaFileState::Absent => "absent",
            GoModCacheMetaFileState::Regular(hex) => hex.as_str(),
        };
        hasher.update(b"meta\0");
        hasher.update(base.as_bytes());
        hasher.update(b"\0mod:");
        hasher.update(mod_str.as_bytes());
        hasher.update(b"\0ziphash:");
        hasher.update(zip_str.as_bytes());
        hasher.update(b"\n");
    }
    Some(())
}

fn hash_goroot_shadows_into(
    hasher: &mut Sha256,
    goroot: &Path,
    goroot_rel_dirs: &[String],
    shadow_paths: &[String],
) -> Option<()> {
    hasher.update(b"goroot-shadow\0");
    if shadow_paths.is_empty() {
        return Some(());
    }
    if goroot.as_os_str().is_empty() {
        return None;
    }
    let goroot_dir_set: std::collections::HashSet<&str> =
        goroot_rel_dirs.iter().map(String::as_str).collect();
    for pkg_path in shadow_paths {
        let Some(segs) = valid_rel_segments_str(pkg_path) else {
            continue;
        };
        let mut src_path = goroot.join("src");
        let mut vendor_path = goroot.join("src").join("vendor");
        for seg in segs {
            src_path.push(seg);
            vendor_path.push(seg);
        }
        let src_code = path_shadow_code(&src_path)?;
        let vendor_code = path_shadow_code(&vendor_path)?;
        hasher.update(b"shadow\0");
        hasher.update(pkg_path.as_bytes());
        hasher.update(&[0, src_code, vendor_code, b'\n']);
        if matches!(src_code, b'1' | b'4')
            && !goroot_dir_set.contains(format!("src/{pkg_path}").as_str())
        {
            let items = shadow_dir_go_input_entries(&src_path)?;
            hasher.update(b"shadow-src\0");
            for (name, sum) in items {
                hasher.update(name.as_bytes());
                hasher.update(b"\0");
                hasher.update(sum.as_bytes());
                hasher.update(b"\0");
            }
            hasher.update(b"\n");
        }
        if matches!(vendor_code, b'1' | b'4')
            && !goroot_dir_set.contains(format!("src/vendor/{pkg_path}").as_str())
        {
            let items = shadow_dir_go_input_entries(&vendor_path)?;
            hasher.update(b"shadow-vendor\0");
            for (name, sum) in items {
                hasher.update(name.as_bytes());
                hasher.update(b"\0");
                hasher.update(sum.as_bytes());
                hasher.update(b"\0");
            }
            hasher.update(b"\n");
        }
    }
    Some(())
}

fn hash_gomodcache_shadows_into(
    hasher: &mut Sha256,
    gomodcache: &Path,
    gomodcache_rel_dirs: &[String],
    shadow_rel_paths: &[String],
) -> Option<()> {
    hasher.update(b"gomodcache-shadow\0");
    if shadow_rel_paths.is_empty() {
        return Some(());
    }
    if gomodcache.as_os_str().is_empty() {
        return None;
    }
    let mod_dir_set: std::collections::HashSet<&str> =
        gomodcache_rel_dirs.iter().map(String::as_str).collect();
    for rel in shadow_rel_paths {
        let segs = valid_rel_segments_str(rel)?;
        let mut cand_path = gomodcache.to_path_buf();
        for seg in segs {
            cand_path.push(seg);
        }
        let code = path_shadow_code(&cand_path)?;
        hasher.update(b"modshadow\0");
        hasher.update(rel.as_bytes());
        hasher.update(&[0, code, b'\n']);
        if matches!(code, b'1' | b'4') && !mod_dir_set.contains(rel.as_str()) {
            let items = shadow_dir_go_input_entries(&cand_path)?;
            hasher.update(b"modshadow-files\0");
            for (name, sum) in items {
                hasher.update(name.as_bytes());
                hasher.update(b"\0");
                hasher.update(sum.as_bytes());
                hasher.update(b"\0");
            }
            hasher.update(b"\n");
        }
    }
    Some(())
}

/// Compute the canonical SHA-256 external-dependency digest matching `goextract`'s
/// `computeExternalDepsDigest` byte-for-byte.
#[allow(clippy::too_many_arguments)]
fn compute_external_root_deps_digest(
    goroot: &str,
    goroot_rel_dirs: &[String],
    gomodcache: &str,
    gomodcache_rel_dirs: &[String],
    gomodcache_meta_rel_paths: &[String],
    goroot_shadow_paths: &[String],
    gomodcache_shadow_rel_paths: &[String],
) -> Option<ExternalRootDepsDigest> {
    let mut hasher = Sha256::new();
    hasher.update(b"gnr8-go-ext-deps-v6\0");
    hash_external_root_dirs_into(
        &mut hasher,
        b"goroot-dirs\0",
        Path::new(goroot),
        goroot_rel_dirs,
    )?;
    hash_external_root_dirs_into(
        &mut hasher,
        b"gomodcache-dirs\0",
        Path::new(gomodcache),
        gomodcache_rel_dirs,
    )?;
    hash_gomodcache_meta_into(
        &mut hasher,
        Path::new(gomodcache),
        gomodcache_meta_rel_paths,
    )?;
    hash_goroot_shadows_into(
        &mut hasher,
        Path::new(goroot),
        goroot_rel_dirs,
        goroot_shadow_paths,
    )?;
    hash_gomodcache_shadows_into(
        &mut hasher,
        Path::new(gomodcache),
        gomodcache_rel_dirs,
        gomodcache_shadow_rel_paths,
    )?;
    Some(ExternalRootDepsDigest {
        goroot_rel_dirs: goroot_rel_dirs.to_vec(),
        gomodcache_rel_dirs: gomodcache_rel_dirs.to_vec(),
        gomodcache_meta_rel_paths: gomodcache_meta_rel_paths.to_vec(),
        goroot_shadow_paths: goroot_shadow_paths.to_vec(),
        gomodcache_shadow_rel_paths: gomodcache_shadow_rel_paths.to_vec(),
        digest: hasher.finalize_hex(),
    })
}

fn verify_external_root_deps(
    recorded: &ExternalRootDepsDigest,
    local_binding: Option<&LocalProvenanceBinding>,
) -> bool {
    if recorded.goroot_rel_dirs.is_empty()
        && recorded.gomodcache_rel_dirs.is_empty()
        && recorded.gomodcache_meta_rel_paths.is_empty()
        && recorded.goroot_shadow_paths.is_empty()
        && recorded.gomodcache_shadow_rel_paths.is_empty()
    {
        return recorded.digest == ExternalRootDepsDigest::empty().digest;
    }
    let Some(binding) = local_binding else {
        return false;
    };
    compute_external_root_deps_digest(
        &binding.goroot,
        &recorded.goroot_rel_dirs,
        &binding.gomodcache,
        &recorded.gomodcache_rel_dirs,
        &recorded.gomodcache_meta_rel_paths,
        &recorded.goroot_shadow_paths,
        &recorded.gomodcache_shadow_rel_paths,
    )
    .is_some_and(|computed| computed.digest == recorded.digest)
}

#[cfg(test)]
fn save_go_gin_cache(cx: &Cx, key: &str, store: Option<&Store>, graph: &ApiGraph) {
    let empty_deps = ExternalRootDepsDigest::empty();
    save_go_gin_cache_with_replacements(cx, key, store, true, &[], &empty_deps, None, false, graph);
}

#[allow(clippy::too_many_arguments)]
fn save_go_gin_cache_with_replacements(
    cx: &Cx,
    key: &str,
    store: Option<&Store>,
    resolved_closure: bool,
    used_replacements: &[RecordedReplacementDigest],
    external_root_deps: &ExternalRootDepsDigest,
    local_binding: Option<&LocalProvenanceBinding>,
    force_local_binding: bool,
    graph: &ApiGraph,
) {
    let canon_project_root = std::fs::canonicalize(&cx.project_root).ok();
    let portable = !force_local_binding
        && graph_is_store_portable(
            graph,
            &cx.project_root,
            canon_project_root.as_deref(),
            local_binding,
        );
    let recorded_binding = if portable {
        None
    } else {
        let Some(binding) = local_binding else {
            return;
        };
        Some(binding)
    };
    let record = GoGinSourceCacheRecord {
        version: GO_GIN_SOURCE_CACHE_VERSION,
        key,
        resolved_closure,
        used_replacements,
        external_root_deps,
        local_binding: recorded_binding,
        graph,
    };
    let Ok(bytes) = serde_json::to_vec(&record) else {
        return;
    };
    if !u64::try_from(bytes.len()).is_ok_and(|len| len <= MAX_GO_GIN_SOURCE_CACHE_BYTES) {
        return;
    }
    write_go_gin_cache_file(cx, key, &bytes);
    if portable {
        if let Some(store) = store {
            store.publish(Namespace::GoGinSource, key, &bytes);
        }
    }
}

/// Write one project-local cache entry atomically without following symlinks in any directory
/// segment or temporary file.
fn write_go_gin_cache_file(cx: &Cx, key: &str, bytes: &[u8]) {
    let file_name = go_gin_cache_file_name(key);
    let _ = crate::store::write_atomically_under(
        &cx.project_root,
        &GO_GIN_LOCAL_CACHE_SEGMENTS,
        &file_name,
        bytes,
    );
}

#[cfg(test)]
fn go_gin_cache_path(cx: &Cx, key: &str) -> std::path::PathBuf {
    cache_dir(cx)
        .join("sources")
        .join("go-gin")
        .join(go_gin_cache_file_name(key))
}

/// The project's gnr8 cache directory: where a run keeps everything it may recompute but need not.
#[cfg(test)]
fn cache_dir(cx: &Cx) -> std::path::PathBuf {
    cx.project_root
        .join(crate::lifecycle::WORKSPACE_DIR)
        .join("cache")
}

impl SourceExec for OpenApi {
    fn load(&self, cx: &Cx, _store: Option<&Store>) -> Result<ApiGraph, CoreError> {
        if self.input.is_empty() {
            return Err(CoreError::Config {
                message: "OpenApi source has no input — call .input(\"openapi.yaml\")".to_string(),
            });
        }
        crate::sdk::openapi_source::load_openapi(&cx.project_root, &self.input)
    }
}

impl SourceExec for FastApi {
    fn load(&self, cx: &Cx, _store: Option<&Store>) -> Result<ApiGraph, CoreError> {
        // Exactly one input dir for now: reject zero or many with a clear typed error rather than
        // silently analyzing the first (mirrors GoGin).
        let input = match self.inputs.as_slice() {
            [single] => single,
            [] => {
                return Err(CoreError::Config {
                    message:
                        "FastApi source has no inputs — call .inputs([\".\"]) with one source dir"
                            .to_string(),
                });
            }
            many => {
                return Err(CoreError::Config {
                    message: format!(
                        "FastApi source lists {} inputs, but multi-input analysis is not yet \
                         supported — configure exactly one source dir",
                        many.len()
                    ),
                });
            }
        };
        // Resolve against the project root so a relative input analyzes the PROJECT, not the process
        // cwd. The SAME build_graph the Go source calls — language dispatch is by target detection.
        let resolved = cx.project_root.join(input);
        crate::analyze::build_graph_for_lang(
            &resolved.to_string_lossy(),
            crate::analyze::Lang::Python,
        )
    }
}

impl SourceExec for Flask {
    fn load(&self, cx: &Cx, _store: Option<&Store>) -> Result<ApiGraph, CoreError> {
        let input = match self.inputs.as_slice() {
            [single] => single,
            [] => {
                return Err(CoreError::Config {
                    message:
                        "Flask source has no inputs — call .inputs([\".\"]) with one source dir"
                            .to_string(),
                });
            }
            many => {
                return Err(CoreError::Config {
                    message: format!(
                        "Flask source lists {} inputs, but multi-input analysis is not yet \
                         supported — configure exactly one source dir",
                        many.len()
                    ),
                });
            }
        };
        let resolved = cx.project_root.join(input);
        crate::analyze::build_graph_for_lang(
            &resolved.to_string_lossy(),
            crate::analyze::Lang::Python,
        )
    }
}

impl SourceExec for NestJs {
    fn load(&self, cx: &Cx, _store: Option<&Store>) -> Result<ApiGraph, CoreError> {
        let input = match self.inputs.as_slice() {
            [single] => single,
            [] => {
                return Err(CoreError::Config {
                    message:
                        "NestJs source has no inputs — call .inputs([\".\"]) with one source dir"
                            .to_string(),
                });
            }
            many => {
                return Err(CoreError::Config {
                    message: format!(
                        "NestJs source lists {} inputs, but multi-input analysis is not yet \
                         supported — configure exactly one source dir",
                        many.len()
                    ),
                });
            }
        };
        let resolved = cx.project_root.join(input);
        crate::analyze::build_graph_for_lang(
            &resolved.to_string_lossy(),
            crate::analyze::Lang::TypeScript,
        )
    }
}

// ---------------------------------------------------------------------------------------------------
// Transforms
// ---------------------------------------------------------------------------------------------------

impl TransformExec for SetBasePath {
    fn apply(&self, ir: &mut ApiGraph, _cx: &Cx) -> Result<(), CoreError> {
        validate_base_path(&self.base_path)?;
        ir.base_path.clone_from(&self.base_path);
        Ok(())
    }
}

fn validate_base_path(base_path: &str) -> Result<(), CoreError> {
    if base_path.is_empty() || base_path == "/" {
        return Ok(());
    }
    if !base_path.starts_with('/') {
        return Err(CoreError::Config {
            message: format!("base path {base_path:?} must be empty, '/', or start with '/'"),
        });
    }
    if base_path.chars().any(|ch| matches!(ch, '?' | '#' | '\\'))
        || base_path.split('/').any(|part| part == "..")
    {
        return Err(CoreError::Config {
            message: format!(
                "base path {base_path:?} must be a clean path prefix without query, fragment, backslash, or '..'"
            ),
        });
    }
    Ok(())
}

impl TransformExec for SetTitle {
    fn apply(&self, ir: &mut ApiGraph, _cx: &Cx) -> Result<(), CoreError> {
        ir.title.clone_from(&self.title);
        Ok(())
    }
}

impl TransformExec for OpenApiMetadata {
    fn apply(&self, ir: &mut ApiGraph, _cx: &Cx) -> Result<(), CoreError> {
        validate_optional_metadata_value("OpenAPI title", self.title.as_deref())?;
        validate_optional_metadata_value("OpenAPI version", self.policy.version.as_deref())?;
        validate_optional_metadata_value(
            "OpenAPI description",
            self.policy.description.as_deref(),
        )?;
        validate_optional_metadata_value(
            "OpenAPI terms of service",
            self.policy.terms_of_service.as_deref(),
        )?;
        if let Some(contact) = &self.policy.contact {
            validate_optional_metadata_value("OpenAPI contact name", contact.name.as_deref())?;
            validate_optional_metadata_value("OpenAPI contact URL", contact.url.as_deref())?;
            validate_optional_metadata_value("OpenAPI contact email", contact.email.as_deref())?;
        }
        if let Some(license) = &self.policy.license {
            validate_metadata_value("OpenAPI license name", &license.name)?;
            validate_optional_metadata_value("OpenAPI license URL", license.url.as_deref())?;
        }
        for server in &self.policy.servers {
            validate_metadata_value("OpenAPI server URL", &server.url)?;
            validate_optional_metadata_value(
                "OpenAPI server description",
                server.description.as_deref(),
            )?;
        }
        if let Some(title) = &self.title {
            ir.title.clone_from(title);
        }
        ir.openapi_metadata = self.policy.clone();
        Ok(())
    }
}

impl TransformExec for DiagnosticPolicy {
    fn apply(&self, ir: &mut ApiGraph, _cx: &Cx) -> Result<(), CoreError> {
        if self.denied_codes.iter().any(|code| code.trim().is_empty()) {
            return Err(CoreError::Config {
                message: "diagnostic policy codes must be non-empty".to_string(),
            });
        }
        // A diagnostic the graph as it stands publishes nothing for is not this policy's to deny.
        let decoded = crate::graph::direction::decoded_schemas(ir);
        let codes: BTreeSet<String> = ir
            .diagnostics
            .iter()
            .filter(|diagnostic| {
                crate::graph::direction::diagnostic_in_scope(diagnostic, &decoded)
                    && (self.denied_codes.contains(&diagnostic.code)
                        || self.denied_categories.contains(&diagnostic.category))
            })
            .map(|diagnostic| diagnostic.code.clone())
            .collect();
        if codes.is_empty() {
            Ok(())
        } else {
            Err(CoreError::DiagnosticsDenied {
                codes: codes.into_iter().collect(),
            })
        }
    }
}

impl TransformExec for RequireOperationDocs {
    fn apply(&self, ir: &mut ApiGraph, _cx: &Cx) -> Result<(), CoreError> {
        // Report EVERY undocumented operation, not just the first: a consumer adopting
        // the gate wants one list to work through, not one error per re-run.
        let undocumented: Vec<String> = ir
            .operations
            .iter()
            .filter(|op| {
                op.summary
                    .as_deref()
                    .is_none_or(|summary| summary.trim().is_empty())
            })
            .map(|op| {
                format!(
                    "  {} — {} {} (handler `{}`)",
                    op.id, op.method, op.path, op.handler
                )
            })
            .collect();
        if undocumented.is_empty() {
            return Ok(());
        }
        Err(CoreError::Config {
            message: format!(
                "{} operation(s) have no summary. Write a doc comment on each handler \
                 (its first sentence becomes the summary):\n{}",
                undocumented.len(),
                undocumented.join("\n")
            ),
        })
    }
}

impl TransformExec for SetOperationSuccessResponse {
    fn apply(&self, ir: &mut ApiGraph, _cx: &Cx) -> Result<(), CoreError> {
        if !(200..300).contains(&self.status) {
            return Err(CoreError::Config {
                message: format!(
                    "success response status {} is not a 2xx status",
                    self.status
                ),
            });
        }

        let schema_matches: Vec<_> = ir
            .schemas
            .iter()
            .filter(|schema| schema.id == self.schema || schema.name == self.schema)
            .map(|schema| schema.id.clone())
            .collect();
        let schema_id = match schema_matches.as_slice() {
            [single] => single.clone(),
            [] => {
                return Err(CoreError::Config {
                    message: format!(
                        "success response schema {:?} does not match any graph schema id or name",
                        self.schema
                    ),
                });
            }
            many => {
                return Err(CoreError::Config {
                    message: format!(
                        "success response schema {:?} matches {} schemas; use the full schema id",
                        self.schema,
                        many.len()
                    ),
                });
            }
        };

        let matches: Vec<usize> = ir
            .operations
            .iter()
            .enumerate()
            .filter_map(|(index, op)| {
                let is_match = match &self.matcher {
                    OperationMatcher::Id(id) => op.id == *id,
                    OperationMatcher::Route { method, path } => {
                        op.method == *method && op.path == *path
                    }
                };
                is_match.then_some(index)
            })
            .collect();
        let op_index = match matches.as_slice() {
            [single] => *single,
            [] => {
                return Err(CoreError::Config {
                    message: format!(
                        "success response override did not match any operation: {:?}",
                        self.matcher
                    ),
                });
            }
            many => {
                return Err(CoreError::Config {
                    message: format!(
                        "success response override matched {} operations: {:?}",
                        many.len(),
                        self.matcher
                    ),
                });
            }
        };

        let op = &mut ir.operations[op_index];
        op.responses
            .retain(|response| !(200..300).contains(&response.status));
        op.responses.push(Response {
            status: self.status,
            body: Some(SchemaRef {
                ref_id: schema_id,
                provenance: None,
            }),
            body_kind: "json".to_string(),
            content_type: None,
            content_types: vec!["application/json".to_string()],
            headers: Vec::new(),
        });
        op.responses.sort_by_key(|response| response.status);
        Ok(())
    }
}

impl TransformExec for SetSchemaFieldType {
    fn apply(&self, ir: &mut ApiGraph, _cx: &Cx) -> Result<(), CoreError> {
        let matches: Vec<usize> = ir
            .schemas
            .iter()
            .enumerate()
            .filter_map(|(index, schema)| {
                (schema.id == self.schema || schema.name == self.schema).then_some(index)
            })
            .collect();
        let schema_index = match matches.as_slice() {
            [single] => *single,
            [] => {
                return Err(CoreError::Config {
                    message: format!(
                        "field type override schema {:?} does not match any graph schema id or name",
                        self.schema
                    ),
                });
            }
            many => {
                return Err(CoreError::Config {
                    message: format!(
                        "field type override schema {:?} matches {} schemas; use the full schema id",
                        self.schema,
                        many.len()
                    ),
                });
            }
        };

        let schema = &mut ir.schemas[schema_index];
        let Type::Object(fields) = &mut schema.body else {
            return Err(CoreError::Config {
                message: format!(
                    "field type override schema {:?} is not an object schema",
                    self.schema
                ),
            });
        };

        let field = fields
            .iter_mut()
            .find(|field| field.json_name == self.field)
            .ok_or_else(|| CoreError::Config {
                message: format!(
                    "field type override did not find field {:?} on schema {:?}",
                    self.field, self.schema
                ),
            })?;
        field.schema = self.ty.clone();
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
enum IndexMatch {
    One(usize),
    Many(usize),
}

impl IndexMatch {
    fn insert(map: &mut HashMap<String, Self>, key: String, index: usize) {
        map.entry(key)
            .and_modify(|existing| {
                *existing = match *existing {
                    Self::One(_) => Self::Many(2),
                    Self::Many(count) => Self::Many(count + 1),
                };
            })
            .or_insert(Self::One(index));
    }

    fn insert_pair(map: &mut HashMap<(String, String), Self>, key: (String, String), index: usize) {
        map.entry(key)
            .and_modify(|existing| {
                *existing = match *existing {
                    Self::One(_) => Self::Many(2),
                    Self::Many(count) => Self::Many(count + 1),
                };
            })
            .or_insert(Self::One(index));
    }
}

/// Pre-indexed lookup tables for [`ApiOverrides::apply`].
///
/// `ApiOverrides` never adds, removes, or renames schemas or operations, so indexing them once
/// avoids O(overrides * schemas) and O(overrides * operations) scans while preserving exact
/// ambiguity detection and ID-vs-name precedence rules.
struct ApiOverrideIndex {
    schema_by_id: HashMap<String, usize>,
    schema_by_name: HashMap<String, IndexMatch>,
    schema_by_id_or_name: HashMap<String, IndexMatch>,
    op_by_id: HashMap<String, IndexMatch>,
    op_by_route: HashMap<(String, String), IndexMatch>,
}

impl ApiOverrideIndex {
    fn new(ir: &ApiGraph) -> Self {
        let mut schema_by_id = HashMap::with_capacity(ir.schemas.len());
        let mut schema_by_name = HashMap::with_capacity(ir.schemas.len());
        let mut schema_by_id_or_name = HashMap::with_capacity(ir.schemas.len() * 2);
        for (index, schema) in ir.schemas.iter().enumerate() {
            schema_by_id.entry(schema.id.clone()).or_insert(index);
            IndexMatch::insert(&mut schema_by_name, schema.name.clone(), index);
            IndexMatch::insert(&mut schema_by_id_or_name, schema.id.clone(), index);
            if schema.name != schema.id {
                IndexMatch::insert(&mut schema_by_id_or_name, schema.name.clone(), index);
            }
        }
        let mut op_by_id = HashMap::with_capacity(ir.operations.len());
        let mut op_by_route = HashMap::with_capacity(ir.operations.len());
        for (index, op) in ir.operations.iter().enumerate() {
            IndexMatch::insert(&mut op_by_id, op.id.clone(), index);
            IndexMatch::insert_pair(
                &mut op_by_route,
                (op.method.clone(), op.path.clone()),
                index,
            );
        }
        Self {
            schema_by_id,
            schema_by_name,
            schema_by_id_or_name,
            op_by_id,
            op_by_route,
        }
    }

    fn override_target_schema(&self, schema_match: &str, label: &str) -> Result<usize, CoreError> {
        match self.schema_by_id_or_name.get(schema_match) {
            Some(IndexMatch::One(single)) => Ok(*single),
            None => Err(CoreError::Config {
                message: format!(
                    "{label} schema {schema_match:?} does not match any graph schema id or name"
                ),
            }),
            Some(IndexMatch::Many(count)) => Err(CoreError::Config {
                message: format!(
                    "{label} schema {schema_match:?} matches {count} schemas; use the full schema id"
                ),
            }),
        }
    }

    fn resolve_schema_ref(
        &self,
        ir: &ApiGraph,
        schema: &str,
        label: &str,
    ) -> Result<String, CoreError> {
        if let Some(&index) = self.schema_by_id.get(schema) {
            return Ok(ir.schemas[index].id.clone());
        }
        match self.schema_by_name.get(schema) {
            Some(IndexMatch::One(single)) => Ok(ir.schemas[*single].id.clone()),
            None => Err(CoreError::Config {
                message: format!("{label} '{schema}' did not match any schema"),
            }),
            Some(IndexMatch::Many(count)) => Err(CoreError::Config {
                message: format!(
                    "{label} '{schema}' matches {count} schemas; use the full schema id"
                ),
            }),
        }
    }

    fn find_operation_index(
        &self,
        matcher: &OperationMatcher,
        label: &str,
    ) -> Result<usize, CoreError> {
        let hit = match matcher {
            OperationMatcher::Id(id) => self.op_by_id.get(id).copied(),
            OperationMatcher::Route { method, path } => self
                .op_by_route
                .get(&(method.clone(), path.clone()))
                .copied(),
        };
        match hit {
            Some(IndexMatch::One(single)) => Ok(single),
            None => Err(CoreError::Config {
                message: format!("{label} did not match any operation: {matcher:?}"),
            }),
            Some(IndexMatch::Many(count)) => Err(CoreError::Config {
                message: format!("{label} matched {count} operations: {matcher:?}"),
            }),
        }
    }

    fn find_selected_operation_index(
        &self,
        ir: &ApiGraph,
        selector: &OperationSelector,
        label: &str,
    ) -> Result<usize, CoreError> {
        let hit = match selector {
            OperationSelector::OperationId(id) => self.op_by_id.get(id).copied(),
            OperationSelector::Route { method, path } => self
                .op_by_route
                .get(&(method.clone(), path.clone()))
                .copied(),
            _ => return find_selected_operation_index(ir, selector, label),
        };
        match hit {
            Some(IndexMatch::One(single)) => Ok(single),
            None => Err(CoreError::Config {
                message: format!("{label} did not match any operation: {selector:?}"),
            }),
            Some(IndexMatch::Many(count)) => Err(CoreError::Config {
                message: format!(
                    "{label} must match exactly one operation but matched {count}: {selector:?}"
                ),
            }),
        }
    }
}

impl TransformExec for ApiOverrides {
    fn apply(&self, ir: &mut ApiGraph, _cx: &Cx) -> Result<(), CoreError> {
        if let Some(message) = self.configuration_errors.first() {
            return Err(CoreError::Config {
                message: message.clone(),
            });
        }
        let has_overrides = !self.field_presence.is_empty()
            || !self.field_nullability.is_empty()
            || !self.schema_uses.is_empty()
            || !self.parameters.is_empty()
            || !self.security_overrides.is_empty()
            || !self.request_bodies.is_empty()
            || !self.responses.is_empty()
            || !self.default_responses.is_empty();
        if !has_overrides {
            sort_schema_uses(&mut ir.schema_uses);
            return Ok(());
        }
        let index = ApiOverrideIndex::new(ir);
        apply_field_contract_overrides(ir, &index, &self.field_presence, &self.field_nullability)?;
        apply_schema_use_roots(ir, &index, &self.schema_uses)?;
        let mut touched = BTreeSet::new();
        for (selector, override_) in &self.parameters {
            let op_index =
                index.find_selected_operation_index(ir, selector, "parameter override")?;
            let key = (
                op_index,
                override_.parameter.name.clone(),
                override_.parameter.location.clone(),
            );
            if !touched.insert(key) {
                return Err(CoreError::Config {
                    message: format!(
                        "conflicting parameter overrides target {:?} in {} on operation '{}'",
                        override_.parameter.name,
                        override_.parameter.location,
                        ir.operations[op_index].id
                    ),
                });
            }
            apply_typed_parameter_override(ir, op_index, override_)?;
        }
        let mut secured_operations = BTreeSet::new();
        for (selector, override_) in &self.security_overrides {
            let op_index =
                index.find_selected_operation_index(ir, selector, "security override")?;
            if !secured_operations.insert(op_index) {
                return Err(CoreError::Config {
                    message: format!(
                        "conflicting security overrides target operation '{}'",
                        ir.operations[op_index].id
                    ),
                });
            }
            apply_security_override(ir, op_index, override_)?;
        }
        for override_ in &self.request_bodies {
            apply_request_body_override(
                ir,
                &index,
                &override_.matcher,
                override_.required,
                override_.schema_ref.as_deref(),
                override_.content_type.as_deref(),
            )?;
        }
        let mut response_keys = BTreeSet::new();
        for (selector, override_) in &self.responses {
            let op_index =
                index.find_selected_operation_index(ir, selector, "response override")?;
            if !response_keys.insert((op_index, override_.status)) {
                return Err(CoreError::Config {
                    message: format!(
                        "conflicting response overrides target status {} on operation '{}'",
                        override_.status, ir.operations[op_index].id
                    ),
                });
            }
            apply_response_override(ir, &index, op_index, override_)?;
        }
        for override_ in &self.default_responses {
            apply_default_response_override(ir, &index, override_)?;
        }
        Ok(())
    }
}

fn apply_field_contract_overrides(
    ir: &mut ApiGraph,
    index: &ApiOverrideIndex,
    presence: &[FieldPresenceOverride],
    nullability: &[FieldNullabilityOverride],
) -> Result<(), CoreError> {
    for override_ in presence {
        apply_field_presence_override(
            ir,
            index,
            &override_.schema,
            &override_.field,
            override_.required,
        )?;
    }

    let mut targets = BTreeSet::new();
    for override_ in nullability {
        let key = (
            override_.schema.as_str(),
            override_.field.as_str(),
            override_.use_,
        );
        if !targets.insert(key) {
            return Err(CoreError::Config {
                message: format!(
                    "conflicting nullability overrides target {:?}.{:?} in {:?}",
                    override_.schema, override_.field, override_.use_
                ),
            });
        }
        apply_field_nullability_override(ir, index, override_)?;
    }
    Ok(())
}

fn sort_schema_uses(schema_uses: &mut [SchemaUseRoot]) {
    schema_uses.sort_by(|left, right| {
        left.schema_id
            .cmp(&right.schema_id)
            .then_with(|| left.use_.cmp(&right.use_))
    });
}

fn apply_schema_use_roots(
    ir: &mut ApiGraph,
    index: &ApiOverrideIndex,
    schema_uses: &[(String, SchemaUse)],
) -> Result<(), CoreError> {
    if !schema_uses.is_empty() {
        let mut seen: BTreeSet<(String, SchemaUse)> = ir
            .schema_uses
            .iter()
            .map(|root| (root.schema_id.clone(), root.use_))
            .collect();
        for (schema, use_) in schema_uses {
            let schema_id = index.resolve_schema_ref(ir, schema, "schema-use root")?;
            if !seen.insert((schema_id.clone(), *use_)) {
                return Err(CoreError::Config {
                    message: format!("redundant {use_:?} schema-use root {schema:?}"),
                });
            }
            ir.schema_uses.push(SchemaUseRoot {
                schema_id,
                use_: *use_,
            });
        }
    }
    sort_schema_uses(&mut ir.schema_uses);
    Ok(())
}

fn apply_security_override(
    ir: &mut ApiGraph,
    op_index: usize,
    override_: &SecurityOverride,
) -> Result<(), CoreError> {
    let mut alternatives = override_.alternatives.clone();
    for group in &mut alternatives {
        if group.schemes.is_empty() {
            return Err(CoreError::Config {
                message: "security alternatives must not contain an empty AND group".to_string(),
            });
        }
        group.schemes.sort();
        group.schemes.dedup();
        for scheme in &group.schemes {
            if !ir.security.iter().any(|known| known.id == *scheme) {
                return Err(CoreError::Config {
                    message: format!(
                        "security override for operation '{}' references unknown scheme {scheme:?}",
                        ir.operations[op_index].id
                    ),
                });
            }
        }
    }
    alternatives.sort_by(|a, b| a.schemes.cmp(&b.schemes));
    alternatives.dedup();

    let operation_id = ir.operations[op_index].id.clone();
    if ir
        .operation_security
        .iter()
        .find(|policy| policy.operation_id == operation_id)
        .is_some_and(|policy| policy.alternatives == alternatives)
    {
        return Err(CoreError::Config {
            message: format!("redundant security override on operation {operation_id:?}"),
        });
    }
    let op = &mut ir.operations[op_index];
    let operation_name = format!("{} {}", op.method, op.path);
    let span = op.provenance.clone();
    op.security = alternatives
        .iter()
        .flat_map(|group| group.schemes.iter().cloned())
        .collect();
    op.security.sort();
    op.security.dedup();
    op.security_overrides_global = true;
    ir.operation_security
        .retain(|policy| policy.operation_id != operation_id);
    ir.operation_security
        .push(crate::graph::OperationSecurityPolicy {
            operation_id,
            alternatives,
        });
    ir.operation_security
        .sort_by(|a, b| a.operation_id.cmp(&b.operation_id));
    ir.diagnostics.retain(|diagnostic| {
        diagnostic.code != "security.unresolved"
            || diagnostic.operation.as_deref() != Some(operation_name.as_str())
    });
    ir.diagnostics.push(
        crate::graph::Diagnostic::new(
            "override.security.replaced",
            DiagnosticCategory::Override,
            "INFO",
            format!("explicitly replaced security on {operation_name}"),
            span,
        )
        .operation(operation_name),
    );
    Ok(())
}

fn apply_typed_parameter_override(
    ir: &mut ApiGraph,
    op_index: usize,
    override_: &ParameterOverride,
) -> Result<(), CoreError> {
    validate_request_parameter(&override_.parameter)?;
    let requested = &override_.parameter;
    let same_name: Vec<usize> = ir.operations[op_index]
        .params
        .iter()
        .enumerate()
        .filter_map(|(index, existing)| (existing.name == requested.name).then_some(index))
        .collect();
    let exact_matches: Vec<usize> = same_name
        .iter()
        .copied()
        .filter(|index| ir.operations[op_index].params[*index].location == requested.location)
        .collect();
    let replaced = !exact_matches.is_empty();

    if override_.mode == ParameterOverrideMode::AddIfMissing && replaced {
        return Err(CoreError::Config {
            message: format!(
                "add_if_missing parameter {:?} already exists on operation '{}'",
                requested.name, ir.operations[op_index].id
            ),
        });
    }
    if override_.mode == ParameterOverrideMode::CorrectExisting {
        validate_existing_parameter_correction(
            &ir.operations[op_index],
            requested,
            &same_name,
            &exact_matches,
        )?;
    }

    let op = &mut ir.operations[op_index];
    let operation_name = format!("{} {}", op.method, op.path);
    let span = op.provenance.clone();
    op.params.retain(|existing| {
        existing.name != requested.name || existing.location != requested.location
    });
    op.params.push(crate::graph::Param {
        name: requested.name.clone(),
        location: requested.location.clone(),
        required: requested.required,
        schema: requested.schema.clone(),
        constraints: crate::analyze::facts::Constraints::default(),
        item_constraints: crate::analyze::facts::Constraints::default(),
        default: requested.default.clone(),
        style: requested.style.clone(),
        explode: requested.explode,
        allow_reserved: requested.allow_reserved,
        description: None,
        example: None,
        openapi_content: None,
        openapi_fields: Vec::new(),
        provenance: span.clone(),
    });
    op.params.sort_by(|a, b| {
        a.name
            .cmp(&b.name)
            .then_with(|| a.location.cmp(&b.location))
    });
    remove_unresolved_parameter_diagnostics(ir, &operation_name, &requested.name);
    if override_.mode == ParameterOverrideMode::Replace && replaced {
        ir.diagnostics.push(
            crate::graph::Diagnostic::new(
                "override.parameter.replaced",
                DiagnosticCategory::Override,
                "INFO",
                format!(
                    "explicitly replaced parameter '{}' on {operation_name}",
                    requested.name
                ),
                span,
            )
            .operation(operation_name)
            .subject(requested.name.clone()),
        );
    }
    Ok(())
}

fn validate_existing_parameter_correction(
    operation: &crate::graph::Operation,
    requested: &RequestParameter,
    same_name: &[usize],
    exact_matches: &[usize],
) -> Result<(), CoreError> {
    let [existing_index] = exact_matches else {
        if exact_matches.is_empty() && !same_name.is_empty() {
            let mut locations = same_name
                .iter()
                .map(|index| operation.params[*index].location.as_str())
                .collect::<Vec<_>>();
            locations.sort_unstable();
            locations.dedup();
            return Err(CoreError::Config {
                message: format!(
                    "parameter {:?} location mismatch on operation '{}': extracted {}, override {}",
                    requested.name,
                    operation.id,
                    locations.join(", "),
                    requested.location
                ),
            });
        }
        return Err(CoreError::Config {
            message: format!(
                "correct_existing parameter {:?} expected exactly one extracted parameter on operation '{}', found {}",
                requested.name,
                operation.id,
                exact_matches.len()
            ),
        });
    };
    if request_parameter_matches(&operation.params[*existing_index], requested) {
        return Err(CoreError::Config {
            message: format!(
                "redundant parameter override {:?} on operation '{}' makes no change",
                requested.name, operation.id
            ),
        });
    }
    Ok(())
}

fn validate_request_parameter(parameter: &RequestParameter) -> Result<(), CoreError> {
    if parameter.name.trim().is_empty() {
        return Err(CoreError::Config {
            message: "request parameter name must not be empty".to_string(),
        });
    }
    let allowed_styles: &[&str] = match parameter.location.as_str() {
        "query" => &["form", "spaceDelimited", "pipeDelimited", "deepObject"],
        "cookie" => &["form"],
        "path" => &["simple", "label", "matrix"],
        "header" => &["simple"],
        other => {
            return Err(CoreError::Config {
                message: format!(
                    "request parameter {:?} has unsupported location {other:?}",
                    parameter.name
                ),
            });
        }
    };
    if parameter.location == "path" && !parameter.required {
        return Err(CoreError::Config {
            message: format!("path parameter {:?} must be required", parameter.name),
        });
    }
    if parameter.allow_reserved && parameter.location != "query" {
        return Err(CoreError::Config {
            message: format!(
                "allowReserved is only valid for query parameters ({} is {})",
                parameter.name, parameter.location
            ),
        });
    }
    if parameter.style.as_deref().is_some_and(str::is_empty) {
        return Err(CoreError::Config {
            message: format!("parameter {:?} style must not be empty", parameter.name),
        });
    }
    if let Some(style) = parameter.style.as_deref() {
        if !allowed_styles.contains(&style) {
            return Err(CoreError::Config {
                message: format!(
                    "parameter {:?} style {style:?} is invalid for location {}",
                    parameter.name, parameter.location
                ),
            });
        }
    }
    if let Some(default) = &parameter.default {
        if !literal_matches_parameter_type(default, &parameter.schema) {
            return Err(CoreError::Config {
                message: format!(
                    "parameter {:?} default type does not match its schema",
                    parameter.name
                ),
            });
        }
    }
    Ok(())
}

fn literal_matches_parameter_type(value: &LiteralValue, schema: &Type) -> bool {
    matches!(
        (value, schema),
        (
            LiteralValue::String(_),
            Type::Primitive(crate::graph::Prim::String) | Type::WellKnown(_) | Type::Enum(_)
        ) | (
            LiteralValue::Number(_),
            Type::Primitive(crate::graph::Prim::Int { .. } | crate::graph::Prim::Float { .. })
                | Type::WellKnown(crate::graph::WellKnown::Decimal)
        ) | (
            LiteralValue::Bool(_),
            Type::Primitive(crate::graph::Prim::Bool)
        )
    )
}

fn request_parameter_matches(existing: &crate::graph::Param, requested: &RequestParameter) -> bool {
    existing.name == requested.name
        && existing.location == requested.location
        && existing.required == requested.required
        && existing.schema == requested.schema
        && existing.default == requested.default
        && existing.style == requested.style
        && existing.explode == requested.explode
        && existing.allow_reserved == requested.allow_reserved
}

/// Resolve the ONE graph field a checked field-level override targets.
///
/// Every field-level override asks the same four questions — does the schema exist, is a bare name
/// unambiguous, is the body an object, does the field exist — so they are asked once here rather than
/// once per override kind (AGENTS.md rule 3). `label` names the override in each message, so a
/// correction that has gone stale still says which one it was.
fn override_target_field<'a>(
    ir: &'a mut ApiGraph,
    index: &ApiOverrideIndex,
    schema_match: &str,
    field_name: &str,
    label: &str,
) -> Result<&'a mut Field, CoreError> {
    let schema_index = index.override_target_schema(schema_match, label)?;
    let schema = &mut ir.schemas[schema_index];
    let Type::Object(fields) = &mut schema.body else {
        return Err(CoreError::Config {
            message: format!("{label} schema {schema_match:?} is not an object schema"),
        });
    };

    fields
        .iter_mut()
        .find(|field| field.json_name == field_name)
        .ok_or_else(|| CoreError::Config {
            message: format!(
                "{label} did not find field {field_name:?} on schema {schema_match:?}"
            ),
        })
}

fn apply_field_presence_override(
    ir: &mut ApiGraph,
    index: &ApiOverrideIndex,
    schema_match: &str,
    field_name: &str,
    required: bool,
) -> Result<(), CoreError> {
    let field = override_target_field(
        ir,
        index,
        schema_match,
        field_name,
        "field presence override",
    )?;
    // Presence is ONE question, and the graph carries two code-derived answers to it: `required`
    // (what request validation demands) and `!optional` (what the serializer always writes). Which
    // one an artifact reads depends on the direction the schema is reached from
    // (`graph::direction::SchemaDirections`), and the OpenAPI document and the SDK models pick
    // differently in some positions. State the corrected effective input and output presence so the
    // override means the same thing in every position.
    field.deserializer_accepts_absent = !required;
    field.serializer_may_omit = !required;
    field.validator_requires_presence = required;
    Ok(())
}

/// Apply one checked nullability override.
///
/// An input override on a field whose `schema.nullability.unresolved` diagnostic is still in the
/// graph is not a correction but the statement of a fact the source left open: code gnr8 does not
/// read owns the field's explicit null. Either answer is accepted there, and stating it retires that
/// diagnostic. Everywhere else the override corrects an extracted answer, so asserting the answer
/// the field already has is an error.
fn apply_field_nullability_override(
    ir: &mut ApiGraph,
    index: &ApiOverrideIndex,
    override_: &FieldNullabilityOverride,
) -> Result<(), CoreError> {
    const LABEL: &str = "nullability override";
    let schema_id = ir.schemas[index.override_target_schema(&override_.schema, LABEL)?]
        .id
        .clone();
    let unresolved = (override_.use_ == SchemaUse::Input).then(|| {
        ir.diagnostics.iter().position(|diagnostic| {
            diagnostic.code == crate::graph::direction::NULL_ACCEPTANCE_UNRESOLVED
                && diagnostic.schema.as_deref() == Some(schema_id.as_str())
                && diagnostic.subject.as_deref() == Some(override_.field.as_str())
        })
    });
    let field = override_target_field(ir, index, &override_.schema, &override_.field, LABEL)?;
    if let Some(Some(diag_index)) = unresolved {
        field.deserializer_accepts_null = override_.nullable;
        if override_.nullable {
            field.validator_rejects_null = false;
        }
        ir.diagnostics.remove(diag_index);
        return Ok(());
    }
    let current = match override_.use_ {
        SchemaUse::Input => field.deserializer_accepts_null && !field.validator_rejects_null,
        SchemaUse::Output => field.serializer_may_emit_null,
    };
    if current == override_.nullable {
        return Err(CoreError::Config {
            message: format!(
                "redundant {:?} nullability override on {:?}.{:?}: extracted field is already {}nullable",
                override_.use_,
                override_.schema,
                override_.field,
                if current { "" } else { "non-" }
            ),
        });
    }
    match override_.use_ {
        SchemaUse::Input => {
            field.deserializer_accepts_null = override_.nullable;
            if override_.nullable {
                field.validator_rejects_null = false;
            }
        }
        SchemaUse::Output => field.serializer_may_emit_null = override_.nullable,
    }
    Ok(())
}

fn apply_request_body_override(
    ir: &mut ApiGraph,
    index: &ApiOverrideIndex,
    matcher: &OperationMatcher,
    required: Option<bool>,
    schema_ref: Option<&str>,
    content_type: Option<&str>,
) -> Result<(), CoreError> {
    let op_index = index.find_operation_index(matcher, "request body override")?;
    if let Some(schema_ref) = schema_ref {
        let resolved = index.resolve_schema_ref(ir, schema_ref, "request body override schema")?;
        let identity = OperationDiagnosticIdentity::from(&ir.operations[op_index]);
        let op = &mut ir.operations[op_index];
        op.request_body = Some(SchemaRef {
            ref_id: resolved,
            provenance: None,
        });
        op.request_body_required = required.unwrap_or(true);
        op.request_body_content_type = content_type.map(str::to_string);
        remove_all_operation_diagnostics(ir, "request.body.unresolved", &identity);
        return Ok(());
    }
    let op = &mut ir.operations[op_index];
    if op.request_body.is_none() {
        return Err(CoreError::Config {
            message: format!(
                "request body override matched operation '{}' with no request body",
                op.id
            ),
        });
    }
    if let Some(required) = required {
        op.request_body_required = required;
    }
    Ok(())
}

fn apply_response_override(
    ir: &mut ApiGraph,
    index: &ApiOverrideIndex,
    op_index: usize,
    override_: &ResponseOverride,
) -> Result<(), CoreError> {
    validate_http_status(override_.status, "response override status")?;
    if !matches!(
        override_.body_kind.as_str(),
        "json" | "binary" | "sse" | "empty"
    ) {
        return Err(CoreError::Config {
            message: format!(
                "response override {} has unsupported body kind {:?}",
                override_.status, override_.body_kind
            ),
        });
    }
    if override_.body_kind == "json" && override_.schema_ref.is_none() {
        return Err(CoreError::Config {
            message: format!(
                "JSON response override {} requires a schema",
                override_.status
            ),
        });
    }
    if override_.body_kind == "empty" && override_.schema_ref.is_some() {
        return Err(CoreError::Config {
            message: format!(
                "empty response override {} cannot carry a schema",
                override_.status
            ),
        });
    }
    let body = response_override_body(ir, index, override_.schema_ref.as_deref())?;
    let identity = OperationDiagnosticIdentity::from(&ir.operations[op_index]);
    let replacement = Response {
        status: override_.status,
        body,
        body_kind: override_.body_kind.clone(),
        content_type: override_.content_type.clone(),
        content_types: response_override_content_types(
            override_.content_type.as_deref(),
            &override_.content_types,
        ),
        headers: Vec::new(),
    };
    if ir.operations[op_index]
        .responses
        .iter()
        .any(|response| response == &replacement)
    {
        return Err(CoreError::Config {
            message: format!(
                "redundant response override {} on operation '{}' makes no change",
                override_.status, ir.operations[op_index].id
            ),
        });
    }
    let op = &mut ir.operations[op_index];
    op.responses
        .retain(|response| response.status != override_.status);
    op.responses.push(replacement);
    op.responses.sort_by_key(|response| response.status);
    remove_one_operation_diagnostic(ir, "response.schema.unresolved", &identity);
    remove_one_operation_diagnostic(ir, "response.media_type.unresolved", &identity);
    Ok(())
}

fn apply_default_response_override(
    ir: &mut ApiGraph,
    index: &ApiOverrideIndex,
    override_: &DefaultResponseOverride,
) -> Result<(), CoreError> {
    if (200..300).contains(&override_.status) {
        return Err(CoreError::Config {
            message: format!(
                "default error response status {} is a 2xx status",
                override_.status
            ),
        });
    }
    let body_ref = override_
        .schema_ref
        .as_deref()
        .map(|schema| index.resolve_schema_ref(ir, schema, "default response override schema"))
        .transpose()?;
    let content_types = response_override_content_types(
        override_.content_type.as_deref(),
        &override_.content_types,
    );
    for op in &mut ir.operations {
        if op
            .responses
            .iter()
            .any(|response| response.status == override_.status)
        {
            continue;
        }
        op.responses.push(Response {
            status: override_.status,
            body: body_ref.as_ref().map(|ref_id| SchemaRef {
                ref_id: ref_id.clone(),
                provenance: None,
            }),
            body_kind: override_.body_kind.clone(),
            content_type: override_.content_type.clone(),
            content_types: content_types.clone(),
            headers: Vec::new(),
        });
        op.responses.sort_by_key(|response| response.status);
    }
    Ok(())
}

fn response_override_body(
    ir: &ApiGraph,
    index: &ApiOverrideIndex,
    schema_ref: Option<&str>,
) -> Result<Option<SchemaRef>, CoreError> {
    schema_ref
        .map(|schema| {
            Ok(SchemaRef {
                ref_id: index.resolve_schema_ref(ir, schema, "response override schema")?,
                provenance: None,
            })
        })
        .transpose()
}

fn response_override_content_types(
    content_type: Option<&str>,
    content_types: &[String],
) -> Vec<String> {
    if content_types.is_empty() {
        content_type.map(str::to_string).into_iter().collect()
    } else {
        content_types.to_vec()
    }
}

fn resolve_schema_ref(ir: &ApiGraph, schema: &str, label: &str) -> Result<String, CoreError> {
    if let Some(candidate) = ir.schemas.iter().find(|candidate| candidate.id == schema) {
        return Ok(candidate.id.clone());
    }

    let matches: Vec<&Schema> = ir
        .schemas
        .iter()
        .filter(|candidate| candidate.name == schema)
        .collect();
    match matches.as_slice() {
        [single] => Ok(single.id.clone()),
        [] => Err(CoreError::Config {
            message: format!("{label} '{schema}' did not match any schema"),
        }),
        many => Err(CoreError::Config {
            message: format!(
                "{label} '{schema}' matches {} schemas; use the full schema id",
                many.len()
            ),
        }),
    }
}

fn remove_unresolved_parameter_diagnostics(ir: &mut ApiGraph, operation: &str, param_name: &str) {
    ir.diagnostics.retain(|diagnostic| {
        diagnostic.code != "request.parameter.unresolved"
            || diagnostic.operation.as_deref() != Some(operation)
            || diagnostic.subject.as_deref() != Some(param_name)
    });
}

#[derive(Debug, Clone)]
struct OperationDiagnosticIdentity {
    id: String,
    handler: String,
    route: String,
    span: crate::graph::SourceSpan,
}

impl From<&crate::graph::Operation> for OperationDiagnosticIdentity {
    fn from(operation: &crate::graph::Operation) -> Self {
        Self {
            id: operation.id.clone(),
            handler: operation.handler.clone(),
            route: format!("{} {}", operation.method, operation.path),
            span: operation.provenance.clone(),
        }
    }
}

fn diagnostic_matches_operation(
    diagnostic: &crate::graph::Diagnostic,
    identity: &OperationDiagnosticIdentity,
) -> bool {
    if let Some(operation) = diagnostic.operation.as_deref() {
        return operation == identity.id
            || operation == identity.handler
            || operation == identity.route;
    }
    diagnostic.file == identity.span.file
        && diagnostic.line >= identity.span.start_line
        && diagnostic.line <= identity.span.end_line
}

fn remove_all_operation_diagnostics(
    ir: &mut ApiGraph,
    code: &str,
    identity: &OperationDiagnosticIdentity,
) {
    ir.diagnostics.retain(|diagnostic| {
        diagnostic.code != code || !diagnostic_matches_operation(diagnostic, identity)
    });
}

fn remove_one_operation_diagnostic(
    ir: &mut ApiGraph,
    code: &str,
    identity: &OperationDiagnosticIdentity,
) {
    if let Some(index) = ir.diagnostics.iter().position(|diagnostic| {
        diagnostic.code == code && diagnostic_matches_operation(diagnostic, identity)
    }) {
        ir.diagnostics.remove(index);
    }
}

impl TransformExec for SetEnumOrder {
    fn apply(&self, ir: &mut ApiGraph, _cx: &Cx) -> Result<(), CoreError> {
        match &self.order {
            EnumOrder::Lexical => {
                for schema in &mut ir.schemas {
                    sort_enums_in_type(&mut schema.body);
                }
            }
            EnumOrder::Source => {
                for schema in &mut ir.schemas {
                    if let Type::Enum(members) = &mut schema.body {
                        if !schema.enum_source_order.is_empty() {
                            ensure_same_enum_members(
                                &schema.name,
                                members,
                                &schema.enum_source_order,
                            )?;
                            members.clone_from(&schema.enum_source_order);
                        }
                    }
                }
            }
            EnumOrder::Explicit(overrides) => {
                for (target, values) in overrides {
                    apply_explicit_enum_order(ir, target, values)?;
                }
            }
        }
        Ok(())
    }
}

fn sort_enums_in_type(ty: &mut Type) {
    match ty {
        Type::Enum(members) => members.sort(),
        Type::Object(fields) => {
            for field in fields {
                sort_enums_in_type(&mut field.schema);
            }
        }
        Type::Array(inner) => sort_enums_in_type(inner),
        Type::Map { key, value } => {
            sort_enums_in_type(key);
            sort_enums_in_type(value);
        }
        Type::Union(variants) => {
            for variant in variants {
                sort_enums_in_type(variant);
            }
        }
        Type::Primitive(_) | Type::WellKnown(_) | Type::Named(_) | Type::Any {} => {}
    }
}

fn apply_explicit_enum_order(
    ir: &mut ApiGraph,
    target: &str,
    values: &[String],
) -> Result<(), CoreError> {
    if let Some((schema_name, field_name)) = target.split_once('.') {
        let schema = ir
            .schemas
            .iter_mut()
            .find(|schema| schema.id == schema_name || schema.name == schema_name)
            .ok_or_else(|| CoreError::Config {
                message: format!("enum order override references unknown schema {schema_name:?}"),
            })?;
        let Type::Object(fields) = &mut schema.body else {
            return Err(CoreError::Config {
                message: format!("enum order override target {schema_name:?} is not an object"),
            });
        };
        let field = fields
            .iter_mut()
            .find(|field| field.json_name == field_name)
            .ok_or_else(|| CoreError::Config {
                message: format!("enum order override references unknown field {target:?}"),
            })?;
        let Type::Enum(members) = &mut field.schema else {
            return Err(CoreError::Config {
                message: format!("enum order override target {target:?} is not an inline enum"),
            });
        };
        ensure_same_enum_members(target, members, values)?;
        *members = values.to_vec();
        return Ok(());
    }

    let schema = ir
        .schemas
        .iter_mut()
        .find(|schema| schema.id == target || schema.name == target)
        .ok_or_else(|| CoreError::Config {
            message: format!("enum order override references unknown schema {target:?}"),
        })?;
    let Type::Enum(members) = &mut schema.body else {
        return Err(CoreError::Config {
            message: format!("enum order override target {target:?} is not a named enum"),
        });
    };
    ensure_same_enum_members(target, members, values)?;
    *members = values.to_vec();
    Ok(())
}

fn ensure_same_enum_members(
    target: &str,
    existing: &[String],
    requested: &[String],
) -> Result<(), CoreError> {
    let mut existing = existing.to_vec();
    let mut requested = requested.to_vec();
    existing.sort();
    requested.sort();
    if existing == requested {
        return Ok(());
    }
    Err(CoreError::Config {
        message: format!(
            "enum order override for {target:?} must contain exactly the existing enum members"
        ),
    })
}

impl TransformExec for ApplySecurity {
    fn apply(&self, ir: &mut ApiGraph, _cx: &Cx) -> Result<(), CoreError> {
        ir.security.push(self.scheme.clone());
        if self.selectors.is_empty() {
            return Ok(());
        }
        let base_path = ir.base_path.clone();
        let mut matched = 0_usize;
        for op in &mut ir.operations {
            if self
                .selectors
                .iter()
                .all(|selector| operation_selector_matches(selector, op, &base_path))
            {
                matched += 1;
                op.security.push(self.scheme.id.clone());
                op.security.sort();
                op.security.dedup();
            }
        }
        if matched == 0 {
            return Err(CoreError::Config {
                message: format!(
                    "security scheme '{}' did not match any operations",
                    self.scheme.id
                ),
            });
        }
        Ok(())
    }
}

pub(crate) fn operation_selector_matches(
    selector: &OperationSelector,
    op: &crate::graph::Operation,
    base_path: &str,
) -> bool {
    match selector {
        OperationSelector::OperationId(id) => op.id == *id,
        OperationSelector::Route { method, path } => op.method == *method && op.path == *path,
        OperationSelector::PathPrefix(prefix) => {
            op.path.starts_with(prefix)
                || joined_operation_path(base_path, &op.path).starts_with(prefix)
        }
        OperationSelector::SourcePrefix(prefix) => op.provenance.file.starts_with(prefix),
        OperationSelector::Methods(methods) => methods.iter().any(|method| method == &op.method),
        OperationSelector::Middleware(symbol) => op
            .middleware
            .iter()
            .any(|middleware| middleware_symbol_matches(middleware, symbol)),
        OperationSelector::Any(selectors) => selectors
            .iter()
            .any(|selector| operation_selector_matches(selector, op, base_path)),
        OperationSelector::All(selectors) => selectors
            .iter()
            .all(|selector| operation_selector_matches(selector, op, base_path)),
        OperationSelector::Not(selector) => !operation_selector_matches(selector, op, base_path),
    }
}

fn find_selected_operation_index(
    ir: &ApiGraph,
    selector: &OperationSelector,
    label: &str,
) -> Result<usize, CoreError> {
    let matches: Vec<usize> = ir
        .operations
        .iter()
        .enumerate()
        .filter_map(|(index, operation)| {
            operation_selector_matches(selector, operation, &ir.base_path).then_some(index)
        })
        .collect();
    match matches.as_slice() {
        [single] => Ok(*single),
        [] => Err(CoreError::Config {
            message: format!("{label} did not match any operation: {selector:?}"),
        }),
        many => Err(CoreError::Config {
            message: format!(
                "{label} must match exactly one operation but matched {}: {selector:?}",
                many.len()
            ),
        }),
    }
}

impl TransformExec for ConfigureSdkRuntime {
    fn apply(&self, ir: &mut ApiGraph, _cx: &Cx) -> Result<(), CoreError> {
        let mut policy = self.policy.clone();
        policy.retry_statuses.sort_unstable();
        policy.retry_statuses.dedup();
        for status in &policy.retry_statuses {
            if *status < 400 || *status > 599 {
                return Err(CoreError::Config {
                    message: format!(
                        "SDK runtime retry status {status} is invalid; expected an HTTP 4xx/5xx status"
                    ),
                });
            }
        }
        policy.hooks.sort_by_key(|hook| match hook {
            RuntimeHookKind::Request => 0_u8,
            RuntimeHookKind::Response => 1,
            RuntimeHookKind::Error => 2,
        });
        policy.hooks.dedup();
        ir.runtime = policy;
        Ok(())
    }
}

impl TransformExec for MarkIdempotent {
    fn apply(&self, ir: &mut ApiGraph, _cx: &Cx) -> Result<(), CoreError> {
        if self
            .idempotency_key_header
            .as_deref()
            .is_none_or(str::is_empty)
        {
            return Err(CoreError::Config {
                message: "idempotency key header must not be empty".to_string(),
            });
        }
        let base_path = ir.base_path.clone();
        let mut matched = 0_usize;
        let mut policies = ir.operation_runtime.clone();
        for op in &ir.operations {
            if operation_selector_matches(&self.selector, op, &base_path) {
                matched += 1;
                upsert_operation_runtime(
                    &mut policies,
                    OperationRuntimePolicy {
                        operation_id: op.id.clone(),
                        idempotent: true,
                        idempotency_key_header: self.idempotency_key_header.clone(),
                    },
                );
            }
        }
        if matched == 0 {
            return Err(CoreError::Config {
                message: "idempotency policy did not match any operations".to_string(),
            });
        }
        ir.operation_runtime = policies;
        Ok(())
    }
}

impl TransformExec for ConfigurePagination {
    fn apply(&self, ir: &mut ApiGraph, _cx: &Cx) -> Result<(), CoreError> {
        self.validate()?;
        let base_path = ir.base_path.clone();
        let mut matched = 0_usize;
        let mut policies = ir.pagination.clone();
        for op in &ir.operations {
            if !operation_selector_matches(&self.selector, op, &base_path) {
                continue;
            }
            self.validate_operation_params(op)?;
            matched += 1;
            upsert_pagination(
                &mut policies,
                PaginationPolicy {
                    operation_id: op.id.clone(),
                    mode: self.mode,
                    items_field: self.items_field.clone(),
                    cursor_param: self.cursor_param.clone(),
                    next_cursor_field: self.next_cursor_field.clone(),
                    page_param: self.page_param.clone(),
                    page_size_param: self.page_size_param.clone(),
                    offset_param: self.offset_param.clone(),
                    limit_param: self.limit_param.clone(),
                    termination: self.termination,
                },
            );
        }
        if matched == 0 {
            return Err(CoreError::Config {
                message: "pagination policy did not match any operations".to_string(),
            });
        }
        ir.pagination = policies;
        Ok(())
    }
}

impl PaginationChecks for ConfigurePagination {
    fn validate(&self) -> Result<(), CoreError> {
        let required = match self.mode {
            PaginationMode::Cursor => [
                self.cursor_param.as_deref(),
                self.next_cursor_field.as_deref(),
                Some(self.items_field.as_str()),
            ]
            .into_iter()
            .collect::<Vec<_>>(),
            PaginationMode::Page => [
                self.page_param.as_deref(),
                self.page_size_param.as_deref(),
                Some(self.items_field.as_str()),
            ]
            .into_iter()
            .collect::<Vec<_>>(),
            PaginationMode::Offset => [
                self.offset_param.as_deref(),
                self.limit_param.as_deref(),
                Some(self.items_field.as_str()),
            ]
            .into_iter()
            .collect::<Vec<_>>(),
        };
        if required.iter().any(|value| value.is_none_or(str::is_empty)) {
            return Err(CoreError::Config {
                message: "pagination policy fields must not be empty".to_string(),
            });
        }
        Ok(())
    }

    fn validate_operation_params(&self, op: &crate::graph::Operation) -> Result<(), CoreError> {
        for param in self.required_request_params() {
            if !op
                .params
                .iter()
                .any(|candidate| candidate.location == "query" && candidate.name == param)
            {
                return Err(CoreError::Config {
                    message: format!(
                        "pagination policy for operation '{}' references missing query parameter '{}'",
                        op.id, param
                    ),
                });
            }
        }
        Ok(())
    }

    fn required_request_params(&self) -> Vec<&str> {
        match self.mode {
            PaginationMode::Cursor => self
                .cursor_param
                .iter()
                .chain(self.page_size_param.iter())
                .map(String::as_str)
                .collect(),
            PaginationMode::Page => self
                .page_param
                .iter()
                .chain(self.page_size_param.iter())
                .map(String::as_str)
                .collect(),
            PaginationMode::Offset => self
                .offset_param
                .iter()
                .chain(self.limit_param.iter())
                .map(String::as_str)
                .collect(),
        }
    }
}

#[derive(Debug, Clone)]
struct ResolvedDocumentedJsonErrorResponse {
    status: u16,
    schema_ref: String,
    description: Option<String>,
}

impl TransformExec for DocumentOperation {
    fn apply(&self, ir: &mut ApiGraph, _cx: &Cx) -> Result<(), CoreError> {
        self.validate()?;
        let resolved_errors = self
            .error_responses
            .iter()
            .map(|error| {
                Ok(ResolvedDocumentedJsonErrorResponse {
                    status: error.status,
                    schema_ref: resolve_schema_ref(
                        ir,
                        &error.schema,
                        "documented JSON error response schema",
                    )?,
                    description: error.description.clone(),
                })
            })
            .collect::<Result<Vec<_>, CoreError>>()?;

        let base_path = ir.base_path.clone();
        let mut matched = 0_usize;
        // Check EVERY matched operation for a prose collision before mutating any of them,
        // so a transform that is going to fail leaves the graph exactly as it found it. A
        // half-applied transform would make the error depend on operation order.
        for operation in &ir.operations {
            if operation_selector_matches(&self.selector, operation, &base_path) {
                check_operation_prose_conflict(operation, self)?;
                check_parameter_prose_conflict(operation, self)?;
            }
        }

        let mut policies = ir.operation_docs.clone();
        for index in 0..ir.operations.len() {
            if !operation_selector_matches(&self.selector, &ir.operations[index], &base_path) {
                continue;
            }
            matched += 1;
            let operation_id = ir.operations[index].id.clone();
            apply_operation_prose(&mut ir.operations[index], self);
            apply_parameter_prose(&mut ir.operations[index], self);
            apply_documented_error_responses(&mut ir.operations[index], &resolved_errors);
            let mut policy = policies
                .iter()
                .find(|existing| existing.operation_id == operation_id)
                .cloned()
                .unwrap_or_else(|| OperationDocsPolicy {
                    operation_id,
                    openapi_operation_id: None,
                    deprecated: false,
                    tags: Vec::new(),
                    request_examples: Vec::new(),
                    request_content_types: Vec::new(),
                    responses: Vec::new(),
                });
            apply_documentation_policy_updates(&mut policy, self, &resolved_errors);
            upsert_operation_docs(&mut policies, policy);
        }
        if matched == 0 {
            return Err(CoreError::Config {
                message: "operation documentation policy did not match any operations".to_string(),
            });
        }
        ir.operation_docs = policies;
        Ok(())
    }
}

impl DocumentOperationChecks for DocumentOperation {
    fn validate(&self) -> Result<(), CoreError> {
        validate_optional_metadata_value("operation summary", self.summary.as_deref())?;
        validate_optional_metadata_value("operation description", self.description.as_deref())?;
        validate_metadata_values("operation tag", &self.tags)?;
        for example in &self.request_examples {
            validate_media_example(example)?;
        }
        for response in &self.response_docs {
            validate_http_status(response.status, "response documentation status")?;
            validate_optional_metadata_value(
                "response description",
                response.description.as_deref(),
            )?;
            for example in &response.examples {
                validate_media_example(example)?;
            }
        }
        for response in &self.error_responses {
            validate_http_status(response.status, "documented error response status")?;
            if response.status < 400 {
                return Err(CoreError::Config {
                    message: format!(
                        "documented JSON error response status {} is not a 4xx/5xx status",
                        response.status
                    ),
                });
            }
            validate_optional_metadata_value(
                "documented error response description",
                response.description.as_deref(),
            )?;
        }
        let mut seen_parameters = BTreeSet::new();
        for doc in &self.parameter_docs {
            validate_metadata_value("parameter documentation name", &doc.name)?;
            validate_metadata_value("parameter documentation", &doc.description)?;
            if !seen_parameters.insert(doc.name.as_str()) {
                return Err(CoreError::Config {
                    message: format!(
                        "DocumentOperation::parameter names {name:?} twice",
                        name = doc.name
                    ),
                });
            }
        }
        Ok(())
    }
}

fn apply_documented_error_responses(
    op: &mut crate::graph::Operation,
    responses: &[ResolvedDocumentedJsonErrorResponse],
) {
    for response in responses {
        op.responses
            .retain(|existing| existing.status != response.status);
        op.responses.push(Response {
            status: response.status,
            body: Some(SchemaRef {
                ref_id: response.schema_ref.clone(),
                provenance: None,
            }),
            body_kind: "json".to_string(),
            content_type: None,
            content_types: vec!["application/json".to_string()],
            headers: Vec::new(),
        });
        op.responses.sort_by_key(|existing| existing.status);
    }
}

/// Write configured prose onto the operation, or refuse if the operation already has a
/// source of its own.
///
/// An operation's `summary`/`description` have EXACTLY ONE source: the routed handler's
/// doc comment for source-extracted operations, the spec for `OpenApi`-imported ones, or
/// this transform for operations that have neither. Two ways to state one fact is the
/// defect AGENTS.md rule 3 exists to prevent, and picking a winner between them is the
/// same defect with extra steps — so a collision is a hard error, never a silent
/// override and never a fallback.
///
/// Setting the SAME text the source already carries is still an error: it is a second
/// place the fact is written down, so it drifts the moment either side is edited.
fn check_operation_prose_conflict(
    operation: &crate::graph::Operation,
    update: &DocumentOperation,
) -> Result<(), CoreError> {
    for (configured, existing, field) in [
        (update.summary.as_ref(), &operation.summary, "summary"),
        (
            update.description.as_ref(),
            &operation.description,
            "description",
        ),
    ] {
        if configured.is_some() && existing.is_some() {
            return Err(CoreError::Config {
                message: format!(
                    "operation '{}' already has a {field} from its source (its handler's doc \
                     comment, or the imported spec), so `DocumentOperation::{field}` would be a \
                     second source for one fact. Edit the source prose instead, or narrow the \
                     selector so it does not match this operation.",
                    operation.id
                ),
            });
        }
    }
    Ok(())
}

/// Write configured prose onto the operation.
///
/// Infallible by construction: [`check_operation_prose_conflict`] has already run over
/// every matched operation, so reaching here means no operation in the match set has a
/// source of its own.
fn apply_operation_prose(operation: &mut crate::graph::Operation, update: &DocumentOperation) {
    if update.summary.is_some() {
        operation.summary.clone_from(&update.summary);
    }
    if update.description.is_some() {
        operation.description.clone_from(&update.description);
    }
}

fn check_parameter_prose_conflict(
    operation: &crate::graph::Operation,
    update: &DocumentOperation,
) -> Result<(), CoreError> {
    for doc in &update.parameter_docs {
        let Some(parameter) = operation
            .params
            .iter()
            .find(|parameter| parameter.name == doc.name)
        else {
            return Err(CoreError::Config {
                message: format!(
                    "operation '{}' has no parameter named {:?}, so `DocumentOperation::parameter` \
                     cannot document it",
                    operation.id, doc.name
                ),
            });
        };
        if parameter.description.is_some() {
            return Err(CoreError::Config {
                message: format!(
                    "operation '{}' parameter {:?} already has a description from its source (its \
                     binding field's doc comment, or the imported spec), so \
                     `DocumentOperation::parameter` would be a second source for one fact. Edit \
                     the source prose instead, or drop this parameter from the transform.",
                    operation.id, doc.name
                ),
            });
        }
    }
    Ok(())
}

fn apply_parameter_prose(operation: &mut crate::graph::Operation, update: &DocumentOperation) {
    for doc in &update.parameter_docs {
        if let Some(parameter) = operation
            .params
            .iter_mut()
            .find(|parameter| parameter.name == doc.name)
        {
            parameter.description = Some(doc.description.clone());
        }
    }
}

fn apply_documentation_policy_updates(
    policy: &mut OperationDocsPolicy,
    update: &DocumentOperation,
    errors: &[ResolvedDocumentedJsonErrorResponse],
) {
    if let Some(deprecated) = update.deprecated {
        policy.deprecated = deprecated;
    }
    policy.tags.extend(update.tags.iter().cloned());
    policy.tags.sort();
    policy.tags.dedup();
    for example in &update.request_examples {
        upsert_media_example(&mut policy.request_examples, example.clone());
    }
    for error in errors {
        upsert_response_docs(
            &mut policy.responses,
            ResponseDocsPolicy {
                status: error.status,
                description: error.description.clone(),
                examples: Vec::new(),
            },
        );
    }
    for response in &update.response_docs {
        upsert_response_docs(&mut policy.responses, response.clone());
    }
}

fn upsert_operation_docs(policies: &mut Vec<OperationDocsPolicy>, policy: OperationDocsPolicy) {
    if let Some(existing) = policies
        .iter_mut()
        .find(|existing| existing.operation_id == policy.operation_id)
    {
        *existing = policy;
    } else {
        policies.push(policy);
    }
    policies.sort_by(|a, b| a.operation_id.cmp(&b.operation_id));
}

fn upsert_response_docs(responses: &mut Vec<ResponseDocsPolicy>, update: ResponseDocsPolicy) {
    if let Some(existing) = responses
        .iter_mut()
        .find(|existing| existing.status == update.status)
    {
        if update.description.is_some() {
            existing.description = update.description;
        }
        for example in update.examples {
            upsert_media_example(&mut existing.examples, example);
        }
    } else {
        responses.push(update);
    }
    responses.sort_by_key(|response| response.status);
}

fn upsert_media_example(examples: &mut Vec<MediaExample>, example: MediaExample) {
    if let Some(existing) = examples.iter_mut().find(|existing| {
        existing.name == example.name
            && existing
                .content_type
                .eq_ignore_ascii_case(&example.content_type)
    }) {
        *existing = example;
    } else {
        examples.push(example);
    }
    examples.sort_by(|a, b| {
        a.content_type
            .cmp(&b.content_type)
            .then_with(|| a.name.cmp(&b.name))
    });
}

fn validate_media_example(example: &MediaExample) -> Result<(), CoreError> {
    validate_metadata_value("media example name", &example.name)?;
    validate_metadata_value("media example content type", &example.content_type)?;
    validate_optional_metadata_value("media example summary", example.summary.as_deref())?;
    validate_optional_metadata_value("media example description", example.description.as_deref())
}

fn validate_optional_metadata_value(field: &str, value: Option<&str>) -> Result<(), CoreError> {
    if let Some(value) = value {
        validate_metadata_value(field, value)?;
    }
    Ok(())
}

fn validate_http_status(status: u16, field: &str) -> Result<(), CoreError> {
    if (100..=599).contains(&status) {
        return Ok(());
    }
    Err(CoreError::Config {
        message: format!("{field} {status} is invalid; expected an HTTP status 100..599"),
    })
}

fn upsert_operation_runtime(
    policies: &mut Vec<OperationRuntimePolicy>,
    policy: OperationRuntimePolicy,
) {
    if let Some(existing) = policies
        .iter_mut()
        .find(|existing| existing.operation_id == policy.operation_id)
    {
        *existing = policy;
    } else {
        policies.push(policy);
    }
    policies.sort_by(|a, b| a.operation_id.cmp(&b.operation_id));
}

fn upsert_pagination(policies: &mut Vec<PaginationPolicy>, policy: PaginationPolicy) {
    if let Some(existing) = policies
        .iter_mut()
        .find(|existing| existing.operation_id == policy.operation_id)
    {
        *existing = policy;
    } else {
        policies.push(policy);
    }
    policies.sort_by(|a, b| a.operation_id.cmp(&b.operation_id));
}

fn middleware_symbol_matches(actual: &str, expected: &str) -> bool {
    actual == expected
        || actual
            .rsplit_once('.')
            .is_some_and(|(_, suffix)| suffix == expected)
}

fn joined_operation_path(base_path: &str, path: &str) -> String {
    let base = base_path.trim_end_matches('/');
    let path = path.trim_start_matches('/');
    match (base.is_empty() || base == "/", path.is_empty()) {
        (true, true) => "/".to_string(),
        (true, false) => format!("/{path}"),
        (false, true) => base.to_string(),
        (false, false) => format!("{base}/{path}"),
    }
}

impl TransformExec for RenameOperation {
    fn apply(&self, ir: &mut ApiGraph, _cx: &Cx) -> Result<(), CoreError> {
        let mut naming = crate::lifecycle::NamingOverrides::default();
        naming.operations.insert(self.from.clone(), self.to.clone());
        crate::lifecycle::apply_naming(ir, &naming)
    }
}

impl TransformExec for RenameType {
    fn apply(&self, ir: &mut ApiGraph, _cx: &Cx) -> Result<(), CoreError> {
        let mut naming = crate::lifecycle::NamingOverrides::default();
        naming.types.insert(self.from.clone(), self.to.clone());
        crate::lifecycle::apply_naming(ir, &naming)
    }
}

impl TransformExec for GroupOperations {
    fn apply(&self, ir: &mut ApiGraph, _cx: &Cx) -> Result<(), CoreError> {
        for op in &mut ir.operations {
            for rule in &self.rules {
                let matched = match rule {
                    GroupRule::PathPrefix { prefix, group } => {
                        if op.path.starts_with(prefix) {
                            op.group = Some(group.clone());
                            true
                        } else {
                            false
                        }
                    }
                    GroupRule::SourcePrefix { prefix, group } => {
                        if op.provenance.file.starts_with(prefix) {
                            op.group = Some(group.clone());
                            true
                        } else {
                            false
                        }
                    }
                    GroupRule::ExistingGroup { existing, group } => {
                        if op.group.as_deref() == Some(existing.as_str()) {
                            op.group = Some(group.clone());
                            true
                        } else {
                            false
                        }
                    }
                    GroupRule::Operation { id, group } => {
                        if op.id == *id {
                            op.group = Some(group.clone());
                            true
                        } else {
                            false
                        }
                    }
                };
                if matched {
                    break;
                }
            }
        }
        record_group_docs(self, ir)
    }
}

/// Write the described group prose onto the graph, in sorted order.
///
/// Validation is fail-closed on both sides of rule 3: a name that no operation carries is a
/// typo that would silently print nothing, and a name already described is a second source for
/// one fact. Neither is recoverable by picking a winner, so neither is recovered.
fn record_group_docs(transform: &GroupOperations, ir: &mut ApiGraph) -> Result<(), CoreError> {
    if transform.docs.is_empty() {
        return Ok(());
    }
    let groups: BTreeSet<&str> = ir
        .operations
        .iter()
        .filter_map(|op| op.group.as_deref())
        .collect();
    for doc in &transform.docs {
        if !groups.contains(doc.name.as_str()) {
            return Err(CoreError::Config {
                message: format!(
                    "GroupOperations describes group {:?}, which no operation belongs to",
                    doc.name
                ),
            });
        }
        if ir
            .group_docs
            .iter()
            .any(|existing| existing.name == doc.name)
        {
            return Err(CoreError::Config {
                message: format!("group {:?} is described twice", doc.name),
            });
        }
        ir.group_docs.push(doc.clone());
    }
    ir.group_docs.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(())
}

// ---------------------------------------------------------------------------------------------------
// Targets
// ---------------------------------------------------------------------------------------------------

fn apply_openapi_customizations(
    doc: &mut OpenApiDoc,
    patches: &[OpenApiSchemaPatch],
) -> Result<(), CoreError> {
    for patch in patches {
        apply_openapi_schema_patch(doc, patch)?;
    }
    Ok(())
}

fn apply_openapi_schema_patch(
    doc: &mut OpenApiDoc,
    patch: &OpenApiSchemaPatch,
) -> Result<(), CoreError> {
    // Read what the projection published for this name BEFORE taking the mutable borrow, so a miss
    // can say where the component went rather than only that it is gone. A patch is keyed by the
    // PUBLIC component name, and that name changes when a type's two directional contracts diverge —
    // the one case where "unknown schema" is a stale target rather than a typo.
    let split_into = directional_components(doc, &patch.schema);
    // Whether each patched field is an array, read before the mutable borrow: `uniqueItems` is a
    // keyword of arrays only.
    let arrays: Vec<bool> = patch
        .field_patches
        .iter()
        .map(|field_patch| {
            doc.components
                .schemas
                .iter()
                .find(|(name, _)| name == &patch.schema)
                .and_then(|(_, schema)| {
                    schema
                        .properties
                        .iter()
                        .find(|(field, _)| field == &field_patch.field)
                })
                .is_some_and(|(_, prop)| schema_is_array(doc, prop, 0))
        })
        .collect();
    let Some((_, schema)) = doc
        .components
        .schemas
        .iter_mut()
        .find(|(name, _)| name == &patch.schema)
    else {
        return Err(CoreError::Config {
            message: if split_into.is_empty() {
                format!(
                    "OpenAPI schema patch references unknown schema {:?}",
                    patch.schema
                )
            } else {
                format!(
                    "OpenAPI schema patch references unknown schema {:?}: its input and output \
                     contracts differ, so it is published as {} — patch the direction the change \
                     belongs to",
                    patch.schema,
                    split_into.join(" and ")
                )
            },
        });
    };
    for (field_patch, is_array) in patch.field_patches.iter().zip(arrays) {
        apply_openapi_field_patch(&patch.schema, schema, field_patch, is_array)?;
    }
    Ok(())
}

/// Whether a published schema holds an array: `type: array`, a `$ref` to a component that does,
/// or a `oneOf` whose every variant but `null` does (the nullable-`$ref` form included). `depth`
/// bounds a chain of references that loops.
fn schema_is_array(doc: &OpenApiDoc, schema: &SchemaObject, depth: usize) -> bool {
    if depth > doc.components.schemas.len() {
        return false;
    }
    if let Some(name) = &schema.schema_ref {
        return doc
            .components
            .schemas
            .iter()
            .find(|(component, _)| component == name)
            .is_some_and(|(_, target)| schema_is_array(doc, target, depth + 1));
    }
    if !schema.one_of.is_empty() {
        let mut variants = schema
            .one_of
            .iter()
            .filter(|variant| variant.type_name.as_deref() != Some("null"))
            .peekable();
        return variants.peek().is_some()
            && variants.all(|variant| schema_is_array(doc, variant, depth + 1));
    }
    schema.type_name.as_deref() == Some("array")
}

/// The directional components the document carries in place of `name`, or empty when `name` was never
/// split — an ordinary typo, which the caller reports as one.
fn directional_components(doc: &OpenApiDoc, name: &str) -> Vec<String> {
    crate::graph::projection::directional_names(name)
        .into_iter()
        .filter(|candidate| {
            doc.components
                .schemas
                .iter()
                .any(|(existing, _)| existing == candidate)
        })
        .map(|candidate| format!("{candidate:?}"))
        .collect()
}

/// `is_array` says whether the field holds an array ([`schema_is_array`]), the only kind of value
/// `uniqueItems` constrains.
fn apply_openapi_field_patch(
    schema_name: &str,
    schema: &mut SchemaObject,
    patch: &OpenApiFieldPatch,
    is_array: bool,
) -> Result<(), CoreError> {
    let Some((_, prop)) = schema
        .properties
        .iter_mut()
        .find(|(field, _)| field == &patch.field)
    else {
        return Err(CoreError::Config {
            message: format!(
                "OpenAPI schema patch references unknown field {schema_name}.{}",
                patch.field
            ),
        });
    };
    // `multipleOf` must be a number strictly greater than 0, and `uniqueItems` is a keyword of
    // arrays: anything else would publish a keyword no validator can read.
    if let Some(value) = &patch.constraints.multiple_of {
        if !value
            .parse::<f64>()
            .is_ok_and(|divisor| divisor.is_finite() && divisor > 0.0)
        {
            return Err(CoreError::Config {
                message: format!(
                    "OpenAPI schema patch sets multipleOf {value:?} on {schema_name}.{}: \
                     multipleOf must be a number greater than 0",
                    patch.field
                ),
            });
        }
    }
    if patch.constraints.unique_items && !is_array {
        return Err(CoreError::Config {
            message: format!(
                "OpenAPI schema patch sets uniqueItems on {schema_name}.{}, which is not an array",
                patch.field
            ),
        });
    }

    if let Some(value) = patch.constraints.min_length {
        prop.min_length = Some(value);
    }
    if let Some(value) = patch.constraints.max_length {
        prop.max_length = Some(value);
    }
    if let Some(value) = patch.constraints.min_items {
        prop.min_items = Some(value);
    }
    if let Some(value) = patch.constraints.max_items {
        prop.max_items = Some(value);
    }
    if let Some(value) = patch.constraints.min_properties {
        prop.min_properties = Some(value);
    }
    if let Some(value) = patch.constraints.max_properties {
        prop.max_properties = Some(value);
    }
    if let Some(value) = &patch.constraints.minimum {
        prop.minimum = Some(value.clone());
    }
    if let Some(value) = &patch.constraints.maximum {
        prop.maximum = Some(value.clone());
    }
    if let Some(value) = &patch.constraints.exclusive_minimum {
        prop.exclusive_minimum = Some(value.clone());
    }
    if let Some(value) = &patch.constraints.exclusive_maximum {
        prop.exclusive_maximum = Some(value.clone());
    }
    if let Some(value) = &patch.constraints.multiple_of {
        prop.multiple_of = Some(value.clone());
    }
    if patch.constraints.unique_items {
        prop.unique_items = true;
    }
    if let Some(value) = &patch.constraints.pattern {
        prop.pattern = Some(value.clone());
    }
    if let Some(value) = &patch.description {
        prop.description = Some(value.clone());
    }
    if !patch.constraints.enum_values.is_empty() {
        prop.enum_values = Some(patch.constraints.enum_values.clone());
    }
    if let Some(value) = &patch.default {
        prop.default_value = Some(value.clone());
    }
    if let Some(value) = &patch.example {
        prop.example = Some(value.clone());
    }
    for extension in &patch.extensions {
        if let Some(existing) = prop
            .extensions
            .iter_mut()
            .find(|existing| existing.name == extension.name)
        {
            *existing = extension.clone();
        } else {
            prop.extensions.push(extension.clone());
        }
    }
    prop.extensions.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(())
}

impl TargetExec for OpenApi31 {
    fn generate(
        &self,
        ir: &ApiGraph,
        out: &mut Artifacts,
        _cx: &Cx,
        _store: Option<&Store>,
    ) -> Result<(), CoreError> {
        if self.path.is_empty() {
            return Err(CoreError::Config {
                message: "OpenApi31 target has no output path — call .to(\"openapi.yaml\")"
                    .to_string(),
            });
        }
        // Pass the graph's security schemes straight to the existing lowering (the single source of
        // truth — an `ApplySecurity` transform set them); never a re-implementation (AGENTS.md rule 3).
        let mut doc = crate::lower::build_openapi_doc(ir, &ir.title, &ir.base_path, &ir.security)?;
        apply_openapi_customizations(&mut doc, &self.schema_patches)?;
        out.create(self.path.clone(), crate::lower::write_openapi_yaml(&doc))?;
        Ok(())
    }

    /// The OpenAPI artifact path is a loop-safety anchor (a re-run must not ingest the document it
    /// wrote — although it is YAML not Go, declaring it keeps the pipeline's exclusion complete).
    fn output_anchors(&self) -> Vec<String> {
        if self.path.is_empty() {
            Vec::new()
        } else {
            vec![self.path.clone()]
        }
    }

    fn readiness_targets(&self) -> Vec<ReadinessTarget> {
        if self.path.is_empty() {
            Vec::new()
        } else {
            vec![ReadinessTarget::new(
                ReadinessKind::OpenApi,
                self.path.clone(),
            )]
        }
    }
}

impl TargetExec for OpenApi31Json {
    fn generate(
        &self,
        ir: &ApiGraph,
        out: &mut Artifacts,
        _cx: &Cx,
        _store: Option<&Store>,
    ) -> Result<(), CoreError> {
        if self.path.is_empty() {
            return Err(CoreError::Config {
                message: "OpenApi31Json target has no output path — call .to(\"openapi.json\")"
                    .to_string(),
            });
        }
        let mut doc = crate::lower::build_openapi_doc(ir, &ir.title, &ir.base_path, &ir.security)?;
        apply_openapi_customizations(&mut doc, &self.schema_patches)?;
        out.create(self.path.clone(), crate::lower::write_openapi_json(&doc)?)?;
        Ok(())
    }

    fn output_anchors(&self) -> Vec<String> {
        if self.path.is_empty() {
            Vec::new()
        } else {
            vec![self.path.clone()]
        }
    }

    fn readiness_targets(&self) -> Vec<ReadinessTarget> {
        if self.path.is_empty() {
            Vec::new()
        } else {
            vec![ReadinessTarget::new(
                ReadinessKind::OpenApi,
                self.path.clone(),
            )]
        }
    }
}

impl TargetExec for StaticFiles {
    fn generate(
        &self,
        _ir: &ApiGraph,
        out: &mut Artifacts,
        cx: &Cx,
        _store: Option<&Store>,
    ) -> Result<(), CoreError> {
        let (source_root, files) = self.static_source_files(cx)?;
        let to_dir = validate_static_dir("output dir", &self.to_dir)?;
        for rel in files {
            let source_path = source_root.join(&rel);
            let text = std::fs::read_to_string(&source_path).map_err(|err| CoreError::Io {
                message: format!(
                    "failed to read static file {}: {err}",
                    source_path.display()
                ),
            })?;
            out.create(format!("{to_dir}/{rel}"), text)?;
        }
        Ok(())
    }

    fn output_anchors(&self) -> Vec<String> {
        if self.to_dir.is_empty() {
            return Vec::new();
        }

        let to_dir = self.to_dir.trim_end_matches('/');
        let mut anchors: Vec<String> = self
            .includes
            .iter()
            .map(|include| {
                let rel = include.trim_end_matches("/**").trim_end_matches('/');
                format!("{to_dir}/{rel}")
            })
            .collect();
        anchors.sort();
        anchors.dedup();
        anchors.retain(|anchor| !anchor.ends_with('/'));
        anchors
    }
}

impl StaticFilesSources for StaticFiles {
    fn static_source_files(&self, cx: &Cx) -> Result<(std::path::PathBuf, Vec<String>), CoreError> {
        let from_dir = validate_static_dir("source dir", &self.from_dir)?;
        validate_static_dir("output dir", &self.to_dir)?;

        let source_root = cx.project_root.join(from_dir);
        let mut files = Vec::new();
        for include in &self.includes {
            collect_static_include(&source_root, include, &mut files)?;
        }
        files.sort();
        files.dedup();
        Ok((source_root, files))
    }
}

fn generate_gosdk(
    target: &GoSdk,
    ir: &ApiGraph,
    out: &mut Artifacts,
    cx: &Cx,
    store: Option<&Store>,
    gofmt_nanos: Option<&AtomicU64>,
) -> Result<(), CoreError> {
    if target.module.is_empty() {
        return Err(CoreError::Config {
            message: "GoSdk target has no module — call .module(\"example.com/acme/sdk\")"
                .to_string(),
        });
    }
    if target.dir.is_empty() {
        return Err(CoreError::Config {
            message: "GoSdk target has no output dir — call .to(\"sdk\")".to_string(),
        });
    }
    if target.go_version.trim().is_empty() || target.go_version.chars().any(char::is_whitespace) {
        return Err(CoreError::Config {
            message: "GoSdk go_version must be a non-empty Go version without whitespace"
                .to_string(),
        });
    }
    if let Some(cli) = &target.cli {
        validate_gosdk_cli(cli)?;
    }
    let projected = crate::graph::projection::for_generation(ir)?;
    let ir = &*projected;
    // Derive the package from the module path (the single source of truth) and generate via the
    // existing deterministic SDK generator — never a re-implementation (AGENTS.md rules 2 & 3).
    let package = sdk_package(&target.module)?;
    let model = SdkModel::build(ir, &package, &ir.base_path, &target.layout)?;
    // The SDK bundle, the contract test and the generated CLI are three `gofmt` runs of ONE
    // generation. They share one formatter so the record this target writes back is everything
    // the target used, not whichever of the three happened to finish last.
    let mut formatter = crate::gosdk::Formatter::open_for_project(&cx.project_root, store)?;
    let files = crate::gosdk::generate_files_with_layout(
        ir,
        &model.package,
        &model.base_path,
        &target.layout,
        &mut formatter,
    )?;
    write_sdk_files(out, &target.dir, files)?;
    if target.contract_tests {
        // The suite is planned from the SAME projected graph the SDK was emitted from, so the
        // assertions and the client can never describe two different contracts.
        let plan = crate::verify::plan_contract_tests(ir)?;
        if let Some(file) =
            crate::gosdk::generate_contract_test(ir, &model.package, &plan, &mut formatter)?
        {
            out.create(
                format!("{}/{}", target.dir.trim_end_matches('/'), file.name),
                file.contents,
            )?;
        }
    }
    write_sdk_docs(out, SiblingSdk::Go(target), ir, &target.docs)?;
    if let Some(cli) = &target.cli {
        let cli_files =
            crate::gosdk::generate_cli(ir, &target.module, &model.package, cli, &mut formatter)?;
        for file in cli_files {
            out.create(
                format!("{}/{}", target.dir.trim_end_matches('/'), file.name),
                file.contents,
            )?;
        }
    }
    let gofmt_elapsed = formatter.finish_timed();
    if let Some(acc) = gofmt_nanos {
        let nanos = u64::try_from(gofmt_elapsed.as_nanos()).unwrap_or(u64::MAX);
        acc.fetch_add(nanos, Ordering::Relaxed);
    }
    if target.package_metadata {
        out.create(
            format!("{}/go.mod", target.dir.trim_end_matches('/')),
            format!("module {}\n\ngo {}\n", target.module, target.go_version),
        )?;
        out.create(
            format!("{}/PUBLISHING.md", target.dir.trim_end_matches('/')),
            publishing_recipe("Go", &target.module, &target.package_info)?,
        )?;
    }
    Ok(())
}

impl TargetExec for GoSdk {
    fn generate(
        &self,
        ir: &ApiGraph,
        out: &mut Artifacts,
        cx: &Cx,
        store: Option<&Store>,
    ) -> Result<(), CoreError> {
        generate_gosdk(self, ir, out, cx, store, None)
    }

    /// The SDK output directory is the critical loop-safety anchor: the generated `*.go` files form a
    /// Go package inside the analyzed module, so without excluding this dir the source would re-ingest
    /// them and duplicate every schema (the contamination `crate::lifecycle::exclude_output_paths`
    /// prevents on the host path).
    fn output_anchors(&self) -> Vec<String> {
        if self.dir.is_empty() {
            Vec::new()
        } else {
            vec![self.dir.trim_end_matches('/').to_string()]
        }
    }

    fn readiness_targets(&self) -> Vec<ReadinessTarget> {
        if self.dir.is_empty() {
            Vec::new()
        } else {
            vec![ReadinessTarget::new(
                ReadinessKind::Go,
                self.dir.trim_end_matches('/'),
            )]
        }
    }

    fn contract_test_suites(&self, ir: &ApiGraph) -> Result<Vec<ContractTestSuite>, CoreError> {
        if !self.contract_tests || self.dir.is_empty() || self.module.is_empty() {
            return Ok(Vec::new());
        }
        let projected = crate::graph::projection::for_generation(ir)?;
        let plan = crate::verify::plan_contract_tests(&projected)?;
        if plan.is_empty() {
            return Ok(Vec::new());
        }
        let dir = self.dir.trim_end_matches('/');
        Ok(vec![ContractTestSuite {
            language: ContractTestLanguage::Go,
            output_path: dir.to_string(),
            package: sdk_package(&self.module)?,
            test_file: format!("{dir}/{}", crate::gosdk::CONTRACT_TEST_FILE),
            cases: plan.len(),
            refused: plan.refused.len(),
            go_verification: Some(GoVerificationModule {
                module: self.module.clone(),
                go_version: self.go_version.clone(),
                package_metadata: self.package_metadata,
            }),
        }])
    }
}

impl TargetExec for PySdk {
    fn generate(
        &self,
        ir: &ApiGraph,
        out: &mut Artifacts,
        _cx: &Cx,
        _store: Option<&Store>,
    ) -> Result<(), CoreError> {
        if self.module.is_empty() {
            return Err(CoreError::Config {
                message: "PySdk target has no module — call .module(\"example.com/acme/sdk\")"
                    .to_string(),
            });
        }
        if self.dir.is_empty() {
            return Err(CoreError::Config {
                message: "PySdk target has no output dir — call .to(\"sdk\")".to_string(),
            });
        }
        if let Some(cli) = &self.cli {
            validate_pysdk_cli(cli, self.package_metadata)?;
        }
        let projected = crate::graph::projection::for_generation(ir)?;
        let ir = &*projected;
        // Derive the package from the module path via the SAME single source of truth GoSdk uses, and
        // generate via the existing deterministic Python SDK generator — never a re-derivation, never
        // a fallback (AGENTS.md rules 2 & 3). `ir.base_path` is the same single source of truth the
        // OpenAPI lowering reads (rule 3/4 — never re-derived).
        let package = sdk_package(&self.module)?;
        let model = SdkModel::build(ir, &package, &ir.base_path, &self.layout)?;
        let mut files = crate::pysdk::generate_files_with_options(
            ir,
            &model.package,
            &model.base_path,
            &self.layout,
            self.model_style,
        )?;
        append_python_root_exports(&mut files, &self.root_exports)?;
        // The generated CLI is a SUBPACKAGE, so it has to be in `files` before `pyproject.toml` is
        // rendered: `pyproject_packages` discovers a package from the `__init__.py` files it finds
        // here, and a wheel that omits `cli/` would ship a `[project.scripts]` entry point with no
        // module behind it.
        if let Some(cli) = &self.cli {
            files.extend(crate::pysdk::generate_cli(
                ir,
                &model.package,
                &self.layout,
                self.model_style,
                cli,
            )?);
        }
        if self.package_metadata {
            let dist_name = self.package_info.resolved_name(&model.package)?;
            files.push(super::bundle::SdkFile {
                name: "pyproject.toml".to_string(),
                contents: pyproject_toml(
                    &model.package,
                    &dist_name,
                    &self.package_info,
                    self.model_style,
                    &files,
                    self.cli.as_ref(),
                )?,
            });
            files.push(super::bundle::SdkFile {
                name: "PUBLISHING.md".to_string(),
                contents: publishing_recipe("Python", &dist_name, &self.package_info)?,
            });
            files.sort_by(|a, b| a.name.cmp(&b.name));
        }
        write_sdk_files(out, &self.dir, files)?;
        if self.contract_tests {
            let plan = crate::verify::plan_contract_tests(ir)?;
            if let Some(text) =
                crate::pysdk::generate_contract_test(ir, &self.layout, self.model_style, &plan)?
            {
                out.create(
                    format!(
                        "{}/{}",
                        self.dir.trim_end_matches('/'),
                        crate::pysdk::CONTRACT_TEST_FILE
                    ),
                    text,
                )?;
            }
        }
        write_sdk_docs(out, SiblingSdk::Python(self), ir, &self.docs)?;
        Ok(())
    }

    /// The SDK output directory is the critical loop-safety anchor: the generated `*.py` files form a
    /// Python package inside the analyzed source tree, so without excluding this dir the source would
    /// re-ingest them and duplicate every schema (the contamination
    /// `crate::lifecycle::exclude_output_paths` prevents on the host path, T-03-02-02).
    fn output_anchors(&self) -> Vec<String> {
        if self.dir.is_empty() {
            Vec::new()
        } else {
            vec![self.dir.trim_end_matches('/').to_string()]
        }
    }

    fn readiness_targets(&self) -> Vec<ReadinessTarget> {
        if self.dir.is_empty() {
            Vec::new()
        } else {
            vec![ReadinessTarget::new(
                ReadinessKind::Python,
                self.dir.trim_end_matches('/'),
            )]
        }
    }

    fn contract_test_suites(&self, ir: &ApiGraph) -> Result<Vec<ContractTestSuite>, CoreError> {
        if !self.contract_tests || self.dir.is_empty() || self.module.is_empty() {
            return Ok(Vec::new());
        }
        let projected = crate::graph::projection::for_generation(ir)?;
        let plan = crate::verify::plan_contract_tests(&projected)?;
        if plan.is_empty() {
            return Ok(Vec::new());
        }
        let dir = self.dir.trim_end_matches('/');
        Ok(vec![ContractTestSuite {
            language: ContractTestLanguage::Python,
            output_path: dir.to_string(),
            package: sdk_package(&self.module)?,
            test_file: format!("{dir}/{}", crate::pysdk::CONTRACT_TEST_FILE),
            cases: plan.len(),
            refused: plan.refused.len(),
            go_verification: None,
        }])
    }
}

fn append_python_root_exports(
    files: &mut [super::bundle::SdkFile],
    exports: &[(String, String)],
) -> Result<(), CoreError> {
    if exports.is_empty() {
        return Ok(());
    }

    let mut grouped: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (module, symbol) in exports {
        if !is_python_module(module) {
            return Err(CoreError::Config {
                message: format!("Python SDK root export has invalid module {module:?}"),
            });
        }
        if !is_python_identifier(symbol) {
            return Err(CoreError::Config {
                message: format!("Python SDK root export has invalid symbol {symbol:?}"),
            });
        }
        grouped
            .entry(module.clone())
            .or_default()
            .insert(symbol.clone());
    }

    let init = files
        .iter_mut()
        .find(|file| file.name == "__init__.py")
        .ok_or_else(|| CoreError::SdkGen {
            message: "Python SDK did not emit __init__.py".to_string(),
        })?;
    let mut symbols = BTreeSet::new();
    for module_symbols in grouped.values() {
        for symbol in module_symbols {
            if !symbols.insert(symbol.clone()) {
                return Err(CoreError::Config {
                    message: format!(
                        "Python SDK root export symbol {symbol:?} is configured from multiple modules"
                    ),
                });
            }
            if init.contents.contains(&format!("    \"{symbol}\",")) {
                return Err(CoreError::Config {
                    message: format!(
                        "Python SDK root export symbol {symbol:?} collides with a generated export"
                    ),
                });
            }
        }
    }

    init.contents.push('\n');
    for (module, module_symbols) in &grouped {
        let _ = std::fmt::Write::write_fmt(
            &mut init.contents,
            format_args!("from .{module} import (\n"),
        );
        for symbol in module_symbols {
            let _ = std::fmt::Write::write_fmt(&mut init.contents, format_args!("    {symbol},\n"));
        }
        init.contents.push_str(")\n");
    }
    init.contents.push_str("\n__all__.extend([\n");
    for symbol in symbols {
        let _ = std::fmt::Write::write_fmt(&mut init.contents, format_args!("    \"{symbol}\",\n"));
    }
    init.contents.push_str("])\n");
    Ok(())
}

fn is_python_module(module: &str) -> bool {
    !module.is_empty() && module.split('.').all(is_python_identifier)
}

fn is_python_identifier(value: &str) -> bool {
    let mut chars = value.chars();
    chars
        .next()
        .is_some_and(|first| first == '_' || first.is_ascii_alphabetic())
        && chars.all(|ch| ch == '_' || ch.is_ascii_alphanumeric())
        && !matches!(
            value,
            "False"
                | "None"
                | "True"
                | "and"
                | "as"
                | "assert"
                | "async"
                | "await"
                | "break"
                | "class"
                | "continue"
                | "def"
                | "del"
                | "elif"
                | "else"
                | "except"
                | "finally"
                | "for"
                | "from"
                | "global"
                | "if"
                | "import"
                | "in"
                | "is"
                | "lambda"
                | "nonlocal"
                | "not"
                | "or"
                | "pass"
                | "raise"
                | "return"
                | "try"
                | "while"
                | "with"
                | "yield"
        )
}

impl TargetExec for TsSdk {
    fn generate(
        &self,
        ir: &ApiGraph,
        out: &mut Artifacts,
        _cx: &Cx,
        _store: Option<&Store>,
    ) -> Result<(), CoreError> {
        if self.module.is_empty() {
            return Err(CoreError::Config {
                message: "TsSdk target has no module — call .module(\"example.com/acme/sdk\")"
                    .to_string(),
            });
        }
        if self.dir.is_empty() {
            return Err(CoreError::Config {
                message: "TsSdk target has no output dir — call .to(\"sdk\")".to_string(),
            });
        }
        let projected = crate::graph::projection::for_generation(ir)?;
        let ir = &*projected;
        // Derive the package from the module path via the SAME single source of truth GoSdk/PySdk use,
        // and generate via the existing deterministic TypeScript SDK generator — never a re-derivation,
        // never a fallback (AGENTS.md rules 2 & 3). `ir.base_path` is the same single source of truth
        // the OpenAPI lowering reads (rule 3/4 — never re-derived).
        let package = sdk_package(&self.module)?;
        let model = SdkModel::build(ir, &package, &ir.base_path, &self.layout)?;
        let mut files = crate::tssdk::generate_files_with_layout(
            ir,
            &model.package,
            &model.base_path,
            &self.layout,
        )?;
        if self.effective_package_metadata() {
            files.retain(|file| {
                file.name != "package.json"
                    && file.name != "PUBLISHING.md"
                    && file.name != "tsconfig.json"
            });
            let package_name = self.package_info.resolved_name(&package)?;
            files.push(super::bundle::SdkFile {
                name: "package.json".to_string(),
                contents: ts_package_json(&package_name, &self.package_info)?,
            });
            files.push(super::bundle::SdkFile {
                name: "PUBLISHING.md".to_string(),
                contents: publishing_recipe("TypeScript", &package_name, &self.package_info)?,
            });
            files.push(super::bundle::SdkFile {
                name: "tsconfig.json".to_string(),
                contents: crate::tssdk::emit_package_tsconfig(),
            });
            files.sort_by(|a, b| a.name.cmp(&b.name));
        } else {
            files.retain(|file| {
                file.name != "package.json"
                    && file.name != "PUBLISHING.md"
                    && file.name != "tsconfig.json"
            });
        }
        write_sdk_files(out, &self.dir, files)?;
        if self.contract_tests {
            let plan = crate::verify::plan_contract_tests(ir)?;
            if let Some(text) = crate::tssdk::generate_contract_test(ir, &plan)? {
                out.create(
                    format!(
                        "{}/{}",
                        self.dir.trim_end_matches('/'),
                        crate::tssdk::CONTRACT_TEST_FILE
                    ),
                    text,
                )?;
            }
        }
        write_sdk_docs(out, SiblingSdk::TypeScript(self), ir, &self.docs)?;
        Ok(())
    }

    /// The SDK output directory is the critical loop-safety anchor: the generated `*.ts` files form a
    /// TypeScript package inside the analyzed source tree, so without excluding this dir the source
    /// would re-ingest them and duplicate every schema (the contamination
    /// `crate::lifecycle::exclude_output_paths` prevents on the host path, T-05-02-03).
    fn output_anchors(&self) -> Vec<String> {
        if self.dir.is_empty() {
            Vec::new()
        } else {
            vec![self.dir.trim_end_matches('/').to_string()]
        }
    }

    fn readiness_targets(&self) -> Vec<ReadinessTarget> {
        if self.dir.is_empty() {
            Vec::new()
        } else {
            vec![ReadinessTarget::new(
                ReadinessKind::TypeScript,
                self.dir.trim_end_matches('/'),
            )]
        }
    }

    fn contract_test_suites(&self, ir: &ApiGraph) -> Result<Vec<ContractTestSuite>, CoreError> {
        if !self.contract_tests || self.dir.is_empty() || self.module.is_empty() {
            return Ok(Vec::new());
        }
        let projected = crate::graph::projection::for_generation(ir)?;
        let plan = crate::verify::plan_contract_tests(&projected)?;
        if plan.is_empty() {
            return Ok(Vec::new());
        }
        let dir = self.dir.trim_end_matches('/');
        Ok(vec![ContractTestSuite {
            language: ContractTestLanguage::TypeScript,
            output_path: dir.to_string(),
            package: sdk_package(&self.module)?,
            test_file: format!("{dir}/{}", crate::tssdk::CONTRACT_TEST_FILE),
            cases: plan.len(),
            refused: plan.refused.len(),
            go_verification: None,
        }])
    }
}

impl TargetExec for RustModels {
    fn generate(
        &self,
        ir: &ApiGraph,
        out: &mut Artifacts,
        _cx: &Cx,
        _store: Option<&Store>,
    ) -> Result<(), CoreError> {
        if self.dir().is_empty() {
            return Err(CoreError::Config {
                message: "RustModels target has no output dir — call .to(\"src/models\")"
                    .to_string(),
            });
        }
        // Presence and nullability are read from the directions the WHOLE graph reaches each schema
        // from, so the projection runs before the selection, never on a graph the selection cut.
        let projected = crate::graph::projection::for_generation(ir)?;
        let ir = &*projected;
        let selected = rust_models_selection(self, ir)?;
        let files = crate::rustmodels::generate_files(ir, &selected, self.file_layout())?;
        write_sdk_files(out, self.dir(), files)
    }

    /// The module tree may sit inside an analyzed source tree, so it is a loop-safety anchor like
    /// every other generated directory.
    fn output_anchors(&self) -> Vec<String> {
        if self.dir().is_empty() {
            Vec::new()
        } else {
            vec![self.dir().trim_end_matches('/').to_string()]
        }
    }
}

/// The schema ids a `RustModels` declaration emits: every schema with `all_models`, otherwise the
/// schemas its model roots reach.
///
/// # Errors
///
/// Returns [`CoreError::Config`] when the declaration names no root and does not ask for every
/// model, sets both, or names a root that matches no schema or several.
fn rust_models_selection<'g>(
    target: &RustModels,
    ir: &'g ApiGraph,
) -> Result<BTreeSet<&'g str>, CoreError> {
    match (target.emits_all_models(), target.model_roots()) {
        (true, []) => Ok(ir.schemas.iter().map(|schema| schema.id.as_str()).collect()),
        (true, [root, ..]) => Err(CoreError::Config {
            message: format!(
                "RustModels emits every model with `all_models()`, so its model root {root:?} has \
                 no effect; remove one of them"
            ),
        }),
        (false, []) => Err(CoreError::Config {
            message: "RustModels selects no models — name each root with \
                      .model_root(\"<schema id or type name>\"), or emit every model with \
                      .all_models()"
                .to_string(),
        }),
        (false, roots) => crate::graph::exclusion::schemas_rooted_at(ir, roots, "RustModels"),
    }
}

// ---------------------------------------------------------------------------------------------------
// PostProcess
// ---------------------------------------------------------------------------------------------------

impl PostExec for FormatCommand {
    fn run(&self, out: &mut Artifacts, cx: &Cx) -> Result<(), CoreError> {
        let temp = create_unique_postprocess_dir(&cx.project_root)?;
        let result = self.run_in_temp(out, &temp);
        let cleanup = std::fs::remove_dir_all(&temp);
        match (result, cleanup) {
            (Err(err), _) => Err(err),
            (Ok(()), Err(err)) => Err(CoreError::Io {
                message: format!(
                    "failed to remove post-write temp dir {}: {err}",
                    temp.display()
                ),
            }),
            (Ok(()), Ok(())) => Ok(()),
        }
    }
}

impl FormatCommandRun for FormatCommand {
    fn run_in_temp(&self, out: &mut Artifacts, temp: &Path) -> Result<(), CoreError> {
        let artifact_paths: BTreeSet<String> = out
            .files()
            .iter()
            .map(|artifact| artifact.path.clone())
            .collect();
        for artifact in out.files() {
            let path = temp_artifact_path(temp, &artifact.path)?;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|err| CoreError::Io {
                    message: format!("failed to create {}: {err}", parent.display()),
                })?;
            }
            std::fs::write(&path, &artifact.text).map_err(|err| CoreError::Io {
                message: format!("failed to write {}: {err}", path.display()),
            })?;
        }

        let output = Command::new(&self.program)
            .args(&self.args)
            .current_dir(temp)
            .output()
            .map_err(|err| CoreError::Config {
                message: format!("failed to run post-write command '{}': {err}", self.program),
            })?;
        if !output.status.success() {
            return Err(CoreError::Config {
                message: format!(
                    "post-write command '{}' exited with status {:?}:\n{}",
                    self.program,
                    output.status.code(),
                    String::from_utf8_lossy(&output.stderr)
                ),
            });
        }

        let temp_paths = collect_temp_files(temp)?;
        for path in &temp_paths {
            if !artifact_paths.contains(path) {
                return Err(CoreError::Config {
                    message: format!(
                        "post-write command '{}' created undeclared artifact '{}'",
                        self.program, path
                    ),
                });
            }
        }
        for artifact_path in artifact_paths {
            let path = temp_artifact_path(temp, &artifact_path)?;
            let text = std::fs::read_to_string(&path).map_err(|err| CoreError::Config {
                message: format!(
                    "post-write command '{}' removed or invalidated {}: {err}",
                    self.program,
                    path.display()
                ),
            })?;
            out.rewrite(artifact_path, |_| text)?;
        }
        Ok(())
    }
}

static POSTPROCESS_DIR_SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn create_unique_postprocess_dir(project_root: &Path) -> Result<PathBuf, CoreError> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|err| CoreError::Io {
            message: format!("system clock before Unix epoch: {err}"),
        })?
        .as_nanos();
    let project = project_root
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("project");
    for _ in 0..128 {
        let sequence = POSTPROCESS_DIR_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let candidate = std::env::temp_dir().join(format!(
            "gnr8-post-write-{project}-{}-{nanos}-{sequence}",
            std::process::id()
        ));
        match std::fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => {
                return Err(CoreError::Io {
                    message: format!(
                        "failed to create post-write temp dir {}: {err}",
                        candidate.display()
                    ),
                });
            }
        }
    }
    Err(CoreError::Io {
        message: "failed to allocate a unique post-write temp directory after 128 attempts"
            .to_string(),
    })
}

fn temp_artifact_path(root: &Path, rel: &str) -> Result<PathBuf, CoreError> {
    let path = Path::new(rel);
    if rel.is_empty() || path.is_absolute() {
        return Err(CoreError::Io {
            message: format!("unsafe generated artifact path '{rel}'"),
        });
    }
    let mut out = root.to_path_buf();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            _ => {
                return Err(CoreError::Io {
                    message: format!("unsafe generated artifact path '{rel}'"),
                });
            }
        }
    }
    Ok(out)
}

fn collect_temp_files(root: &Path) -> Result<BTreeSet<String>, CoreError> {
    let mut out = BTreeSet::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).map_err(|err| CoreError::Io {
            message: format!(
                "failed to read post-write temp dir {}: {err}",
                dir.display()
            ),
        })? {
            let entry = entry.map_err(|err| CoreError::Io {
                message: format!(
                    "failed to read post-write temp dir {}: {err}",
                    dir.display()
                ),
            })?;
            let path = entry.path();
            let kind = entry.file_type().map_err(|err| CoreError::Io {
                message: format!(
                    "failed to inspect post-write temp file {}: {err}",
                    path.display()
                ),
            })?;
            if kind.is_dir() {
                stack.push(path);
            } else if kind.is_file() {
                let rel = path
                    .strip_prefix(root)
                    .map_err(|err| CoreError::Io {
                        message: format!("failed to relativize post-write temp file: {err}"),
                    })?
                    .components()
                    .map(|component| component.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/");
                out.insert(rel);
            }
        }
    }
    Ok(out)
}

/// The "Code generated by gnr8" banner line prepended to every generated `.go` file.
const GENERATED_HEADER: &str = "// Code generated by gnr8. DO NOT EDIT.";

impl PostExec for Header {
    fn run(&self, out: &mut Artifacts, _cx: &Cx) -> Result<(), CoreError> {
        // Collect the rewrites first (we can't mutate while iterating `files()`), then re-write each
        // through explicit artifact ownership so the set stays sorted (a rewrite of an existing path replaces
        // it in place). Only `.go` files get the header; the prepend is idempotent.
        let rewrites: Vec<(String, String)> = out
            .files()
            .iter()
            .filter(|a| is_go_file(&a.path))
            .filter(|a| !a.text.starts_with(GENERATED_HEADER))
            .map(|a| (a.path.clone(), format!("{GENERATED_HEADER}\n{}", a.text)))
            .collect();
        for (path, text) in rewrites {
            out.rewrite(path, |_| text)?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------------------------------

/// Whether a project-relative artifact `path` is a Go source file (its extension is `go`,
/// case-insensitively) — used to scope the generated-code header to `.go` files only.
fn is_go_file(path: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("go"))
}

/// Derive the generated SDK's Go package name from a module path — the LAST path segment, sanitized
/// to a valid Go package identifier.
///
/// A single deterministic transform the `GoSdk` target owns: keep ASCII letters/digits lower-cased,
/// drop every separator, trim a leading digit run so the identifier starts with a letter. NOT a
/// fallback — exactly one path; the only branch is input validation.
///
/// # Errors
///
/// Returns [`CoreError::Config`] if `module`'s last segment yields no valid Go identifier (no ASCII
/// letter to anchor it).
pub(crate) fn sdk_package(module: &str) -> Result<String, CoreError> {
    let last = module.rsplit('/').next().unwrap_or("");
    let kept: String = last
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let pkg = kept.trim_start_matches(|c: char| c.is_ascii_digit());
    if pkg.is_empty() {
        return Err(CoreError::Config {
            message: format!(
                "GoSdk module {module:?} has no last path segment that forms a valid Go package \
                 identifier (need at least one ASCII letter, e.g. \"example.com/acme/sdk\")"
            ),
        });
    }
    Ok(pkg.to_string())
}

/// Validate a generated-CLI program name.
///
/// `program` must be non-empty, must not begin with `-`, must spell a command name out of ASCII
/// letters, digits, `-`, `_` or `.`, and must contain at least one alphanumeric. The name is emitted
/// verbatim — Python `argparse(prog=...)` / `[project.scripts]`, Go `cmd/<program>/main.go` — so
/// the characters of `program` itself are what has to hold. Checking `kebab(program)` would check
/// a value that is `[a-z0-9-]` by construction, which is no check at all.
fn validate_cli_program(target: &str, program: &str) -> Result<(), CoreError> {
    if program.is_empty() {
        return Err(CoreError::Config {
            message: format!(
                "{target}::cli program name must be non-empty — call .cli(\"bookstore\") with a usable command name"
            ),
        });
    }
    if program.starts_with('-') {
        return Err(CoreError::Config {
            message: format!("{target}::cli program name {program:?} must not begin with '-'"),
        });
    }
    let spellable = program
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.');
    if !spellable || kebab(program).is_empty() {
        return Err(CoreError::Config {
            message: format!(
                "{target}::cli program name {program:?} is not a usable command name (need ASCII letters, digits, '-', '_' or '.', with at least one letter or digit)"
            ),
        });
    }
    Ok(())
}

/// Validate a generated-CLI program name and its packaging constraint.
///
/// Combining `.cli(...)` with `.source_only()` / `.package_metadata(false)` is a contradiction:
/// without `pyproject.toml` there is nowhere for `[project.scripts]` to go.
fn validate_pysdk_cli(cli: &gnr8::sdk::SdkCli, package_metadata: bool) -> Result<(), CoreError> {
    validate_cli_program("PySdk", &cli.program)?;
    let topic_owned = cli
        .topics
        .iter()
        .any(|topic| !topic.owned_commands.is_empty());
    if !cli.emit_main || !cli.owned_commands.is_empty() || topic_owned {
        return Err(CoreError::Config {
            message: "hand-owned main and owned commands are a Go CLI library seam; PySdk::cli \
                      does not emit them"
                .to_string(),
        });
    }
    if !package_metadata {
        return Err(CoreError::Config {
            message: "PySdk::cli(...) requires package metadata so [project.scripts] can be written; do not combine .cli(...) with .source_only() or .package_metadata(false)".to_string(),
        });
    }
    Ok(())
}

/// Validate a generated-CLI program name for [`GoSdk`].
///
/// Go has no `[project.scripts]` equivalent. The CLI is `cmd/<program>/main.go`, a standalone
/// `package main` that compiles without `go.mod` being the thing that registers it, so `.cli()`
/// does **not** require package metadata — the asymmetry with [`validate_pysdk_cli`] is
/// intentional and documented on [`GoSdk::cli`].
fn validate_gosdk_cli(cli: &gnr8::sdk::SdkCli) -> Result<(), CoreError> {
    validate_cli_program("GoSdk", &cli.program)?;
    validate_owned_commands("SdkCli::owned_command", "", &cli.owned_commands)?;
    for topic in &cli.topics {
        validate_owned_commands(
            "CliTopic::owned_command",
            &format!(" in topic {:?}", topic.name),
            &topic.owned_commands,
        )?;
    }
    Ok(())
}

/// Validate the hand-owned commands of one dispatcher level: usable names, each named once,
/// function names that are Go identifiers, and single-line summaries.
fn validate_owned_commands(
    target: &str,
    scope: &str,
    commands: &[gnr8::sdk::OwnedCommand],
) -> Result<(), CoreError> {
    let mut seen = BTreeSet::new();
    for command in commands {
        validate_cli_program(target, &command.name)?;
        if !seen.insert(command.name.as_str()) {
            return Err(CoreError::Config {
                message: format!("{target} names {:?} twice{scope}", command.name),
            });
        }
        if let Some(function) = &command.function {
            validate_metadata_value("owned command function", function)?;
            if !crate::gosdk::is_go_identifier(function) {
                return Err(CoreError::Config {
                    message: format!(
                        "{target} function {function:?}{scope} is not a Go identifier (need an \
                         ASCII letter or '_', then letters, digits or '_', and not a keyword)"
                    ),
                });
            }
        }
        if let Some(summary) = &command.summary {
            validate_metadata_value("owned command summary", summary)?;
        }
    }
    Ok(())
}

fn write_sdk_files(
    out: &mut Artifacts,
    dir: &str,
    files: Vec<super::bundle::SdkFile>,
) -> Result<(), CoreError> {
    let dir = dir.trim_end_matches('/');
    for file in files {
        // File names are program-controlled, but reject anything that can traverse out of `dir`.
        super::bundle::safe_frame_name(&file.name)?;
        out.create(format!("{dir}/{}", file.name), file.contents)?;
    }
    Ok(())
}

fn pyproject_toml(
    import_package: &str,
    distribution_name: &str,
    metadata: &SdkPackageMetadata,
    model_style: PyModelStyle,
    files: &[super::bundle::SdkFile],
    cli: Option<&gnr8::sdk::SdkCli>,
) -> Result<String, CoreError> {
    let version = metadata.resolved_version()?;
    let dependencies = if model_style.is_pydantic() {
        "\ndependencies = [\"pydantic>=2\"]"
    } else {
        "\ndependencies = []"
    };
    let packages = pyproject_packages(import_package, files);
    let package_list = packages
        .iter()
        .map(|(name, _dir)| quoted_string_literal(name))
        .collect::<Vec<_>>()
        .join(", ");
    let mut package_dirs = String::new();
    for (name, dir) in &packages {
        let _ = std::fmt::Write::write_fmt(
            &mut package_dirs,
            format_args!(
                "{} = {}\n",
                quoted_string_literal(name),
                quoted_string_literal(dir)
            ),
        );
    }
    let project_optional = pyproject_optional_metadata(metadata)?;
    // Scripts sit after every `[project]` key (including optional description/license/keywords
    // and `[project.urls]`) and before `[tool.setuptools]`. Inserting the scripts table between
    // `dependencies` and `project_optional` would put remaining `[project]` keys after a sub-table
    // whenever package metadata is set, which is invalid TOML.
    let scripts = pyproject_scripts(import_package, cli);
    Ok(format!(
        "[build-system]\n\
requires = [\"setuptools>=68\", \"wheel\"]\n\
build-backend = \"setuptools.build_meta\"\n\n\
[project]\n\
name = {}\n\
version = {}\n\
requires-python = \">=3.9\"{}{}{}\n\n\
[tool.setuptools]\n\
packages = [{}]\n\n\
[tool.setuptools.package-dir]\n\
{}",
        quoted_string_literal(distribution_name),
        quoted_string_literal(&version),
        dependencies,
        project_optional,
        scripts,
        package_list,
        package_dirs
    ))
}

fn pyproject_scripts(import_package: &str, cli: Option<&gnr8::sdk::SdkCli>) -> String {
    let Some(cli) = cli else {
        return String::new();
    };
    format!(
        "\n\n[project.scripts]\n{} = {}",
        quoted_string_literal(&cli.program),
        quoted_string_literal(&format!("{import_package}.cli:main")),
    )
}

fn pyproject_packages(package: &str, files: &[super::bundle::SdkFile]) -> Vec<(String, String)> {
    let mut packages = vec![(package.to_string(), ".".to_string())];
    for file in files {
        let Some(dir) = file.name.strip_suffix("/__init__.py") else {
            continue;
        };
        if dir.is_empty() {
            continue;
        }
        let dotted = dir.replace('/', ".");
        packages.push((format!("{package}.{dotted}"), dir.to_string()));
    }
    packages.sort();
    packages.dedup();
    packages
}

fn pyproject_optional_metadata(metadata: &SdkPackageMetadata) -> Result<String, CoreError> {
    let mut out = String::new();
    if let Some(description) = &metadata.description {
        validate_metadata_value("package description", description)?;
        out.push_str("\ndescription = ");
        out.push_str(&quoted_string_literal(description));
    }
    if let Some(license) = &metadata.license {
        validate_metadata_value("package license", license)?;
        out.push_str("\nlicense = { text = ");
        out.push_str(&quoted_string_literal(license));
        out.push_str(" }");
    }
    if !metadata.keywords.is_empty() {
        validate_metadata_values("package keyword", &metadata.keywords)?;
        out.push_str("\nkeywords = [");
        out.push_str(&quoted_array(&metadata.keywords));
        out.push(']');
    }
    let urls = pyproject_urls(metadata)?;
    if !urls.is_empty() {
        out.push_str("\n\n[project.urls]\n");
        out.push_str(&urls);
    }
    Ok(out)
}

fn pyproject_urls(metadata: &SdkPackageMetadata) -> Result<String, CoreError> {
    let mut out = String::new();
    for (label, value) in [
        ("Repository", &metadata.repository_url),
        ("Homepage", &metadata.homepage_url),
        ("Documentation", &metadata.documentation_url),
    ] {
        let Some(url) = value else {
            continue;
        };
        validate_metadata_value("package URL", url)?;
        let _ = std::fmt::Write::write_fmt(
            &mut out,
            format_args!("{label} = {}\n", quoted_string_literal(url)),
        );
    }
    Ok(out)
}

fn ts_package_json(package: &str, metadata: &SdkPackageMetadata) -> Result<String, CoreError> {
    let version = metadata.resolved_version()?;
    Ok(format!(
        "{{
  \"name\": {},
  \"version\": {},
  \"type\": \"commonjs\",{}
  \"main\": \"./dist/index.js\",
  \"types\": \"./dist/index.d.ts\",
  \"exports\": {{
    \".\": {{
      \"types\": \"./dist/index.d.ts\",
      \"import\": \"./dist/index.js\",
      \"require\": \"./dist/index.js\",
      \"default\": \"./dist/index.js\"
    }}
  }},
  \"files\": [\"dist\"],
  \"scripts\": {{
    \"prebuild\": \"node -e \\\"require('fs').rmSync('dist', {{ recursive: true, force: true }})\\\"\",
    \"build\": \"tsc -p tsconfig.json\",
    \"prepack\": \"npm run build\"
  }},
  \"devDependencies\": {{
    \"typescript\": \"^5.0.0\"
  }}
}}
",
        quoted_string_literal(package),
        quoted_string_literal(&version),
        ts_optional_package_fields(metadata)?
    ))
}

fn ts_optional_package_fields(metadata: &SdkPackageMetadata) -> Result<String, CoreError> {
    let mut out = String::new();
    if let Some(description) = &metadata.description {
        validate_metadata_value("package description", description)?;
        let _ = std::fmt::Write::write_fmt(
            &mut out,
            format_args!(
                "\n  \"description\": {},",
                quoted_string_literal(description)
            ),
        );
    }
    if let Some(license) = &metadata.license {
        validate_metadata_value("package license", license)?;
        let _ = std::fmt::Write::write_fmt(
            &mut out,
            format_args!("\n  \"license\": {},", quoted_string_literal(license)),
        );
    }
    if let Some(repository) = &metadata.repository_url {
        validate_metadata_value("package repository", repository)?;
        let _ = std::fmt::Write::write_fmt(
            &mut out,
            format_args!(
                "\n  \"repository\": {{ \"type\": \"git\", \"url\": {} }},",
                quoted_string_literal(repository)
            ),
        );
    }
    if let Some(homepage) = &metadata.homepage_url {
        validate_metadata_value("package homepage", homepage)?;
        let _ = std::fmt::Write::write_fmt(
            &mut out,
            format_args!("\n  \"homepage\": {},", quoted_string_literal(homepage)),
        );
    }
    if !metadata.keywords.is_empty() {
        validate_metadata_values("package keyword", &metadata.keywords)?;
        let _ = std::fmt::Write::write_fmt(
            &mut out,
            format_args!("\n  \"keywords\": [{}],", quoted_array(&metadata.keywords)),
        );
    }
    Ok(out)
}

fn publishing_recipe(
    language: &str,
    package: &str,
    metadata: &SdkPackageMetadata,
) -> Result<String, CoreError> {
    let version = metadata.resolved_version()?;
    let mut out = format!(
        "# Publishing {language} SDK\n\n\
Package: `{package}`\n\
Version: `{version}`\n\n\
`gnr8` never stores registry credentials and never uploads packages. Run these commands in this \
generated SDK directory after reviewing the generated files.\n\n"
    );
    match language {
        "Go" => out.push_str(
            "1. `go test ./...`\n\
2. `go vet ./...`\n\
3. Tag and publish from your repository using your normal Go module release process.\n",
        ),
        "Python" => out.push_str(
            "1. `python3 -m py_compile *.py`\n\
2. `python3 -m build`\n\
3. Upload with your own credentials, for example `python3 -m twine upload dist/*`.\n",
        ),
        "TypeScript" => out.push_str(
            "1. `npm install`\n\
2. `npm run build`\n\
3. `npm pack --dry-run`\n\
4. `npm publish --dry-run`\n\
5. Publish with your own npm credentials when the dry run matches expectations.\n",
        ),
        _ => {}
    }
    Ok(out)
}

fn quoted_array(values: &[String]) -> String {
    values
        .iter()
        .map(|value| quoted_string_literal(value))
        .collect::<Vec<_>>()
        .join(", ")
}

fn validate_metadata_values(field: &str, values: &[String]) -> Result<(), CoreError> {
    for value in values {
        validate_metadata_value(field, value)?;
    }
    Ok(())
}

fn collect_static_include(
    source_root: &Path,
    include: &str,
    out: &mut Vec<String>,
) -> Result<(), CoreError> {
    if let Some(prefix) = include.strip_suffix("/**") {
        validate_static_rel(prefix)?;
        collect_static_dir(source_root, Path::new(prefix), out)
    } else {
        validate_static_rel(include)?;
        out.push(include.replace('\\', "/"));
        Ok(())
    }
}

fn collect_static_dir(
    source_root: &Path,
    rel_dir: &Path,
    out: &mut Vec<String>,
) -> Result<(), CoreError> {
    let dir = source_root.join(rel_dir);
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(&dir).map_err(|err| CoreError::Io {
        message: format!("failed to read static dir {}: {err}", dir.display()),
    })? {
        let entry = entry.map_err(|err| CoreError::Io {
            message: format!(
                "failed to read static dir entry in {}: {err}",
                dir.display()
            ),
        })?;
        entries.push(entry.path());
    }
    entries.sort();

    for path in entries {
        let rel = path
            .strip_prefix(source_root)
            .map_err(|err| CoreError::Config {
                message: format!(
                    "static file {} is not under source root {}: {err}",
                    path.display(),
                    source_root.display()
                ),
            })?;
        let rel_str = rel_to_slash_string(rel)?;
        let meta = std::fs::symlink_metadata(&path).map_err(|err| CoreError::Io {
            message: format!("failed to inspect static file {}: {err}", path.display()),
        })?;
        if meta.is_dir() {
            collect_static_dir(source_root, rel, out)?;
        } else if meta.is_file() {
            validate_static_rel(&rel_str)?;
            out.push(rel_str);
        }
    }
    Ok(())
}

fn validate_static_rel(path: &str) -> Result<(), CoreError> {
    super::bundle::safe_frame_name(path).map_err(|err| CoreError::Config {
        message: format!("invalid StaticFiles include {path:?}: {err}"),
    })
}

fn validate_static_dir(kind: &str, path: &str) -> Result<String, CoreError> {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(CoreError::Config {
            message: format!(
                "StaticFiles target has no {kind} — call .from(\"path\")/.to(\"path\")"
            ),
        });
    }
    super::bundle::safe_frame_name(trimmed).map_err(|err| CoreError::Config {
        message: format!("invalid StaticFiles {kind} {path:?}: {err}"),
    })?;
    Ok(trimmed.to_string())
}

fn rel_to_slash_string(path: &Path) -> Result<String, CoreError> {
    let mut parts = Vec::new();
    for component in path.components() {
        let std::path::Component::Normal(part) = component else {
            return Err(CoreError::Config {
                message: format!("invalid static file path {}", path.display()),
            });
        };
        let Some(part) = part.to_str() else {
            return Err(CoreError::Config {
                message: format!("static file path is not UTF-8: {}", path.display()),
            });
        };
        parts.push(part);
    }
    Ok(parts.join("/"))
}

// ---------------------------------------------------------------------------------------------------
// Dispatch: one declaration → one execution, with no other path.
// ---------------------------------------------------------------------------------------------------

/// Execute a declared source.
///
/// # Errors
///
/// Propagates the source's own typed failure.
pub fn load_source(
    spec: &BuiltinSource,
    cx: &Cx,
    store: Option<&Store>,
) -> Result<ApiGraph, CoreError> {
    match spec {
        BuiltinSource::GoGin(s) => s.load(cx, store),
        BuiltinSource::OpenApi(s) => s.load(cx, store),
        BuiltinSource::FastApi(s) => s.load(cx, store),
        BuiltinSource::Flask(s) => s.load(cx, store),
        BuiltinSource::NestJs(s) => s.load(cx, store),
    }
}

/// The project-relative input roots a declared source reads.
///
/// `gnr8 doctor` probes the source language from these; a declaration that names no single input
/// root answers `None` rather than guessing.
#[must_use]
pub fn source_input_roots(spec: &BuiltinSource, cx: &Cx) -> Option<Vec<PathBuf>> {
    match spec {
        BuiltinSource::GoGin(s) => single_input_cache_root(&cx.project_root, &s.inputs),
        BuiltinSource::FastApi(s) => single_input_cache_root(&cx.project_root, &s.inputs),
        BuiltinSource::Flask(s) => single_input_cache_root(&cx.project_root, &s.inputs),
        BuiltinSource::NestJs(s) => single_input_cache_root(&cx.project_root, &s.inputs),
        BuiltinSource::OpenApi(s) => {
            if s.input.is_empty() {
                None
            } else {
                Some(vec![cx.project_root.join(&s.input)])
            }
        }
    }
}

/// Execute a declared transform against `ir`.
///
/// # Errors
///
/// Propagates the transform's own typed failure.
pub fn apply_transform(
    spec: &BuiltinTransform,
    ir: &mut ApiGraph,
    cx: &Cx,
) -> Result<(), CoreError> {
    match spec {
        BuiltinTransform::SetBasePath(t) => t.apply(ir, cx),
        BuiltinTransform::SetTitle(t) => t.apply(ir, cx),
        BuiltinTransform::OpenApiMetadata(t) => t.apply(ir, cx),
        BuiltinTransform::DiagnosticPolicy(t) => t.apply(ir, cx),
        BuiltinTransform::RequireOperationDocs(t) => t.apply(ir, cx),
        BuiltinTransform::SetOperationSuccessResponse(t) => t.apply(ir, cx),
        BuiltinTransform::SetSchemaFieldType(t) => t.apply(ir, cx),
        BuiltinTransform::ApiOverrides(t) => t.apply(ir, cx),
        BuiltinTransform::SetEnumOrder(t) => t.apply(ir, cx),
        BuiltinTransform::ApplySecurity(t) => t.apply(ir, cx),
        BuiltinTransform::ConfigureSdkRuntime(t) => t.apply(ir, cx),
        BuiltinTransform::MarkIdempotent(t) => t.apply(ir, cx),
        BuiltinTransform::ConfigurePagination(t) => t.apply(ir, cx),
        BuiltinTransform::DocumentOperation(t) => t.apply(ir, cx),
        BuiltinTransform::RenameOperation(t) => t.apply(ir, cx),
        BuiltinTransform::RenameType(t) => t.apply(ir, cx),
        BuiltinTransform::GroupOperations(t) => t.apply(ir, cx),
    }
}

/// Execute a declared target against the frozen `ir`.
///
/// `plan` is every built-in target the same plan declares. `StaticDocs` reads it for the sibling
/// SDK declarations its code samples cover, and every docs output — `StaticDocs` and an SDK that
/// writes `reference.md` — for the OpenAPI schema patches it refuses; otherwise a target sees only
/// its own declaration.
///
/// # Errors
///
/// Propagates the target's own typed failure.
pub fn generate_target(
    spec: &BuiltinTarget,
    ir: &ApiGraph,
    out: &mut Artifacts,
    cx: &Cx,
    store: Option<&Store>,
    plan: &PlanTargets<'_>,
) -> Result<(), CoreError> {
    generate_target_with_adjacency(spec, ir, out, cx, store, plan, None, None)
}

/// Same as [`generate_target`], reusing a shared [`SchemaAdjacency`] and accumulating `gofmt` time.
#[allow(clippy::too_many_arguments)]
pub(crate) fn generate_target_with_adjacency<'a>(
    spec: &BuiltinTarget,
    ir: &'a ApiGraph,
    out: &mut Artifacts,
    cx: &Cx,
    store: Option<&Store>,
    plan: &PlanTargets<'_>,
    adj: Option<&SchemaAdjacency<'a>>,
    gofmt_nanos: Option<&AtomicU64>,
) -> Result<(), CoreError> {
    let view = target_graph_with_adjacency(spec, ir, adj)?;
    let ir = &*view;
    match spec {
        BuiltinTarget::OpenApi31(t) => t.generate(ir, out, cx, store),
        BuiltinTarget::OpenApi31Json(t) => t.generate(ir, out, cx, store),
        BuiltinTarget::StaticFiles(t) => t.generate(ir, out, cx, store),
        BuiltinTarget::StaticDocs(t) => {
            refuse_static_docs_beside_exclusions(plan)?;
            crate::staticdocs::generate(t, ir, out, plan)
        }
        BuiltinTarget::GoSdk(t) => {
            crate::docs::patches::refuse_for_sdk_docs(SiblingSdk::Go(t), plan)?;
            generate_gosdk(t, ir, out, cx, store, gofmt_nanos)
        }
        BuiltinTarget::PySdk(t) => {
            crate::docs::patches::refuse_for_sdk_docs(SiblingSdk::Python(t), plan)?;
            t.generate(ir, out, cx, store)
        }
        BuiltinTarget::TsSdk(t) => {
            crate::docs::patches::refuse_for_sdk_docs(SiblingSdk::TypeScript(t), plan)?;
            t.generate(ir, out, cx, store)
        }
        BuiltinTarget::RustModels(t) => t.generate(ir, out, cx, store),
    }
}

/// Whether `spec` needs [`SchemaAdjacency`] to build its target view.
#[must_use]
pub(crate) fn target_needs_schema_adjacency(spec: &BuiltinTarget) -> bool {
    match SiblingSdk::of(spec) {
        Some(sdk) => sdk.needs_schema_adjacency(),
        None => !excluded_operations(spec).is_empty(),
    }
}

/// The operations a declared target leaves out ([`OpenApi31::exclude`] and its siblings).
fn excluded_operations(spec: &BuiltinTarget) -> &[OperationSelector] {
    match spec {
        BuiltinTarget::OpenApi31(t) => &t.excluded_operations,
        BuiltinTarget::OpenApi31Json(t) => &t.excluded_operations,
        BuiltinTarget::GoSdk(t) => &t.excluded_operations,
        BuiltinTarget::PySdk(t) => &t.excluded_operations,
        BuiltinTarget::TsSdk(t) => &t.excluded_operations,
        BuiltinTarget::RustModels(t) => t.excluded_operations(),
        BuiltinTarget::StaticFiles(_) | BuiltinTarget::StaticDocs(_) => &[],
    }
}

/// The graph one declared target reads: the frozen graph without the operations it excludes, and,
/// for an SDK, with only the models it emits ([`SiblingSdk::view_with_adjacency`]). The other targets keep every
/// model, because the OpenAPI document and the docs site publish the whole contract.
///
/// Every output of a target — its files and each suite that verifies them — reads this one view, so
/// a check never covers an operation or a model the target did not emit.
///
/// # Errors
///
/// Returns [`CoreError::Config`] when an exclusion matches no operation, or an SDK's model
/// declaration is invalid.
pub(crate) fn target_graph_with_adjacency<'a>(
    spec: &BuiltinTarget,
    ir: &'a ApiGraph,
    adj: Option<&SchemaAdjacency<'a>>,
) -> Result<std::borrow::Cow<'a, ApiGraph>, CoreError> {
    match SiblingSdk::of(spec) {
        Some(sdk) => sdk.view_with_adjacency(ir, adj),
        None => target_view_with_adjacency(
            ir,
            excluded_operations(spec),
            Models::All,
            spec.label(),
            adj,
        ),
    }
}

/// `StaticDocs` prints a sample in every sibling SDK for every operation, so it cannot sit beside an
/// SDK target that leaves operations out.
fn refuse_static_docs_beside_exclusions(plan: &PlanTargets<'_>) -> Result<(), CoreError> {
    match plan
        .sdks()
        .find(|sdk| !sdk.excluded_operations().is_empty())
    {
        Some(sdk) => Err(CoreError::Config {
            message: format!(
                "StaticDocs samples every operation in each sibling SDK, but {} excludes \
                 operations; remove the exclusion or the StaticDocs target",
                sdk.label()
            ),
        }),
        None => Ok(()),
    }
}

/// The loop-safety anchors a declared target writes.
#[must_use]
pub fn target_output_anchors(spec: &BuiltinTarget) -> Vec<String> {
    match spec {
        BuiltinTarget::OpenApi31(t) => t.output_anchors(),
        BuiltinTarget::OpenApi31Json(t) => t.output_anchors(),
        BuiltinTarget::StaticFiles(t) => t.output_anchors(),
        BuiltinTarget::StaticDocs(t) => crate::staticdocs::output_anchors(t),
        BuiltinTarget::GoSdk(t) => t.output_anchors(),
        BuiltinTarget::PySdk(t) => t.output_anchors(),
        BuiltinTarget::TsSdk(t) => t.output_anchors(),
        BuiltinTarget::RustModels(t) => t.output_anchors(),
    }
}

/// The readiness checks a declared target opts into.
#[must_use]
pub fn target_readiness_targets(spec: &BuiltinTarget) -> Vec<ReadinessTarget> {
    match spec {
        BuiltinTarget::OpenApi31(t) => t.readiness_targets(),
        BuiltinTarget::OpenApi31Json(t) => t.readiness_targets(),
        BuiltinTarget::StaticFiles(t) => t.readiness_targets(),
        // `ReadinessKind` is closed, and no readiness check exists for a Markdown tree.
        BuiltinTarget::StaticDocs(_) => Vec::new(),
        BuiltinTarget::GoSdk(t) => t.readiness_targets(),
        BuiltinTarget::PySdk(t) => t.readiness_targets(),
        BuiltinTarget::TsSdk(t) => t.readiness_targets(),
        BuiltinTarget::RustModels(t) => t.readiness_targets(),
    }
}

/// Resolve the generated contract-test suites a declared built-in target contributes.
///
/// # Errors
///
/// Returns the target's own typed failure when the graph carries a fact the planner rejects.
pub fn target_contract_test_suites(
    spec: &BuiltinTarget,
    ir: &ApiGraph,
) -> Result<Vec<ContractTestSuite>, CoreError> {
    target_contract_test_suites_with_adjacency(spec, ir, None)
}

fn validate_target_graph(spec: &BuiltinTarget, ir: &ApiGraph) -> Result<(), CoreError> {
    match SiblingSdk::of(spec) {
        Some(sdk) => sdk.validate_view(ir),
        None => validate_target_view(ir, excluded_operations(spec), Models::All, spec.label()),
    }
}

/// Whether `spec` has contract-test suite generation enabled with non-empty dir and module.
#[must_use]
pub(crate) fn target_has_contract_tests(spec: &BuiltinTarget) -> bool {
    match spec {
        BuiltinTarget::GoSdk(t) => t.contract_tests && !t.dir.is_empty() && !t.module.is_empty(),
        BuiltinTarget::PySdk(t) => t.contract_tests && !t.dir.is_empty() && !t.module.is_empty(),
        BuiltinTarget::TsSdk(t) => t.contract_tests && !t.dir.is_empty() && !t.module.is_empty(),
        BuiltinTarget::OpenApi31(_)
        | BuiltinTarget::OpenApi31Json(_)
        | BuiltinTarget::StaticFiles(_)
        | BuiltinTarget::StaticDocs(_)
        | BuiltinTarget::RustModels(_) => false,
    }
}

/// Same as [`target_contract_test_suites`], reusing a precomputed [`SchemaAdjacency`] for `ir`
/// when available and validating exclusions/model roots without cloning when contract tests are
/// disabled.
pub(crate) fn target_contract_test_suites_with_adjacency<'a>(
    spec: &BuiltinTarget,
    ir: &'a ApiGraph,
    adj: Option<&SchemaAdjacency<'a>>,
) -> Result<Vec<ContractTestSuite>, CoreError> {
    if !target_has_contract_tests(spec) {
        validate_target_graph(spec, ir)?;
        return Ok(Vec::new());
    }
    let view = target_graph_with_adjacency(spec, ir, adj)?;
    let ir = &*view;
    match spec {
        BuiltinTarget::GoSdk(t) => t.contract_test_suites(ir),
        BuiltinTarget::PySdk(t) => t.contract_test_suites(ir),
        BuiltinTarget::TsSdk(t) => t.contract_test_suites(ir),
        BuiltinTarget::OpenApi31(_)
        | BuiltinTarget::OpenApi31Json(_)
        | BuiltinTarget::StaticFiles(_)
        | BuiltinTarget::StaticDocs(_)
        | BuiltinTarget::RustModels(_) => Ok(Vec::new()),
    }
}

/// Generated CLI help suites declared by built-in targets.
///
/// # Errors
/// Returns the command planner's typed error when a selector matches no operation.
pub fn target_cli_help_suites(
    spec: &BuiltinTarget,
    ir: &ApiGraph,
) -> Result<Vec<CliHelpSuite>, CoreError> {
    target_cli_help_suites_with_adjacency(spec, ir, None)
}

/// Same as [`target_cli_help_suites`], reusing a precomputed [`SchemaAdjacency`] for `ir` when
/// available.
pub(crate) fn target_cli_help_suites_with_adjacency<'a>(
    spec: &BuiltinTarget,
    ir: &'a ApiGraph,
    adj: Option<&SchemaAdjacency<'a>>,
) -> Result<Vec<CliHelpSuite>, CoreError> {
    let (dir, cli, target) = match spec {
        BuiltinTarget::GoSdk(t) => {
            let Some(cli) = &t.cli else {
                return Ok(Vec::new());
            };
            (
                &t.dir,
                cli,
                CliHelpTarget::Go {
                    verification: GoVerificationModule {
                        module: t.module.clone(),
                        go_version: t.go_version.clone(),
                        package_metadata: t.package_metadata,
                    },
                    emit_main: cli.emit_main,
                },
            )
        }
        BuiltinTarget::PySdk(t) => {
            let Some(cli) = &t.cli else {
                return Ok(Vec::new());
            };
            (
                &t.dir,
                cli,
                CliHelpTarget::Python {
                    package: sdk_package(&t.module)?,
                },
            )
        }
        BuiltinTarget::OpenApi31(_)
        | BuiltinTarget::OpenApi31Json(_)
        | BuiltinTarget::StaticFiles(_)
        | BuiltinTarget::StaticDocs(_)
        | BuiltinTarget::TsSdk(_)
        | BuiltinTarget::RustModels(_) => return Ok(Vec::new()),
    };
    let view = target_graph_with_adjacency(spec, ir, adj)?;
    let projected = crate::graph::projection::for_generation(&view)?;
    Ok(vec![CliHelpSuite {
        output_path: dir.trim_end_matches('/').to_string(),
        program: cli.program.clone(),
        target,
        plan: crate::verify::plan_cli_help(&projected, cli)?,
    }])
}

/// The docs code-sample suites a declared built-in target contributes: one per sibling SDK when
/// the target is `StaticDocs`, none otherwise.
///
/// # Errors
///
/// Returns the sampler's or a call-site renderer's graph error, or a sibling's configuration error.
pub fn target_docs_suites(
    spec: &BuiltinTarget,
    ir: &ApiGraph,
    plan: &PlanTargets<'_>,
) -> Result<Vec<crate::verify::DocsSnippetSuite>, CoreError> {
    let BuiltinTarget::StaticDocs(docs) = spec else {
        return Ok(Vec::new());
    };
    refuse_static_docs_beside_exclusions(plan)?;
    // One docs model for the target, built exactly as its pages were: every unit reads it.
    let sdks: Vec<SiblingSdk<'_>> = plan.sdks().collect();
    let crate::docs::verify::PlanUnits {
        cases,
        refused,
        units,
    } = crate::docs::verify::plan_units(ir, &sdks, true)?;
    docs_snippet_suites(docs.dir(), sdks, units, cases, refused)
}

/// The docs code-sample suites of a plan that declares no `StaticDocs` target: one per SDK target
/// that writes its `README.md` and `reference.md` and has a consumer identity, whose samples those
/// two files print. An SDK without an identity prints no sample, so it has no suite.
///
/// # Errors
///
/// Returns the sampler's or a call-site renderer's graph error, or a sibling's configuration error.
pub fn sdk_docs_suites(
    ir: &ApiGraph,
    plan: &PlanTargets<'_>,
) -> Result<Vec<crate::verify::DocsSnippetSuite>, CoreError> {
    // Each SDK samples its own view of the graph: the operations and models it emits.
    let sdks: Vec<SiblingSdk<'_>> = plan.sdks().filter(SiblingSdk::emits_docs).collect();
    let shared_adj = sdks
        .iter()
        .any(SiblingSdk::needs_schema_adjacency)
        .then(|| SchemaAdjacency::build(ir));
    let mut suites = Vec::new();
    for sdk in sdks {
        let view = sdk.view_with_adjacency(ir, shared_adj.as_ref())?;
        suites.extend(sdk_docs_suites_over(&view, vec![sdk])?);
    }
    Ok(suites)
}

/// The docs suites of SDKs whose README and reference sample the same graph.
fn sdk_docs_suites_over(
    ir: &ApiGraph,
    sdks: Vec<SiblingSdk<'_>>,
) -> Result<Vec<crate::verify::DocsSnippetSuite>, CoreError> {
    if sdks.is_empty() {
        return Ok(Vec::new());
    }
    let crate::docs::verify::PlanUnits {
        cases,
        refused,
        units,
    } = crate::docs::verify::plan_units(ir, &sdks, false)?;
    let (sdks, units): (Vec<_>, Vec<_>) = sdks
        .into_iter()
        .zip(units)
        .filter(|(_, unit)| unit.is_some())
        .unzip();
    let mut suites = Vec::new();
    for (sdk, unit) in sdks.into_iter().zip(units) {
        suites.extend(docs_snippet_suites(
            sdk.dir(),
            vec![sdk],
            vec![unit],
            cases,
            refused,
        )?);
    }
    Ok(suites)
}

/// One docs suite per SDK and its compile unit, whose pages live under `docs_dir`.
fn docs_snippet_suites(
    docs_dir: &str,
    sdks: Vec<SiblingSdk<'_>>,
    units: Vec<Option<crate::docs::verify::CompileUnit>>,
    cases: usize,
    refused: usize,
) -> Result<Vec<crate::verify::DocsSnippetSuite>, CoreError> {
    sdks.into_iter()
        .zip(units)
        .map(|(sdk, compile_unit)| {
            let (dir, module, go_verification) = match sdk {
                SiblingSdk::Go(t) => (
                    &t.dir,
                    &t.module,
                    Some(GoVerificationModule {
                        module: t.module.clone(),
                        go_version: t.go_version.clone(),
                        package_metadata: t.package_metadata,
                    }),
                ),
                SiblingSdk::Python(t) => (&t.dir, &t.module, None),
                SiblingSdk::TypeScript(t) => (&t.dir, &t.module, None),
            };
            Ok(crate::verify::DocsSnippetSuite {
                language: sdk.language(),
                docs_dir: docs_dir.trim_end_matches('/').to_string(),
                sdk_output_path: dir.trim_end_matches('/').to_string(),
                package: sdk_package(module)?,
                compile_unit,
                cases,
                refused,
                go_verification,
            })
        })
        .collect()
}

/// Execute a declared post-processor over `out`.
///
/// # Errors
///
/// Propagates the post-processor's own typed failure.
pub fn run_post(spec: &BuiltinPost, out: &mut Artifacts, cx: &Cx) -> Result<(), CoreError> {
    match spec {
        BuiltinPost::FormatCommand(p) => p.run(out, cx),
        BuiltinPost::Header(p) => p.run(out, cx),
    }
}

#[cfg(test)]
mod tests {
    // Tests legitimately use unwrap/expect (rust-best-practices skill ch.4 + ch.5); scope the allow
    // so the workspace-wide RUST-04 deny stays intact for production code.
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::{
        cache_dir, create_unique_postprocess_dir, go_gin_cache_path, go_gin_scope_surface,
        go_test_file_header_prefix, is_local_module_path, load_go_gin_cache,
        operation_selector_matches, parse_local_replacements, save_go_gin_cache, sdk_package,
        snapshot_external_replacement_digests, source_input_roots, verify_go_gin_cache_bracket,
        ApiOverrides, ApplySecurity, ConfigurePagination, ConfigureSdkRuntime, Cx,
        DiagnosticPolicy, EnumOrder, ExtractorIdentity, FastApi, Flask, FormatCommand, GoGin,
        GoGinSourceCacheEntry, GoSdk, GroupOperations, Header, MarkIdempotent, NestJs, OpenApi31,
        OpenApi31Json, OpenApiFieldPatch, OpenApiMetadata, OpenApiSchemaPatch, OperationSelector,
        ParameterOverride, PostExec, PySdk, RenameType, RequestParameter, ResponseOverride,
        SdkPackageMetadata, SecurityOverride, SetBasePath, SetEnumOrder,
        SetOperationSuccessResponse, SetSchemaFieldType, SetTitle, SourceExec, StaticFiles,
        StaticFilesSources, TargetExec, TransformExec, TsSdk,
    };
    use super::{PlanTargets, SiblingSdk, StaticDocs};
    use crate::analyze::facts::{Constraints, FieldMeta, LiteralValue};
    use crate::graph::{
        ApiGraph, Diagnostic, DiagnosticCategory, Field, Operation, PaginationMode,
        PaginationTermination, Param, Prim, Response, RuntimeHookKind, Schema, SchemaRef,
        SchemaUse, SourceSpan, Type,
    };
    use crate::verify::ContractTestLanguage;
    use gnr8::sdk::{BuiltinSource, BuiltinTarget};
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    use crate::sdk::layout::SdkFileLayout;
    use crate::sdk::model::SdkModel;
    use crate::sdk::{Artifacts, ReadinessKind, ReadinessTarget};

    fn cx() -> Cx {
        Cx::new(std::env::temp_dir())
    }

    /// The production cache key for a real input tree, via `go_gin_scope_surface` and
    /// `go_gin_cache_key_for_load`.
    fn go_gin_cache_key(
        input: &std::path::Path,
        routes: &[String],
        schemas: &[String],
        extractor: &ExtractorIdentity,
        cx: &Cx,
    ) -> Option<String> {
        let surface = super::go_gin_scope_surface(input, cx);
        super::go_gin_cache_key_for_load(input, routes, schemas, extractor, cx, surface.as_ref())
            .map(|key| key.key)
    }

    /// A stand-in extractor identity for the cache-key tests.
    ///
    /// The key takes the identity as an argument rather than reading `go env` itself, so these
    /// tests no longer need a Go toolchain: they prove the key's sensitivity to the analyzed tree
    /// and to the extractor, which is the whole of what the key promises.
    fn extractor(binary_hash: &str) -> ExtractorIdentity {
        ExtractorIdentity::for_test(binary_hash, "go1.27.0\ndarwin\narm64\n\nauto")
    }

    /// A throwaway project root that is also a Go module root.
    fn go_module_cx(name: &str) -> Cx {
        let root = std::env::temp_dir().join(format!("gnr8-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("temp project root");
        std::fs::write(root.join("go.mod"), "module example.com/app\n\ngo 1.22\n")
            .expect("write go.mod");
        Cx::new(root)
    }

    #[test]
    fn go_gin_cache_key_changes_with_extractor_source() {
        let cx = go_module_cx("cache-key-extractor-source");
        let input = cx.project_root.clone();
        let routes = vec!["./routes".to_string()];
        let schemas = vec!["./schemas".to_string()];

        let first = go_gin_cache_key(&input, &routes, &schemas, &extractor("helper-a"), &cx);
        let second = go_gin_cache_key(&input, &routes, &schemas, &extractor("helper-b"), &cx);

        let _ = std::fs::remove_dir_all(&cx.project_root);
        assert!(first.is_some());
        assert_ne!(first, second);
    }

    /// A different compiled extractor must miss the cache even when `go env` answers identically.
    ///
    /// This is the regression guard for the second half of issue #67. Under `GOTOOLCHAIN=auto`,
    /// `go env GOVERSION` reports the version the analyzed module SELECTS — which is byte-identical
    /// whether the `go` on `PATH` is that version or an older one auto-switching to it. Keying on
    /// that reading meant a helper built by the older `go`, whose `go/types` rejected every package
    /// gated on the newer release, produced a graph of load errors under a key that did not move
    /// when the user corrected their `PATH`. `check` then answered `up to date` against it.
    ///
    /// The key names the compiled binary instead, so the two runs cannot share an entry.
    #[test]
    fn go_gin_cache_key_separates_two_extractors_under_one_go_env_reading() {
        let cx = go_module_cx("cache-key-extractor-binary");
        let input = cx.project_root.clone();
        let toolchain = "go1.27.0\ndarwin\narm64\n\nauto";
        let routes = vec!["./...".to_string()];
        let schemas = vec!["./...".to_string()];

        let built_by_1_26 = go_gin_cache_key(
            &input,
            &routes,
            &schemas,
            &ExtractorIdentity::for_test("binary-built-by-go1.26.2", toolchain),
            &cx,
        );
        let built_by_1_27 = go_gin_cache_key(
            &input,
            &routes,
            &schemas,
            &ExtractorIdentity::for_test("binary-built-by-go1.27.0", toolchain),
            &cx,
        );

        let _ = std::fs::remove_dir_all(&cx.project_root);
        assert!(built_by_1_26.is_some());
        assert_ne!(
            built_by_1_26, built_by_1_27,
            "two extractors under one `go env` reading must not share a cache entry"
        );
    }

    /// The toolchain the extractor runs under is still a key input in its own right.
    ///
    /// It decides which files the build constraints select and what stdlib type information comes
    /// back, so a `GOOS`/`GOARCH`/`GOFLAGS`/`GOEXPERIMENT`/`GOFIPS140`/`GO111MODULE`/`CGO_ENABLED`/
    /// `GOTOOLCHAIN`/arch-feature change must miss the cache even when the same binary runs.
    #[test]
    fn go_gin_cache_key_changes_with_the_toolchain_the_extractor_runs_under() {
        let cx = go_module_cx("cache-key-run-toolchain");
        let input = cx.project_root.clone();
        let routes = vec!["./...".to_string()];
        let schemas = vec!["./...".to_string()];

        let darwin = go_gin_cache_key(
            &input,
            &routes,
            &schemas,
            &ExtractorIdentity::for_test("one-binary", "go1.27.0\ndarwin\narm64\n\nauto"),
            &cx,
        );
        let linux = go_gin_cache_key(
            &input,
            &routes,
            &schemas,
            &ExtractorIdentity::for_test("one-binary", "go1.27.0\nlinux\narm64\n\nauto"),
            &cx,
        );

        let _ = std::fs::remove_dir_all(&cx.project_root);
        assert!(darwin.is_some());
        assert_ne!(darwin, linux);
    }

    /// A doc-comment-only edit must change the source cache key.
    ///
    /// Regression guard for the "silent hot no-op" class of bug: prose is a real input, so
    /// editing only a handler's doc comment has to miss the cache and re-extract. The key
    /// hashes file CONTENTS (not mtimes or a file list), so this already held before doc
    /// comments existed — this test is what keeps it true.
    #[test]
    fn go_gin_cache_key_changes_when_only_a_doc_comment_changes() {
        let cx = go_module_cx("doc-comment-cache");
        let dir = cx.project_root.clone();
        let handler = dir.join("handlers.go");
        let routes = vec!["./...".to_string()];
        let schemas = vec!["./...".to_string()];

        std::fs::write(
            &handler,
            "package p\n\n// listWidgets returns widgets.\nfunc listWidgets() {}\n",
        )
        .expect("write handler");
        let before = go_gin_cache_key(&dir, &routes, &schemas, &extractor("helper"), &cx);

        // ONLY the doc comment changes; the declaration below it is byte-identical.
        std::fs::write(
            &handler,
            "package p\n\n// listWidgets returns every widget.\nfunc listWidgets() {}\n",
        )
        .expect("rewrite handler");
        let after = go_gin_cache_key(&dir, &routes, &schemas, &extractor("helper"), &cx);

        let _ = std::fs::remove_dir_all(&dir);
        assert!(before.is_some());
        assert_ne!(
            before, after,
            "a doc-comment-only edit must invalidate the source cache"
        );
    }

    /// A shared package OUTSIDE the configured input dir is still an extraction input.
    ///
    /// `go/packages` type-checks the input packages together with everything they import, so a type
    /// defined elsewhere in the module reaches the extracted schemas. Keying only on the input dir
    /// made a stale entry survive an edit to that shared package, which surfaced as false drift on a
    /// warm CI cache (issue #50). The key covers the whole enclosing module.
    #[test]
    fn go_gin_cache_key_covers_module_files_outside_the_input_dir() {
        let cx = go_module_cx("cache-key-module-scope");
        let input = cx.project_root.join("api");
        let shared = cx.project_root.join("shared");
        std::fs::create_dir_all(&input).expect("input dir");
        std::fs::create_dir_all(&shared).expect("shared dir");
        std::fs::write(input.join("routes.go"), "package api\n").expect("write routes");
        let shared_types = shared.join("types.go");
        let routes = vec!["./...".to_string()];
        let schemas = vec!["./...".to_string()];

        std::fs::write(&shared_types, "package shared\n\ntype Widget struct{}\n")
            .expect("write shared");
        let before = go_gin_cache_key(&input, &routes, &schemas, &extractor("helper"), &cx);

        std::fs::write(
            &shared_types,
            "package shared\n\ntype Widget struct{ Name string }\n",
        )
        .expect("rewrite shared");
        let after = go_gin_cache_key(&input, &routes, &schemas, &extractor("helper"), &cx);

        let _ = std::fs::remove_dir_all(&cx.project_root);
        assert!(before.is_some());
        assert_ne!(
            before, after,
            "an edit to an imported package outside the input dir must invalidate the source cache"
        );
    }

    /// The key hashes the module's build inputs, not every byte in the tree.
    ///
    /// A file `go` never compiles is not an extraction input, so it must not churn the key — that is
    /// what keeps the cache useful in a repository that also holds generated SDK output.
    #[test]
    fn go_gin_cache_key_ignores_files_go_never_compiles() {
        let cx = go_module_cx("cache-key-non-go-files");
        let input = cx.project_root.clone();
        std::fs::write(input.join("handlers.go"), "package p\n").expect("write handler");
        let generated = input.join("generated");
        std::fs::create_dir_all(&generated).expect("generated dir");
        let doc = generated.join("openapi.yaml");
        let routes = vec!["./...".to_string()];
        let schemas = vec!["./...".to_string()];

        std::fs::write(&doc, "openapi: 3.1.0\n").expect("write doc");
        let before = go_gin_cache_key(&input, &routes, &schemas, &extractor("helper"), &cx);

        std::fs::write(&doc, "openapi: 3.1.0\ninfo: {}\n").expect("rewrite doc");
        let after = go_gin_cache_key(&input, &routes, &schemas, &extractor("helper"), &cx);

        let _ = std::fs::remove_dir_all(&cx.project_root);
        assert!(before.is_some());
        assert_eq!(
            before, after,
            "a file the Go toolchain never compiles is not a source-analysis input"
        );
    }

    /// Two input dirs inside ONE module hash the same tree, so the input must be part of the key.
    #[test]
    fn go_gin_cache_key_separates_two_inputs_in_one_module() {
        let cx = go_module_cx("cache-key-two-inputs");
        let first_input = cx.project_root.join("api");
        let second_input = cx.project_root.join("admin");
        std::fs::create_dir_all(&first_input).expect("first input dir");
        std::fs::create_dir_all(&second_input).expect("second input dir");
        let routes = vec!["./...".to_string()];
        let schemas = vec!["./...".to_string()];

        let first = go_gin_cache_key(&first_input, &routes, &schemas, &extractor("helper"), &cx);
        let second = go_gin_cache_key(&second_input, &routes, &schemas, &extractor("helper"), &cx);

        let _ = std::fs::remove_dir_all(&cx.project_root);
        assert!(first.is_some());
        assert_ne!(first, second);
    }

    /// The toolchain identity names the toolchain and is stable across calls.
    ///
    /// It is part of the key because `go/packages` type-checks with whatever `go` is on PATH: the
    /// stdlib type information and the build constraints that pick which files compile both come
    /// from there. An identity that drifted between two calls would also destroy every cache hit.
    /// A Go workspace puts other modules in scope, so one module directory no longer bounds the
    /// inputs ⇒ no cache at all.
    #[test]
    fn go_gin_cache_key_is_absent_inside_a_go_workspace() {
        let cx = go_module_cx("cache-key-go-workspace");
        let input = cx.project_root.clone();
        std::fs::write(input.join("handlers.go"), "package p\n").expect("write handler");
        let routes = vec!["./...".to_string()];
        let schemas = vec!["./...".to_string()];
        assert!(go_gin_cache_key(&input, &routes, &schemas, &extractor("helper"), &cx).is_some());

        std::fs::write(input.join("go.work"), "go 1.22\n\nuse .\n").expect("write go.work");
        let key = go_gin_cache_key(&input, &routes, &schemas, &extractor("helper"), &cx);

        let _ = std::fs::remove_dir_all(&cx.project_root);
        assert!(
            key.is_none(),
            "workspace mode resolves imports across modules, so one module does not bound the inputs"
        );
    }

    /// An input that can leave the project root is not a tree gnr8 can bound ⇒ no cache at all.
    #[test]
    fn go_gin_cache_key_is_absent_for_an_input_outside_the_project() {
        let cx = go_module_cx("cache-key-escaping-input");
        let escaping = cx.project_root.join("..").join("elsewhere");

        let key = go_gin_cache_key(&escaping, &[], &[], &extractor("helper"), &cx);

        let _ = std::fs::remove_dir_all(&cx.project_root);
        assert!(
            key.is_none(),
            "an input that escapes the project root must produce no cache key"
        );
    }

    /// A `replace` compiles a directory in place of a module, so it is part of the input surface.
    ///
    /// The scope walk stops at the module directory, so a replacement that leaves it names sources
    /// no other part of the key covers: editing them would leave the key — and therefore the graph
    /// gnr8 reports — exactly where it was, and the machine-global store would answer a second
    /// checkout with the first one's analysis. The key hashes those directories too, so it moves
    /// when they do, and a replacement gnr8 cannot enumerate produces no key at all.
    #[test]
    fn go_gin_cache_key_covers_the_directories_go_mod_replaces_a_module_with() {
        let cx = go_module_cx("cache-key-replace");
        let input = cx.project_root.clone();
        let go_mod = input.join("go.mod");
        let outside = cx.project_root.join("..").join(format!(
            "gnr8-cache-key-replace-shared-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&outside).expect("create the replaced module");
        std::fs::write(outside.join("go.mod"), "module example.com/shared\n").expect("go.mod");
        std::fs::write(outside.join("shared.go"), "package shared\n").expect("shared.go");
        let routes = vec!["./...".to_string()];
        let schemas = vec!["./...".to_string()];
        let key = || go_gin_cache_key(&input, &routes, &schemas, &extractor("helper"), &cx);

        // Nothing replaced: the module's own tree is the whole surface.
        std::fs::write(&go_mod, "module example.com/app\n\ngo 1.22\n").expect("go.mod");
        let plain = key();

        // A module path and version on the right is not a directory — `go.sum` pins that by content.
        std::fs::write(
            &go_mod,
            "module example.com/app\n\ngo 1.22\n\nreplace example.com/x => example.com/y v1.3.0\n",
        )
        .expect("go.mod");
        assert!(key().is_some(), "a module replacement must still key");

        // A directory outside the module is part of the replacement manifest summary (so editing
        // its `go.mod` moves the base key) and its Go sources are verified via per-entry
        // replacement digests whenever the replaced module is in the loaded closure.
        let directive = format!(
            "module example.com/app\n\ngo 1.22\n\nreplace example.com/shared => {}\n",
            outside.to_string_lossy().replace('\\', "/")
        );
        std::fs::write(&go_mod, &directive).expect("go.mod");
        let with_replacement = key();
        std::fs::write(
            outside.join("go.mod"),
            "module example.com/shared\n\ngo 1.22\n",
        )
        .expect("edit replaced go.mod");
        let after_editing_manifest = key();

        let surface_before = go_gin_scope_surface(&input, &cx).expect("surface before edit");
        let loaded_modules = vec![
            "example.com/app".to_string(),
            "example.com/shared".to_string(),
        ];
        let summary = super::compute_used_replacement_digests(
            &surface_before,
            &loaded_modules,
            &[],
            &routes,
            &schemas,
            &cx.project_root,
        )
        .expect("compute used replacements");
        let recorded_entry = GoGinSourceCacheEntry {
            version: super::GO_GIN_SOURCE_CACHE_VERSION,
            key: after_editing_manifest.clone().expect("manifest key"),
            resolved_closure: summary.resolved_closure,
            used_replacements: summary.used_replacements,
            external_root_deps: super::ExternalRootDepsDigest::empty(),
            local_binding: None,
            graph: ApiGraph::default(),
        };
        assert!(super::verify_replacement_digests(
            &recorded_entry,
            &surface_before,
            &cx.project_root
        ));

        std::fs::write(
            outside.join("shared.go"),
            "package shared\n\ntype T struct{}\n",
        )
        .expect("shared.go");
        let surface_after = go_gin_scope_surface(&input, &cx).expect("surface after edit");
        let valid_after_source_edit =
            super::verify_replacement_digests(&recorded_entry, &surface_after, &cx.project_root);

        // A replacement gnr8 cannot enumerate leaves the surface unprovable.
        std::fs::remove_dir_all(&outside).expect("remove the replaced module");
        let missing = key();

        let _ = std::fs::remove_dir_all(&cx.project_root);
        let _ = std::fs::remove_dir_all(&outside);
        assert!(plain.is_some(), "a module with no replacement must key");
        assert!(with_replacement.is_some(), "a replaced directory must key");
        assert_ne!(
            plain, with_replacement,
            "the replaced directory is part of the surface the key names"
        );
        assert_ne!(
            with_replacement, after_editing_manifest,
            "editing a replaced module's go.mod manifest must move the base cache key"
        );
        assert!(
            !valid_after_source_edit,
            "editing a used replaced directory's Go source must invalidate the recorded entry"
        );
        assert!(
            missing.is_none(),
            "a replacement that cannot be enumerated must produce no cache key"
        );
    }

    /// A replacement pointing back inside the module still keys, over the tree the walk already found.
    ///
    /// This is the shape `fixtures/gin-contract-regression` uses (`replace … => ./ginstub`): the
    /// replaced directory is part of the module, so hashing the replacements adds nothing to the
    /// surface and must not cost the cache. The key still moves, because the directive itself is a
    /// line of the `go.mod` the key already hashes.
    #[test]
    fn a_replacement_inside_the_module_still_keys() {
        let cx = go_module_cx("cache-key-replace-inside");
        let input = cx.project_root.clone();
        std::fs::create_dir_all(input.join("ginstub")).expect("create the stub");
        std::fs::write(input.join("ginstub/go.mod"), "module example.com/stub\n").expect("go.mod");
        std::fs::write(input.join("ginstub/stub.go"), "package stub\n").expect("stub.go");
        let routes = vec!["./...".to_string()];
        let schemas = vec!["./...".to_string()];
        let key = || go_gin_cache_key(&input, &routes, &schemas, &extractor("helper"), &cx);

        std::fs::write(input.join("go.mod"), "module example.com/app\n\ngo 1.22\n")
            .expect("go.mod");
        let plain = key();
        std::fs::write(
            input.join("go.mod"),
            "module example.com/app\n\ngo 1.22\n\nreplace example.com/stub => ./ginstub\n",
        )
        .expect("go.mod");
        let replaced = key();

        let _ = std::fs::remove_dir_all(&cx.project_root);
        assert!(plain.is_some() && replaced.is_some());
        assert_ne!(
            plain, replaced,
            "the directive itself lives in go.mod, which the key already hashes"
        );
    }

    /// A module rooted above the project has inputs gnr8 cannot enumerate ⇒ no cache at all.
    #[test]
    fn go_gin_cache_key_is_absent_without_an_enclosing_module_in_the_project() {
        let root =
            std::env::temp_dir().join(format!("gnr8-cache-key-no-module-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("temp project root");
        let cx = Cx::new(root.clone());

        let key = go_gin_cache_key(&root, &[], &[], &extractor("helper"), &cx);

        let _ = std::fs::remove_dir_all(&root);
        assert!(
            key.is_none(),
            "an unprovable input surface must produce no cache key"
        );
    }

    /// An entry that does not record THIS run's key is untrusted input: discard it, never read it.
    #[test]
    fn go_gin_cache_entry_recorded_under_another_key_is_discarded() {
        let cx = go_module_cx("cache-entry-foreign-key");
        let key = "a".repeat(64);
        let path = go_gin_cache_path(&cx, &key);
        std::fs::create_dir_all(path.parent().expect("cache parent")).expect("cache dir");
        let graph = ApiGraph::default();
        save_go_gin_cache(&cx, &"b".repeat(64), None, &graph);
        let foreign = go_gin_cache_path(&cx, &"b".repeat(64));
        std::fs::copy(&foreign, &path).expect("plant a foreign entry under this key");

        let loaded = load_go_gin_cache(&cx, &key, None, None, None);

        let missing = !path.exists();
        let _ = std::fs::remove_dir_all(&cx.project_root);
        assert!(loaded.is_none(), "a foreign entry must never be returned");
        assert!(missing, "a foreign entry must be discarded from the cache");
    }

    /// A machine's store answers a checkout that never computed the analysis itself.
    #[test]
    fn a_stored_analysis_answers_a_checkout_that_has_none_and_lands_in_its_own_cache() {
        let produced = go_module_cx("cache-store-produced");
        let consumed = go_module_cx("cache-store-consumed");
        let store = crate::store::Store::at(produced.project_root.join("store"));
        let key = "d".repeat(64);
        save_go_gin_cache(&produced, &key, Some(&store), &ApiGraph::default());

        let loaded = load_go_gin_cache(&consumed, &key, Some(&store), None, None);

        let landed = go_gin_cache_path(&consumed, &key).is_file();
        let _ = std::fs::remove_dir_all(&produced.project_root);
        let _ = std::fs::remove_dir_all(&consumed.project_root);
        assert!(loaded.is_some(), "a stored entry must answer under its key");
        assert!(
            landed,
            "a store hit must leave the checkout in the state a local recompute would have"
        );
    }

    /// A store entry that does not record THIS key is untrusted input, exactly as a local one is.
    #[test]
    fn a_stored_entry_recorded_under_another_key_is_discarded() {
        let cx = go_module_cx("cache-store-foreign-key");
        let store = crate::store::Store::at(cx.project_root.join("store"));
        let recorded = "e".repeat(64);
        save_go_gin_cache(&cx, &recorded, Some(&store), &ApiGraph::default());
        let planted = "f".repeat(64);
        let bytes = store
            .read(crate::store::Namespace::GoGinSource, &recorded)
            .expect("the entry must have been published");
        store.publish(crate::store::Namespace::GoGinSource, &planted, &bytes);
        let _ = std::fs::remove_dir_all(cx.project_root.join(".gnr8"));

        let loaded = load_go_gin_cache(&cx, &planted, Some(&store), None, None);

        let discarded = store
            .read(crate::store::Namespace::GoGinSource, &planted)
            .is_none();
        let landed = go_gin_cache_path(&cx, &planted).exists();
        let _ = std::fs::remove_dir_all(&cx.project_root);
        assert!(loaded.is_none(), "a foreign entry must never be returned");
        assert!(
            discarded,
            "a foreign entry must be discarded from the store"
        );
        assert!(
            !landed,
            "a foreign entry must not be written into a checkout"
        );
    }

    /// With no store, the analysis cache is exactly the project's own — nothing else is consulted.
    #[test]
    fn without_a_store_only_the_checkouts_own_cache_answers() {
        let produced = go_module_cx("cache-store-absent-produced");
        let consumed = go_module_cx("cache-store-absent-consumed");
        let store = crate::store::Store::at(produced.project_root.join("store"));
        let key = "a".repeat(64);
        save_go_gin_cache(&produced, &key, None, &ApiGraph::default());

        let shared = store.read(crate::store::Namespace::GoGinSource, &key);
        let loaded = load_go_gin_cache(&consumed, &key, Some(&store), None, None);

        let _ = std::fs::remove_dir_all(&produced.project_root);
        let _ = std::fs::remove_dir_all(&consumed.project_root);
        assert!(shared.is_none(), "no store means nothing is published");
        assert!(loaded.is_none(), "no store means nothing is shared");
    }

    /// A same-key entry round-trips, so the fix keeps the cache useful.
    #[test]
    fn go_gin_cache_entry_round_trips_under_its_own_key() {
        let cx = go_module_cx("cache-entry-round-trip");
        let key = "c".repeat(64);
        save_go_gin_cache(&cx, &key, None, &ApiGraph::default());

        let loaded = load_go_gin_cache(&cx, &key, None, None, None);

        let _ = std::fs::remove_dir_all(&cx.project_root);
        assert!(loaded.is_some(), "an entry must load under its own key");
    }

    fn span() -> SourceSpan {
        SourceSpan {
            file: "handlers.go".to_string(),
            start_line: 10,
            end_line: 20,
        }
    }

    fn bodyless_response(status: u16) -> Response {
        Response {
            status,
            body: None,
            body_kind: "empty".to_string(),
            content_type: None,
            content_types: Vec::new(),
            headers: Vec::new(),
        }
    }

    fn diagnostic(
        code: &str,
        category: DiagnosticCategory,
        message: &str,
        file: &str,
        line: u32,
    ) -> Diagnostic {
        Diagnostic::new(
            code,
            category,
            "WARN",
            message,
            SourceSpan {
                file: file.to_string(),
                start_line: line,
                end_line: line,
            },
        )
    }

    /// A minimal `Operation` for selector tests: only id/method/path vary, everything else
    /// is the neutral default. Keeps the selector assertions readable and means a new
    /// `Operation` field is a one-line change here rather than N literal edits.
    fn selector_test_operation(id: &str, method: &str, path: &str) -> Operation {
        Operation {
            id: id.to_string(),
            method: method.to_string(),
            path: path.to_string(),
            handler: id.to_string(),
            summary: None,
            description: None,
            group: None,
            middleware: Vec::new(),
            params: vec![],
            request_body: None,
            request_body_required: true,
            request_body_content_type: None,
            request_body_variants: Vec::new(),
            responses: vec![],
            security: Vec::new(),
            security_overrides_global: false,
            provenance: span(),
        }
    }

    #[test]
    fn source_prefix_selector_matches_provenance_file_exactly() {
        let mut operation = selector_test_operation("listBooks", "GET", "/books");
        operation.provenance.file = "internal/books/list.rs".to_string();

        assert!(operation_selector_matches(
            &OperationSelector::source_prefix("internal/books/"),
            &operation,
            ""
        ));
        assert!(!operation_selector_matches(
            &OperationSelector::source_prefix("Internal/books/"),
            &operation,
            ""
        ));
        assert!(!operation_selector_matches(
            &OperationSelector::source_prefix("books/"),
            &operation,
            ""
        ));
    }

    fn grouped_test_operation(
        id: &str,
        method: &str,
        path: &str,
        group: Option<&str>,
        file: &str,
    ) -> Operation {
        Operation {
            id: id.to_string(),
            method: method.to_string(),
            path: path.to_string(),
            handler: id.to_string(),
            summary: None,
            description: None,
            group: group.map(str::to_string),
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
                file: file.to_string(),
                start_line: 1,
                end_line: 1,
            },
        }
    }

    fn query_param(name: &str, required: bool) -> Param {
        Param {
            name: name.to_string(),
            location: "query".to_string(),
            required,
            schema: Type::Primitive(Prim::String),
            constraints: crate::analyze::facts::Constraints::default(),
            item_constraints: crate::analyze::facts::Constraints::default(),
            default: None,
            style: None,
            explode: None,
            allow_reserved: false,
            description: None,
            example: None,
            openapi_content: None,
            openapi_fields: Vec::new(),
            provenance: span(),
        }
    }

    fn temp_project(name: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("gnr8-static-{name}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn transforms_set_graph_metadata() {
        let mut ir = ApiGraph::default();
        SetBasePath::new("/books").apply(&mut ir, &cx()).unwrap();
        SetTitle::new("Bookstore API")
            .apply(&mut ir, &cx())
            .unwrap();
        ApplySecurity::api_key("ApiKeyAuth", "X-API-Key")
            .apply(&mut ir, &cx())
            .unwrap();
        assert_eq!(ir.base_path, "/books");
        assert_eq!(ir.title, "Bookstore API");
        assert_eq!(ir.security.len(), 1);
        let s = &ir.security[0];
        assert_eq!(s.id, "ApiKeyAuth");
        assert_eq!(s.kind, "apiKey");
        assert_eq!(s.location, "header");
        assert_eq!(s.name, "X-API-Key");
    }

    #[test]
    fn language_sources_report_input_roots_for_the_doctor_probe() {
        let root = temp_project("source-roots");
        let cx = Cx::new(&root);

        assert_eq!(
            source_input_roots(&BuiltinSource::FastApi(FastApi::new().inputs(["api"])), &cx),
            Some(vec![root.join("api")])
        );
        assert_eq!(
            source_input_roots(
                &BuiltinSource::Flask(Flask::new().inputs(["flask_app"])),
                &cx
            ),
            Some(vec![root.join("flask_app")])
        );
        assert_eq!(
            source_input_roots(&BuiltinSource::NestJs(NestJs::new().inputs(["src"])), &cx),
            Some(vec![root.join("src")])
        );
        assert_eq!(
            source_input_roots(&BuiltinSource::GoGin(GoGin::new()), &cx),
            None,
            "a source with no single input declares no root to probe"
        );
    }

    #[test]
    fn apply_security_can_scope_schemes_to_routes_and_methods() {
        let mut ir = ApiGraph {
            base_path: "/v1".to_string(),
            operations: vec![
                Operation {
                    id: "activeSchool".to_string(),
                    method: "GET".to_string(),
                    path: "/schools/active/profile".to_string(),
                    handler: "activeSchool".to_string(),
                    summary: None,
                    description: None,
                    group: None,
                    middleware: Vec::new(),
                    params: vec![],
                    request_body: None,
                    request_body_required: true,
                    request_body_content_type: None,
                    request_body_variants: Vec::new(),
                    responses: vec![bodyless_response(204)],
                    security: Vec::new(),
                    security_overrides_global: false,
                    provenance: span(),
                },
                Operation {
                    id: "createItem".to_string(),
                    method: "POST".to_string(),
                    path: "/items".to_string(),
                    handler: "createItem".to_string(),
                    summary: None,
                    description: None,
                    group: None,
                    middleware: Vec::new(),
                    params: vec![],
                    request_body: None,
                    request_body_required: true,
                    request_body_content_type: None,
                    request_body_variants: Vec::new(),
                    responses: vec![bodyless_response(204)],
                    security: Vec::new(),
                    security_overrides_global: false,
                    provenance: span(),
                },
                Operation {
                    id: "activeWrite".to_string(),
                    method: "PATCH".to_string(),
                    path: "/schools/active/items".to_string(),
                    handler: "activeWrite".to_string(),
                    summary: None,
                    description: None,
                    group: None,
                    middleware: Vec::new(),
                    params: vec![],
                    request_body: None,
                    request_body_required: true,
                    request_body_content_type: None,
                    request_body_variants: Vec::new(),
                    responses: vec![bodyless_response(204)],
                    security: Vec::new(),
                    security_overrides_global: false,
                    provenance: span(),
                },
            ],
            ..ApiGraph::default()
        };

        ApplySecurity::api_key("ActiveSchoolAuth", "X-Plint-School-Id")
            .when_path_prefix("/v1/schools/active/")
            .apply(&mut ir, &cx())
            .unwrap();
        ApplySecurity::api_key("CSRFAuth", "X-CSRF-Token")
            .when_methods(["POST", "PUT", "PATCH", "DELETE"])
            .apply(&mut ir, &cx())
            .unwrap();

        assert_eq!(ir.security.len(), 2);
        assert!(ir.security.iter().all(|scheme| !scheme.global));
        assert_eq!(ir.operations[0].security, vec!["ActiveSchoolAuth"]);
        assert_eq!(ir.operations[1].security, vec!["CSRFAuth"]);
        assert_eq!(
            ir.operations[2].security,
            vec!["ActiveSchoolAuth", "CSRFAuth"]
        );

        let mut out = Artifacts::new();
        OpenApi31::new()
            .to("openapi.yaml")
            .generate(&ir, &mut out, &cx(), None)
            .unwrap();
        let yaml = out.files()[0].text.as_str();
        assert!(!yaml.starts_with("security:"), "{yaml}");
        assert!(yaml.contains("ActiveSchoolAuth: []"), "{yaml}");
        assert!(yaml.contains("CSRFAuth: []"), "{yaml}");
        assert!(
            yaml.contains("        - ActiveSchoolAuth: []\n          CSRFAuth: []"),
            "{yaml}"
        );
    }

    #[test]
    fn apply_security_can_scope_schemes_to_source_middleware() {
        let mut ir = ApiGraph {
            operations: vec![
                Operation {
                    id: "openActiveFile".to_string(),
                    method: "GET".to_string(),
                    path: "/v1/schools/active/files/{fileId}/open".to_string(),
                    handler: "openActiveFile".to_string(),
                    summary: None,
                    description: None,
                    group: Some("files".to_string()),
                    middleware: vec!["RequireActiveSchool".to_string()],
                    params: vec![],
                    request_body: None,
                    request_body_required: true,
                    request_body_content_type: None,
                    request_body_variants: Vec::new(),
                    responses: vec![],
                    security: Vec::new(),
                    security_overrides_global: false,
                    provenance: span(),
                },
                Operation {
                    id: "createActiveFile".to_string(),
                    method: "POST".to_string(),
                    path: "/v1/schools/active/files".to_string(),
                    handler: "createActiveFile".to_string(),
                    summary: None,
                    description: None,
                    group: Some("files".to_string()),
                    middleware: vec!["RequireActiveSchool".to_string(), "RequireCSRF".to_string()],
                    params: vec![],
                    request_body: None,
                    request_body_required: true,
                    request_body_content_type: None,
                    request_body_variants: Vec::new(),
                    responses: vec![],
                    security: Vec::new(),
                    security_overrides_global: false,
                    provenance: span(),
                },
                Operation {
                    id: "exportAdmin".to_string(),
                    method: "GET".to_string(),
                    path: "/v1/admin/export/{exportId}".to_string(),
                    handler: "exportAdmin".to_string(),
                    summary: None,
                    description: None,
                    group: Some("admin".to_string()),
                    middleware: vec!["Auth.RequireActor".to_string()],
                    params: vec![],
                    request_body: None,
                    request_body_required: true,
                    request_body_content_type: None,
                    request_body_variants: Vec::new(),
                    responses: vec![],
                    security: Vec::new(),
                    security_overrides_global: false,
                    provenance: span(),
                },
            ],
            ..ApiGraph::default()
        };

        ApplySecurity::api_key("ActiveSchoolAuth", "X-School-Id")
            .when_middleware("RequireActiveSchool")
            .apply(&mut ir, &cx())
            .unwrap();
        ApplySecurity::api_key("CSRFAuth", "X-CSRF-Token")
            .when_middleware("RequireCSRF")
            .apply(&mut ir, &cx())
            .unwrap();
        ApplySecurity::api_key("ActorAuth", "Authorization")
            .when_middleware("RequireActor")
            .apply(&mut ir, &cx())
            .unwrap();

        assert_eq!(ir.operations[0].security, vec!["ActiveSchoolAuth"]);
        assert_eq!(
            ir.operations[1].security,
            vec!["ActiveSchoolAuth", "CSRFAuth"]
        );
        assert_eq!(ir.operations[2].security, vec!["ActorAuth"]);
    }

    #[test]
    fn apply_security_accepts_reusable_composed_operation_selectors() {
        let active_school = OperationSelector::any([
            OperationSelector::path_prefix("/v1/schools/active/"),
            OperationSelector::path_prefix("/v1/import-jobs/"),
        ]);
        let mutating = OperationSelector::methods(["POST", "PUT", "PATCH", "DELETE"]);

        let mut ir = ApiGraph {
            operations: vec![
                selector_test_operation("readActive", "GET", "/v1/schools/active/files"),
                selector_test_operation("createActive", "POST", "/v1/schools/active/files"),
                selector_test_operation(
                    "deleteGovernance",
                    "DELETE",
                    "/v1/governance/legal-holds/book/1",
                ),
                selector_test_operation(
                    "readGovernance",
                    "GET",
                    "/v1/governance/legal-holds/book/1",
                ),
            ],
            ..ApiGraph::default()
        };

        ApplySecurity::api_key("ActiveSchoolAuth", "X-Plint-School-Id")
            .when(active_school.clone())
            .apply(&mut ir, &cx())
            .unwrap();
        ApplySecurity::api_key("CSRFAuth", "X-CSRF-Token")
            .when(OperationSelector::all([
                OperationSelector::any([
                    active_school,
                    OperationSelector::path_prefix("/v1/governance/"),
                ]),
                mutating,
            ]))
            .apply(&mut ir, &cx())
            .unwrap();

        assert_eq!(ir.operations[0].security, vec!["ActiveSchoolAuth"]);
        assert_eq!(
            ir.operations[1].security,
            vec!["ActiveSchoolAuth", "CSRFAuth"]
        );
        assert_eq!(ir.operations[2].security, vec!["CSRFAuth"]);
        assert!(
            ir.operations[3].security.is_empty(),
            "{:?}",
            ir.operations[3].security
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn api_overrides_can_patch_query_body_binary_and_sse_facts() {
        let mut ir = ApiGraph {
            schemas: vec![
                Schema {
                    id: "app.MarkReadRequest".to_string(),
                    name: "MarkReadRequest".to_string(),
                    body: Type::Object(vec![]),
                    enum_source_order: Vec::new(),
                    provenance: span(),
                },
                Schema {
                    id: "app.SyncStreamEnvelope".to_string(),
                    name: "SyncStreamEnvelope".to_string(),
                    body: Type::Object(vec![]),
                    enum_source_order: Vec::new(),
                    provenance: span(),
                },
            ],
            operations: vec![
                Operation {
                    id: "markRead".to_string(),
                    method: "PATCH".to_string(),
                    path: "/conversations/{conversationId}/read".to_string(),
                    handler: "markRead".to_string(),
                    summary: None,
                    description: None,
                    group: None,
                    middleware: Vec::new(),
                    params: vec![],
                    request_body: Some(SchemaRef {
                        ref_id: "app.MarkReadRequest".to_string(),
                        provenance: None,
                    }),
                    request_body_required: true,
                    request_body_content_type: Some("application/json".to_string()),
                    request_body_variants: Vec::new(),
                    responses: vec![bodyless_response(204)],
                    security: Vec::new(),
                    security_overrides_global: false,
                    provenance: span(),
                },
                Operation {
                    id: "download".to_string(),
                    method: "GET".to_string(),
                    path: "/files/{fileId}/download".to_string(),
                    handler: "download".to_string(),
                    summary: None,
                    description: None,
                    group: None,
                    middleware: Vec::new(),
                    params: vec![],
                    request_body: None,
                    request_body_required: true,
                    request_body_content_type: None,
                    request_body_variants: Vec::new(),
                    responses: vec![],
                    security: Vec::new(),
                    security_overrides_global: false,
                    provenance: span(),
                },
                Operation {
                    id: "stream".to_string(),
                    method: "GET".to_string(),
                    path: "/sync/stream".to_string(),
                    handler: "stream".to_string(),
                    summary: None,
                    description: None,
                    group: None,
                    middleware: Vec::new(),
                    params: vec![],
                    request_body: None,
                    request_body_required: true,
                    request_body_content_type: None,
                    request_body_variants: Vec::new(),
                    responses: vec![],
                    security: Vec::new(),
                    security_overrides_global: false,
                    provenance: span(),
                },
            ],
            ..ApiGraph::default()
        };

        ApiOverrides::new()
            .parameter(
                OperationSelector::patch("/conversations/{conversationId}/read"),
                ParameterOverride::add_if_missing(
                    RequestParameter::query("limit", Type::integer())
                        .optional()
                        .default(LiteralValue::Number("5".to_string())),
                ),
            )
            .request_body("PATCH", "/conversations/{conversationId}/read")
            .optional()
            .binary_response("GET", "/files/{fileId}/download", 200)
            .sse_response("GET", "/sync/stream")
            .event_schema("SyncStreamEnvelope")
            .apply(&mut ir, &cx())
            .unwrap();

        assert!(!ir.operations[0].request_body_required);
        assert_eq!(ir.operations[0].params[0].name, "limit");
        assert_eq!(ir.operations[1].responses[0].body_kind, "binary");
        assert_eq!(ir.operations[2].responses[0].body_kind, "sse");

        let mut out = Artifacts::new();
        OpenApi31::new()
            .to("openapi.yaml")
            .generate(&ir, &mut out, &cx(), None)
            .unwrap();
        let yaml = out.files()[0].text.as_str();
        assert!(yaml.contains("required: false"), "{yaml}");
        assert!(yaml.contains("default: 5"), "{yaml}");
        assert!(yaml.contains("format: binary"), "{yaml}");
        assert!(yaml.contains("text/event-stream"), "{yaml}");
        assert!(
            yaml.contains("'#/components/schemas/SyncStreamEnvelope'"),
            "{yaml}"
        );
    }

    #[test]
    fn typed_parameter_override_modes_preserve_wire_metadata_and_fail_stale_changes() {
        let mut ir = ApiGraph {
            operations: vec![grouped_test_operation(
                "search",
                "GET",
                "/search",
                None,
                "search.go",
            )],
            ..ApiGraph::default()
        };
        let statuses = RequestParameter::query(
            "statuses",
            Type::array(Type::enumeration(["open", "closed"])),
        )
        .style("form")
        .explode(true);
        ApiOverrides::new()
            .parameter(
                OperationSelector::get("/search"),
                ParameterOverride::add_if_missing(statuses),
            )
            .apply(&mut ir, &cx())
            .unwrap();
        assert_eq!(ir.operations[0].params[0].style.as_deref(), Some("form"));
        assert_eq!(ir.operations[0].params[0].explode, Some(true));

        ApiOverrides::new()
            .parameter(
                OperationSelector::get("/search"),
                ParameterOverride::correct_existing(
                    RequestParameter::query(
                        "statuses",
                        Type::array(Type::enumeration(["open", "closed"])),
                    )
                    .required()
                    .style("form")
                    .explode(true),
                ),
            )
            .apply(&mut ir, &cx())
            .unwrap();
        assert!(ir.operations[0].params[0].required);

        let redundant = ApiOverrides::new()
            .parameter(
                OperationSelector::get("/search"),
                ParameterOverride::correct_existing(
                    RequestParameter::query(
                        "statuses",
                        Type::array(Type::enumeration(["open", "closed"])),
                    )
                    .required()
                    .style("form")
                    .explode(true),
                ),
            )
            .apply(&mut ir, &cx())
            .unwrap_err();
        assert!(redundant.to_string().contains("redundant"), "{redundant}");

        let stale = ApiOverrides::new()
            .parameter(
                OperationSelector::get("/missing"),
                ParameterOverride::add_if_missing(RequestParameter::query(
                    "limit",
                    Type::integer(),
                )),
            )
            .apply(&mut ir, &cx())
            .unwrap_err();
        assert!(stale.to_string().contains("did not match"), "{stale}");
    }

    #[test]
    fn typed_parameter_overrides_use_name_and_location_identity() {
        let mut ir = ApiGraph {
            operations: vec![grouped_test_operation(
                "getItem",
                "GET",
                "/items/{id}",
                None,
                "items.go",
            )],
            ..ApiGraph::default()
        };
        let selector = OperationSelector::get("/items/{id}");
        ApiOverrides::new()
            .parameter(
                selector.clone(),
                ParameterOverride::add_if_missing(RequestParameter::path("id", Type::uuid())),
            )
            .parameter(
                selector.clone(),
                ParameterOverride::add_if_missing(RequestParameter::query("id", Type::integer())),
            )
            .apply(&mut ir, &cx())
            .unwrap();

        ApiOverrides::new()
            .parameter(
                selector.clone(),
                ParameterOverride::correct_existing(
                    RequestParameter::query("id", Type::integer()).required(),
                ),
            )
            .apply(&mut ir, &cx())
            .unwrap();
        ApiOverrides::new()
            .parameter(
                selector,
                ParameterOverride::replace(RequestParameter::query("id", Type::boolean())),
            )
            .apply(&mut ir, &cx())
            .unwrap();

        let params = &ir.operations[0].params;
        assert_eq!(params.len(), 2);
        let path = params
            .iter()
            .find(|param| param.location == "path")
            .unwrap();
        let query = params
            .iter()
            .find(|param| param.location == "query")
            .unwrap();
        assert_eq!(path.schema, Type::uuid());
        assert_eq!(query.schema, Type::boolean());
    }

    #[test]
    fn metadata_response_and_security_overrides_preserve_exact_openapi_contract() {
        let mut ir = ApiGraph {
            operations: vec![grouped_test_operation(
                "refresh",
                "POST",
                "/user/refresh",
                None,
                "auth.go",
            )],
            schemas: vec![Schema {
                id: "dto.AuthSessionUser".to_string(),
                name: "AuthSessionUser".to_string(),
                body: Type::Object(Vec::new()),
                enum_source_order: Vec::new(),
                provenance: span(),
            }],
            ..ApiGraph::default()
        };
        ApplySecurity::bearer("UserJWT")
            .apply(&mut ir, &cx())
            .unwrap();
        ApplySecurity::api_key("SandboxJWT", "X-Sandbox-JWT")
            .apply(&mut ir, &cx())
            .unwrap();
        OpenApiMetadata::new()
            .title("OAIZ API")
            .version("1.0.0")
            .description("Existing public contract")
            .terms_of_service("https://oaiz.example/terms")
            .contact(crate::graph::OpenApiContact::new().email("api@oaiz.example"))
            .license(crate::graph::OpenApiLicense::new("Proprietary"))
            .server("https://api.oaiz.example")
            .apply(&mut ir, &cx())
            .unwrap();
        ApiOverrides::new()
            .response(
                OperationSelector::post("/user/refresh"),
                ResponseOverride::status(200)
                    .json_schema("dto.AuthSessionUser")
                    .media_type("application/vnd.oaiz+json"),
            )
            .response(
                OperationSelector::post("/user/refresh"),
                ResponseOverride::status(204).empty(),
            )
            .security(
                OperationSelector::post("/user/refresh"),
                SecurityOverride::alternatives(vec![
                    vec!["SandboxJWT"],
                    vec!["SandboxJWT", "UserJWT"],
                ]),
            )
            .apply(&mut ir, &cx())
            .unwrap();

        let yaml = crate::lower::to_openapi(&ir, &ir.title, "/", &ir.security).unwrap();
        assert!(
            yaml.contains("description: Existing public contract"),
            "{yaml}"
        );
        assert!(yaml.contains("url: 'https://api.oaiz.example'"), "{yaml}");
        assert!(yaml.contains("application/vnd.oaiz+json"), "{yaml}");
        assert!(yaml.contains("'204':"), "{yaml}");
        assert!(yaml.contains("- SandboxJWT: []"), "{yaml}");
        assert!(yaml.contains("  UserJWT: []"), "{yaml}");
        assert!(ir
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "override.security.replaced"));
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "single request-body override scenario verifies create, replace, and optional semantics"
    )]
    fn api_overrides_can_create_and_replace_typed_request_bodies() {
        let mut ir = ApiGraph {
            schemas: vec![
                Schema {
                    id: "app.ImportBooksRequest".to_string(),
                    name: "ImportBooksRequest".to_string(),
                    body: Type::Object(vec![]),
                    enum_source_order: Vec::new(),
                    provenance: span(),
                },
                Schema {
                    id: "app.OAuthTokenRequest".to_string(),
                    name: "OAuthTokenRequest".to_string(),
                    body: Type::Object(vec![]),
                    enum_source_order: Vec::new(),
                    provenance: span(),
                },
                Schema {
                    id: "app.UploadRequest".to_string(),
                    name: "UploadRequest".to_string(),
                    body: Type::Object(vec![]),
                    enum_source_order: Vec::new(),
                    provenance: span(),
                },
            ],
            operations: vec![
                Operation {
                    id: "importBooks".to_string(),
                    method: "POST".to_string(),
                    path: "/books/import".to_string(),
                    handler: "importBooks".to_string(),
                    summary: None,
                    description: None,
                    group: None,
                    middleware: Vec::new(),
                    params: vec![],
                    request_body: None,
                    request_body_required: true,
                    request_body_content_type: None,
                    request_body_variants: Vec::new(),
                    responses: vec![],
                    security: Vec::new(),
                    security_overrides_global: false,
                    provenance: span(),
                },
                Operation {
                    id: "token".to_string(),
                    method: "POST".to_string(),
                    path: "/oauth/token".to_string(),
                    handler: "token".to_string(),
                    summary: None,
                    description: None,
                    group: None,
                    middleware: Vec::new(),
                    params: vec![],
                    request_body: None,
                    request_body_required: true,
                    request_body_content_type: None,
                    request_body_variants: Vec::new(),
                    responses: vec![],
                    security: Vec::new(),
                    security_overrides_global: false,
                    provenance: span(),
                },
                Operation {
                    id: "upload".to_string(),
                    method: "POST".to_string(),
                    path: "/files/upload".to_string(),
                    handler: "upload".to_string(),
                    summary: None,
                    description: None,
                    group: None,
                    middleware: Vec::new(),
                    params: vec![],
                    request_body: Some(SchemaRef {
                        ref_id: "app.ImportBooksRequest".to_string(),
                        provenance: None,
                    }),
                    request_body_required: true,
                    request_body_content_type: None,
                    request_body_variants: Vec::new(),
                    responses: vec![],
                    security: Vec::new(),
                    security_overrides_global: false,
                    provenance: span(),
                },
            ],
            ..ApiGraph::default()
        };

        ApiOverrides::new()
            .json_request_body("POST", "/books/import", "ImportBooksRequest")
            .optional()
            .form_request_body("POST", "/oauth/token", "OAuthTokenRequest")
            .multipart_request_body("POST", "/files/upload", "UploadRequest")
            .apply(&mut ir, &cx())
            .unwrap();

        assert_eq!(
            ir.operations[0].request_body.as_ref().unwrap().ref_id,
            "app.ImportBooksRequest"
        );
        assert!(!ir.operations[0].request_body_required);
        assert_eq!(
            ir.operations[0].request_body_content_type.as_deref(),
            Some("application/json")
        );
        assert_eq!(
            ir.operations[1].request_body.as_ref().unwrap().ref_id,
            "app.OAuthTokenRequest"
        );
        assert_eq!(
            ir.operations[1].request_body_content_type.as_deref(),
            Some("application/x-www-form-urlencoded")
        );
        assert_eq!(
            ir.operations[2].request_body.as_ref().unwrap().ref_id,
            "app.UploadRequest"
        );
        assert_eq!(
            ir.operations[2].request_body_content_type.as_deref(),
            Some("multipart/form-data")
        );
    }

    #[test]
    fn api_overrides_typed_request_body_unknown_schema_is_a_config_error() {
        let mut ir = ApiGraph {
            operations: vec![Operation {
                id: "importBooks".to_string(),
                method: "POST".to_string(),
                path: "/books/import".to_string(),
                handler: "importBooks".to_string(),
                summary: None,
                description: None,
                group: None,
                middleware: Vec::new(),
                params: vec![],
                request_body: None,
                request_body_required: true,
                request_body_content_type: None,
                request_body_variants: Vec::new(),
                responses: vec![],
                security: Vec::new(),
                security_overrides_global: false,
                provenance: span(),
            }],
            ..ApiGraph::default()
        };

        let err = ApiOverrides::new()
            .json_request_body("POST", "/books/import", "MissingRequest")
            .apply(&mut ir, &cx())
            .unwrap_err();

        assert!(
            err.to_string()
                .contains("request body override schema 'MissingRequest' did not match any schema"),
            "{err}"
        );
    }

    #[test]
    fn api_overrides_typed_request_body_missing_route_is_a_config_error() {
        let mut ir = ApiGraph::default();

        let err = ApiOverrides::new()
            .json_request_body("POST", "/books/import", "ImportBooksRequest")
            .apply(&mut ir, &cx())
            .unwrap_err();

        assert!(
            err.to_string()
                .contains("request body override did not match any operation"),
            "{err}"
        );
    }

    #[test]
    fn typed_request_body_override_retires_resolved_diagnostic_before_policy() {
        let mut ir = ApiGraph {
            schemas: vec![Schema {
                id: "app.ImportBooksRequest".to_string(),
                name: "ImportBooksRequest".to_string(),
                body: Type::Object(Vec::new()),
                enum_source_order: Vec::new(),
                provenance: span(),
            }],
            operations: vec![grouped_test_operation(
                "importBooks",
                "POST",
                "/books/import",
                None,
                "handlers.go",
            )],
            diagnostics: vec![diagnostic(
                "request.body.unresolved",
                DiagnosticCategory::RequestBody,
                "multipart binding could not be inferred",
                "handlers.go",
                1,
            )
            .operation("POST /books/import")],
            ..ApiGraph::default()
        };

        ApiOverrides::new()
            .multipart_request_body("POST", "/books/import", "app.ImportBooksRequest")
            .apply(&mut ir, &cx())
            .unwrap();
        DiagnosticPolicy::new()
            .deny("request.body.unresolved")
            .apply(&mut ir, &cx())
            .unwrap();
        assert!(ir.diagnostics.is_empty(), "{:?}", ir.diagnostics);
    }

    #[test]
    fn response_override_retires_resolved_diagnostics_before_policy() {
        let mut ir = ApiGraph {
            schemas: vec![Schema {
                id: "dto.AuthSessionUser".to_string(),
                name: "AuthSessionUser".to_string(),
                body: Type::Object(Vec::new()),
                enum_source_order: Vec::new(),
                provenance: span(),
            }],
            operations: vec![grouped_test_operation(
                "refresh",
                "POST",
                "/user/refresh",
                None,
                "auth.go",
            )],
            diagnostics: vec![
                diagnostic(
                    "response.schema.unresolved",
                    DiagnosticCategory::Response,
                    "dynamic response body",
                    "auth.go",
                    1,
                )
                .operation("refresh"),
                diagnostic(
                    "response.media_type.unresolved",
                    DiagnosticCategory::Response,
                    "dynamic response media type",
                    "auth.go",
                    1,
                )
                .operation("POST /user/refresh"),
            ],
            ..ApiGraph::default()
        };

        ApiOverrides::new()
            .response(
                OperationSelector::post("/user/refresh"),
                ResponseOverride::status(200)
                    .json_schema("dto.AuthSessionUser")
                    .media_type("application/vnd.oaiz+json"),
            )
            .apply(&mut ir, &cx())
            .unwrap();
        DiagnosticPolicy::new()
            .deny("response.schema.unresolved")
            .deny("response.media_type.unresolved")
            .apply(&mut ir, &cx())
            .unwrap();
        assert!(ir.diagnostics.is_empty(), "{:?}", ir.diagnostics);
    }

    #[test]
    fn query_param_date_lowers_to_openapi_date_and_cleans_untyped_diagnostic() {
        let mut ir = ApiGraph {
            operations: vec![Operation {
                id: "listSchedule".to_string(),
                method: "GET".to_string(),
                path: "/schedule/week".to_string(),
                handler: "listSchedule".to_string(),
                summary: None,
                description: None,
                group: None,
                middleware: Vec::new(),
                params: vec![],
                request_body: None,
                request_body_required: true,
                request_body_content_type: None,
                request_body_variants: Vec::new(),
                responses: vec![bodyless_response(200)],
                security: Vec::new(),
                security_overrides_global: false,
                provenance: span(),
            }],
            diagnostics: vec![diagnostic(
                "request.parameter.unresolved",
                DiagnosticCategory::RequestParameter,
                "untyped query param 'startDate' on GET /schedule/week: defaulting to string",
                "handlers.go",
                12,
            )
            .operation("GET /schedule/week")
            .subject("startDate")],
            ..ApiGraph::default()
        };

        ApiOverrides::new()
            .parameter(
                OperationSelector::get("/schedule/week"),
                ParameterOverride::add_if_missing(
                    RequestParameter::query("startDate", Type::date()).required(),
                ),
            )
            .apply(&mut ir, &cx())
            .unwrap();

        assert!(ir.diagnostics.is_empty(), "{:?}", ir.diagnostics);
        let mut out = Artifacts::new();
        OpenApi31::new()
            .to("openapi.yaml")
            .generate(&ir, &mut out, &cx(), None)
            .unwrap();
        let yaml = out.files()[0].text.as_str();
        assert!(yaml.contains("name: startDate"), "{yaml}");
        assert!(yaml.contains("format: date"), "{yaml}");
        assert!(!yaml.contains("format: date-time"), "{yaml}");
    }

    #[test]
    fn binary_response_override_cleans_resolved_octet_stream_diagnostic_only_for_that_operation() {
        let mut ir = ApiGraph {
            operations: vec![Operation {
                id: "downloadFile".to_string(),
                method: "GET".to_string(),
                path: "/files/{fileId}/download".to_string(),
                handler: "downloadFile".to_string(),
                summary: None,
                description: None,
                group: None,
                middleware: Vec::new(),
                params: vec![],
                request_body: None,
                request_body_required: true,
                request_body_content_type: None,
                request_body_variants: Vec::new(),
                responses: vec![],
                security: Vec::new(),
                security_overrides_global: false,
                provenance: SourceSpan {
                    file: "handlers.go".to_string(),
                    start_line: 10,
                    end_line: 20,
                },
            }],
            diagnostics: vec![
                diagnostic(
                    "response.media_type.unresolved",
                    DiagnosticCategory::Response,
                    "unsupported binary response pattern on GET /files/{fileId}/download: defaulting to application/octet-stream",
                    "handlers.go",
                    12,
                ),
                diagnostic(
                    "response.media_type.unresolved",
                    DiagnosticCategory::Response,
                    "unsupported binary response pattern on GET /other: defaulting to application/octet-stream",
                    "handlers.go",
                    30,
                ),
            ],
            ..ApiGraph::default()
        };

        ApiOverrides::new()
            .binary_response("GET", "/files/{fileId}/download", 200)
            .apply(&mut ir, &cx())
            .unwrap();

        assert_eq!(ir.diagnostics.len(), 1);
        assert!(ir.diagnostics[0].message.contains("/other"));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn api_overrides_can_patch_json_and_default_error_responses() {
        let mut ir = ApiGraph {
            schemas: vec![
                Schema {
                    id: "app.Book".to_string(),
                    name: "Book".to_string(),
                    body: Type::Object(vec![]),
                    enum_source_order: Vec::new(),
                    provenance: span(),
                },
                Schema {
                    id: "app.ErrorResponse".to_string(),
                    name: "ErrorResponse".to_string(),
                    body: Type::Object(vec![Field {
                        json_name: "message".to_string(),
                        serializer_may_omit: false,
                        deserializer_accepts_absent: false,
                        deserializer_accepts_null: false,
                        serializer_may_emit_null: false,
                        validator_requires_presence: true,
                        validator_rejects_null: false,
                        schema: Type::Primitive(Prim::String),
                        description: None,
                        example: None,
                        meta: FieldMeta::default(),
                    }]),
                    enum_source_order: Vec::new(),
                    provenance: span(),
                },
            ],
            operations: vec![
                Operation {
                    id: "getBook".to_string(),
                    method: "GET".to_string(),
                    path: "/books/current".to_string(),
                    handler: "getBook".to_string(),
                    summary: None,
                    description: None,
                    group: None,
                    middleware: Vec::new(),
                    params: vec![],
                    request_body: None,
                    request_body_required: true,
                    request_body_content_type: None,
                    request_body_variants: Vec::new(),
                    responses: vec![Response {
                        status: 200,
                        body: Some(SchemaRef {
                            ref_id: "app.Book".to_string(),
                            provenance: None,
                        }),
                        body_kind: "json".to_string(),
                        content_type: None,
                        content_types: vec!["application/json".to_string()],
                        headers: Vec::new(),
                    }],
                    security: Vec::new(),
                    security_overrides_global: false,
                    provenance: span(),
                },
                Operation {
                    id: "createBook".to_string(),
                    method: "POST".to_string(),
                    path: "/books".to_string(),
                    handler: "createBook".to_string(),
                    summary: None,
                    description: None,
                    group: None,
                    middleware: Vec::new(),
                    params: vec![],
                    request_body: None,
                    request_body_required: true,
                    request_body_content_type: None,
                    request_body_variants: Vec::new(),
                    responses: vec![Response {
                        status: 400,
                        body: None,
                        body_kind: "empty".to_string(),
                        content_type: None,
                        content_types: Vec::new(),
                        headers: Vec::new(),
                    }],
                    security: Vec::new(),
                    security_overrides_global: false,
                    provenance: span(),
                },
            ],
            ..ApiGraph::default()
        };

        ApiOverrides::new()
            .json_response("GET", "/books/current", 404, "ErrorResponse")
            .default_error_response(400, "ErrorResponse")
            .apply(&mut ir, &cx())
            .unwrap();

        let get_book = &ir.operations[0];
        assert!(
            get_book
                .responses
                .iter()
                .any(|response| response.status == 400
                    && response
                        .body
                        .as_ref()
                        .is_some_and(|body| body.ref_id == "app.ErrorResponse")
                    && response.content_types.len() == 1
                    && response.content_types[0] == "application/json"),
            "{get_book:?}"
        );
        assert!(
            get_book
                .responses
                .iter()
                .any(|response| response.status == 404
                    && response
                        .body
                        .as_ref()
                        .is_some_and(|body| body.ref_id == "app.ErrorResponse")
                    && response.content_types.len() == 1
                    && response.content_types[0] == "application/json"),
            "{get_book:?}"
        );
        assert!(
            ir.operations[1]
                .responses
                .iter()
                .any(|response| response.status == 400 && response.body.is_none()),
            "default response override must not replace explicit operation responses"
        );

        let mut out = Artifacts::new();
        GoSdk::new()
            .module("example.com/bookclient")
            .to("sdk")
            .generate(&ir, &mut out, &cx(), None)
            .unwrap();
        let operations = out
            .files()
            .iter()
            .find(|artifact| artifact.path == "sdk/operations.go")
            .unwrap()
            .text
            .as_str();
        assert!(
            operations.contains("var decoded ErrorResponse"),
            "Go SDK should decode non-2xx graph responses into ErrorResponse:\n{operations}"
        );
    }

    #[test]
    fn api_overrides_rejects_2xx_default_error_response() {
        let mut ir = ApiGraph::default();
        let err = ApiOverrides::new()
            .default_error_response(200, "ErrorResponse")
            .apply(&mut ir, &cx())
            .unwrap_err();

        assert!(
            err.to_string()
                .contains("default error response status 200 is a 2xx status"),
            "{err}"
        );
    }

    #[test]
    fn api_overrides_rejects_ambiguous_response_schema_name() {
        let mut ir = ApiGraph {
            schemas: vec![
                Schema {
                    id: "public.ErrorResponse".to_string(),
                    name: "ErrorResponse".to_string(),
                    body: Type::Object(vec![]),
                    enum_source_order: Vec::new(),
                    provenance: span(),
                },
                Schema {
                    id: "admin.ErrorResponse".to_string(),
                    name: "ErrorResponse".to_string(),
                    body: Type::Object(vec![]),
                    enum_source_order: Vec::new(),
                    provenance: span(),
                },
            ],
            operations: vec![Operation {
                id: "getBook".to_string(),
                method: "GET".to_string(),
                path: "/books/current".to_string(),
                handler: "getBook".to_string(),
                summary: None,
                description: None,
                group: None,
                middleware: Vec::new(),
                params: vec![],
                request_body: None,
                request_body_required: true,
                request_body_content_type: None,
                request_body_variants: Vec::new(),
                responses: Vec::new(),
                security: Vec::new(),
                security_overrides_global: false,
                provenance: span(),
            }],
            ..ApiGraph::default()
        };

        let err = ApiOverrides::new()
            .json_response("GET", "/books/current", 400, "ErrorResponse")
            .apply(&mut ir, &cx())
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("response override schema 'ErrorResponse' matches 2 schemas"),
            "{err}"
        );

        ApiOverrides::new()
            .json_response("GET", "/books/current", 400, "admin.ErrorResponse")
            .apply(&mut ir, &cx())
            .unwrap();
        assert!(
            ir.operations[0].responses.iter().any(|response| response
                .body
                .as_ref()
                .is_some_and(|body| body.ref_id == "admin.ErrorResponse")),
            "{ir:?}"
        );
    }

    #[test]
    fn group_operations_overrides_matches_and_preserves_source_groups() {
        let mut ir = ApiGraph {
            operations: vec![
                grouped_test_operation(
                    "login",
                    "POST",
                    "/auth/login",
                    Some("auth"),
                    "app/auth/routes.py",
                ),
                grouped_test_operation(
                    "download",
                    "GET",
                    "/files/{fileId}",
                    Some("files"),
                    "app/files/routes.py",
                ),
                grouped_test_operation(
                    "createAdmin",
                    "POST",
                    "/admin/users",
                    Some("Admin"),
                    "app/admin/routes.py",
                ),
            ],
            ..ApiGraph::default()
        };

        GroupOperations::new()
            .by_operation("login", "session")
            .by_source_prefix("app/files", "downloads")
            .by_tag("Admin", "backoffice")
            .by_path_prefix("/missing", "unused")
            .apply(&mut ir, &cx())
            .unwrap();

        assert_eq!(ir.operations[0].group.as_deref(), Some("session"));
        assert_eq!(ir.operations[1].group.as_deref(), Some("downloads"));
        assert_eq!(ir.operations[2].group.as_deref(), Some("backoffice"));
    }

    #[test]
    fn describing_a_group_records_prose_sorted_by_name() {
        let mut ir = ApiGraph {
            operations: vec![
                grouped_test_operation("listBooks", "GET", "/books", Some("books"), "books.py"),
                grouped_test_operation("listAuthors", "GET", "/authors", Some("authors"), "a.py"),
            ],
            ..ApiGraph::default()
        };

        GroupOperations::new()
            .describe("books", "Everything about books")
            .describe("authors", "Everything about authors")
            .apply(&mut ir, &cx())
            .unwrap();

        let names: Vec<&str> = ir.group_docs.iter().map(|doc| doc.name.as_str()).collect();
        assert_eq!(names, vec!["authors", "books"]);
        assert_eq!(ir.group_docs[1].summary, "Everything about books");
    }

    #[test]
    fn describing_a_group_no_operation_belongs_to_fails() {
        let mut ir = ApiGraph {
            operations: vec![grouped_test_operation(
                "listBooks",
                "GET",
                "/books",
                Some("books"),
                "books.py",
            )],
            ..ApiGraph::default()
        };

        let error = GroupOperations::new()
            .describe("bookz", "A typo nobody sees at runtime")
            .apply(&mut ir, &cx())
            .expect_err("unknown group");

        assert!(
            error.to_string().contains("which no operation belongs to"),
            "{error}"
        );
    }

    #[test]
    fn describing_one_group_twice_fails_instead_of_picking_a_winner() {
        let mut ir = ApiGraph {
            operations: vec![grouped_test_operation(
                "listBooks",
                "GET",
                "/books",
                Some("books"),
                "books.py",
            )],
            ..ApiGraph::default()
        };

        let error = GroupOperations::new()
            .describe("books", "One sentence")
            .describe("books", "A different sentence")
            .apply(&mut ir, &cx())
            .expect_err("described twice");

        assert!(error.to_string().contains("is described twice"), "{error}");
    }

    #[test]
    fn describing_a_group_the_spec_already_described_fails() {
        let mut ir = ApiGraph {
            operations: vec![grouped_test_operation(
                "listBooks",
                "GET",
                "/books",
                Some("books"),
                "books.py",
            )],
            group_docs: vec![crate::graph::GroupDocsPolicy {
                name: "books".to_string(),
                summary: "Imported from the document's own tag".to_string(),
            }],
            ..ApiGraph::default()
        };

        let error = GroupOperations::new()
            .describe("books", "Config says something else")
            .apply(&mut ir, &cx())
            .expect_err("two sources");

        assert!(error.to_string().contains("is described twice"), "{error}");
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn sdk_runtime_and_pagination_transforms_populate_model_facts() {
        let mut list =
            grouped_test_operation("listBooks", "GET", "/books", Some("Books"), "books.py");
        list.params = vec![query_param("cursor", false), query_param("limit", false)];
        list.responses = vec![Response {
            status: 200,
            body: None,
            body_kind: "json".to_string(),
            content_type: None,
            content_types: vec!["application/json".to_string()],
            headers: Vec::new(),
        }];
        let mut create =
            grouped_test_operation("createBook", "POST", "/books", Some("Books"), "books.py");
        create.responses = vec![Response {
            status: 201,
            body: None,
            body_kind: "empty".to_string(),
            content_type: None,
            content_types: Vec::new(),
            headers: Vec::new(),
        }];
        let mut ir = ApiGraph {
            operations: vec![create, list],
            ..ApiGraph::default()
        };

        ConfigureSdkRuntime::new()
            .timeout_ms(2_000)
            .max_retries(3)
            .request_hooks()
            .response_hooks()
            .error_hooks()
            .apply(&mut ir, &cx())
            .unwrap();
        MarkIdempotent::operation("createBook")
            .idempotency_key_header("X-Idempotency-Key")
            .apply(&mut ir, &cx())
            .unwrap();
        ConfigurePagination::cursor(
            OperationSelector::operation("listBooks"),
            "cursor",
            "nextCursor",
            "items",
        )
        .page_size_param("limit")
        .apply(&mut ir, &cx())
        .unwrap();

        assert_eq!(ir.runtime.default_timeout_ms, Some(2_000));
        assert_eq!(ir.runtime.max_retries, 3);
        assert_eq!(ir.runtime.retry_statuses, vec![408, 429]);
        assert_eq!(
            ir.runtime.hooks,
            vec![
                RuntimeHookKind::Request,
                RuntimeHookKind::Response,
                RuntimeHookKind::Error
            ]
        );
        assert_eq!(ir.operation_runtime[0].operation_id, "createBook");
        assert!(ir.operation_runtime[0].idempotent);
        assert_eq!(
            ir.operation_runtime[0].idempotency_key_header.as_deref(),
            Some("X-Idempotency-Key")
        );
        assert_eq!(ir.pagination[0].operation_id, "listBooks");
        assert_eq!(ir.pagination[0].mode, PaginationMode::Cursor);
        assert_eq!(
            ir.pagination[0].termination,
            PaginationTermination::NoNextCursor
        );

        let model = SdkModel::build(&ir, "books", "/", &SdkFileLayout::compact()).unwrap();
        assert_eq!(model.runtime.default_timeout_ms, Some(2_000));
        assert_eq!(model.runtime.max_retries, 3);
        assert_eq!(model.runtime.retry_statuses, vec![408, 429]);
        let create = model
            .operations
            .iter()
            .find(|op| op.id == "createBook")
            .unwrap();
        assert!(create.runtime.idempotent);
        assert_eq!(
            create.runtime.idempotency_key_header.as_deref(),
            Some("X-Idempotency-Key")
        );
        let list = model
            .operations
            .iter()
            .find(|op| op.id == "listBooks")
            .unwrap();
        assert_eq!(
            list.pagination.as_ref().unwrap().cursor_param.as_deref(),
            Some("cursor")
        );
        assert_eq!(
            list.pagination.as_ref().unwrap().page_size_param.as_deref(),
            Some("limit")
        );
    }

    #[test]
    fn pagination_transform_rejects_missing_query_parameter() {
        let mut ir = ApiGraph {
            operations: vec![grouped_test_operation(
                "listBooks",
                "GET",
                "/books",
                Some("Books"),
                "books.py",
            )],
            ..ApiGraph::default()
        };

        let err = ConfigurePagination::cursor(
            OperationSelector::operation("listBooks"),
            "cursor",
            "nextCursor",
            "items",
        )
        .apply(&mut ir, &cx())
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("references missing query parameter 'cursor'"),
            "{err}"
        );
    }

    #[test]
    fn set_base_path_rejects_relative_or_url_like_paths() {
        let mut ir = ApiGraph::default();
        let err = SetBasePath::new("books").apply(&mut ir, &cx()).unwrap_err();
        assert!(err.to_string().contains("must be empty"), "{err}");

        let err = SetBasePath::new("/books?draft=true")
            .apply(&mut ir, &cx())
            .unwrap_err();
        assert!(err.to_string().contains("clean path prefix"), "{err}");
    }

    #[test]
    fn transform_sets_operation_success_response_by_route() {
        let mut ir = ApiGraph {
            schemas: vec![Schema {
                id: "app.CreateBookResponse".to_string(),
                name: "CreateBookResponse".to_string(),
                body: Type::Object(vec![]),
                enum_source_order: Vec::new(),
                provenance: span(),
            }],
            operations: vec![Operation {
                id: "createBook".to_string(),
                method: "POST".to_string(),
                path: "/books".to_string(),
                handler: "createBook".to_string(),
                summary: None,
                description: None,
                group: None,
                middleware: Vec::new(),
                params: vec![],
                request_body: None,
                request_body_required: true,
                request_body_content_type: None,
                request_body_variants: Vec::new(),
                responses: vec![
                    crate::graph::Response {
                        status: 200,
                        body: None,
                        body_kind: "empty".to_string(),
                        content_type: None,
                        content_types: Vec::new(),
                        headers: Vec::new(),
                    },
                    crate::graph::Response {
                        status: 404,
                        body: None,
                        body_kind: "empty".to_string(),
                        content_type: None,
                        content_types: Vec::new(),
                        headers: Vec::new(),
                    },
                ],
                security: Vec::new(),
                security_overrides_global: false,
                provenance: span(),
            }],
            ..ApiGraph::default()
        };

        SetOperationSuccessResponse::for_route("post", "/books", "CreateBookResponse")
            .status(201)
            .apply(&mut ir, &cx())
            .unwrap();

        assert_eq!(ir.operations[0].responses.len(), 2);
        assert_eq!(
            ir.operations[0]
                .responses
                .iter()
                .map(|response| response.status)
                .collect::<Vec<_>>(),
            vec![201, 404]
        );
        assert_eq!(
            ir.operations[0].responses[0]
                .body
                .as_ref()
                .map(|body| body.ref_id.as_str()),
            Some("app.CreateBookResponse")
        );
    }

    #[test]
    fn transform_rejects_non_success_status_override() {
        let mut ir = ApiGraph {
            schemas: vec![Schema {
                id: "app.CreateBookResponse".to_string(),
                name: "CreateBookResponse".to_string(),
                body: Type::Object(vec![]),
                enum_source_order: Vec::new(),
                provenance: span(),
            }],
            operations: vec![Operation {
                id: "createBook".to_string(),
                method: "POST".to_string(),
                path: "/books".to_string(),
                handler: "createBook".to_string(),
                summary: None,
                description: None,
                group: None,
                middleware: Vec::new(),
                params: vec![],
                request_body: None,
                request_body_required: true,
                request_body_content_type: None,
                request_body_variants: Vec::new(),
                responses: vec![],
                security: Vec::new(),
                security_overrides_global: false,
                provenance: span(),
            }],
            ..ApiGraph::default()
        };

        let err = SetOperationSuccessResponse::for_operation("createBook", "CreateBookResponse")
            .status(404)
            .apply(&mut ir, &cx())
            .unwrap_err();

        assert!(err.to_string().contains("is not a 2xx status"), "{err}");
    }

    #[test]
    fn transform_sets_schema_field_type() {
        let mut ir = ApiGraph {
            schemas: vec![Schema {
                id: "app.DocumentBody".to_string(),
                name: "DocumentBody".to_string(),
                body: Type::Object(vec![Field {
                    json_name: "blocks".to_string(),
                    serializer_may_omit: false,
                    deserializer_accepts_absent: false,
                    deserializer_accepts_null: false,
                    serializer_may_emit_null: false,
                    validator_requires_presence: true,
                    validator_rejects_null: false,
                    schema: Type::Primitive(Prim::String),
                    description: None,
                    example: None,
                    meta: FieldMeta::default(),
                }]),
                enum_source_order: Vec::new(),
                provenance: span(),
            }],
            ..ApiGraph::default()
        };

        SetSchemaFieldType::array_of_free_form_objects("DocumentBody", "blocks")
            .apply(&mut ir, &cx())
            .unwrap();

        let Type::Object(fields) = &ir.schemas[0].body else {
            panic!("expected object schema");
        };
        assert!(matches!(
            fields[0].schema,
            Type::Array(ref inner) if matches!(**inner, Type::Any {})
        ));
    }

    /// One field carrying nothing but the two presence axes, so a test states the case it means.
    fn presence_schema(id: &str, name: &str, required: bool, optional: bool) -> Schema {
        Schema {
            id: id.to_string(),
            name: name.to_string(),
            body: Type::Object(vec![Field {
                json_name: "nickname".to_string(),
                serializer_may_omit: optional,
                deserializer_accepts_absent: !required,
                deserializer_accepts_null: false,
                serializer_may_emit_null: false,
                validator_requires_presence: required,
                validator_rejects_null: false,
                schema: Type::Primitive(Prim::String),
                description: None,
                example: None,
                meta: FieldMeta::default(),
            }]),
            enum_source_order: Vec::new(),
            provenance: span(),
        }
    }

    fn presence_field(ir: &ApiGraph) -> &Field {
        let Type::Object(fields) = &ir.schemas[0].body else {
            panic!("expected object schema");
        };
        &fields[0]
    }

    fn directional_schema() -> Schema {
        Schema {
            id: "tool.Payload".to_string(),
            name: "Payload".to_string(),
            body: Type::Object(vec![Field {
                json_name: "value".to_string(),
                serializer_may_omit: true,
                deserializer_accepts_absent: false,
                deserializer_accepts_null: true,
                serializer_may_emit_null: false,
                validator_requires_presence: false,
                validator_rejects_null: false,
                schema: Type::Primitive(Prim::String),
                description: None,
                example: None,
                meta: FieldMeta::default(),
            }]),
            enum_source_order: Vec::new(),
            provenance: span(),
        }
    }

    #[test]
    fn registered_non_http_roots_project_input_and_output_models() {
        let mut ir = ApiGraph {
            schemas: vec![directional_schema()],
            ..ApiGraph::default()
        };
        ApiOverrides::new()
            .register_input_schema("Payload")
            .register_output_schema("Payload")
            .apply(&mut ir, &cx())
            .unwrap();

        let ts = crate::tssdk::generate(&ir, "tool", "/").unwrap();
        assert!(ts.contains("export interface PayloadInput"), "{ts}");
        assert!(ts.contains("  value: string | null;"), "{ts}");
        assert!(ts.contains("export interface PayloadOutput"), "{ts}");
        assert!(ts.contains("  value?: string;"), "{ts}");

        let py = crate::pysdk::generate(&ir, "tool", "/").unwrap();
        assert!(py.contains("class PayloadInput(BaseModel):"), "{py}");
        assert!(py.contains("    value: Optional[str]\n"), "{py}");
        assert!(py.contains("class PayloadOutput(BaseModel):"), "{py}");
        assert!(
            py.contains("    value: Optional[str] = Field(default=None)"),
            "{py}"
        );

        let mut artifacts = Artifacts::new();
        TsSdk::new()
            .module("example.com/tool/sdk")
            .to("generated/ts")
            .package_metadata(false)
            .generate(&ir, &mut artifacts, &cx(), None)
            .unwrap();
        let reference = artifacts
            .files()
            .iter()
            .find(|artifact| artifact.path == "generated/ts/reference.md")
            .map(|artifact| artifact.text.as_str())
            .unwrap();
        assert!(reference.contains("`PayloadInput`"), "{reference}");
        assert!(reference.contains("`PayloadOutput`"), "{reference}");
    }

    #[test]
    fn type_renames_keep_registered_direction_roots_attached() {
        let mut ir = ApiGraph {
            schemas: vec![directional_schema()],
            ..ApiGraph::default()
        };
        ApiOverrides::new()
            .register_input_schema("Payload")
            .register_output_schema("Payload")
            .apply(&mut ir, &cx())
            .unwrap();
        RenameType::new("Payload", "PublicPayload")
            .apply(&mut ir, &cx())
            .unwrap();

        assert!(ir
            .schema_uses
            .iter()
            .all(|root| root.schema_id == "PublicPayload"));
        let ts = crate::tssdk::generate(&ir, "tool", "/").unwrap();
        assert!(ts.contains("export interface PublicPayloadInput"), "{ts}");
        assert!(ts.contains("export interface PublicPayloadOutput"), "{ts}");
    }

    #[test]
    fn directional_nullability_overrides_are_checked_and_scoped() {
        let mut ir = ApiGraph {
            schemas: vec![directional_schema()],
            ..ApiGraph::default()
        };
        ApiOverrides::new()
            .force_nullable("Payload", "value", SchemaUse::Output)
            .apply(&mut ir, &cx())
            .unwrap();
        let field = presence_field(&ir);
        assert!(field.deserializer_accepts_null);
        assert!(field.serializer_may_emit_null);

        let redundant = ApiOverrides::new()
            .force_nullable("Payload", "value", SchemaUse::Output)
            .apply(&mut ir, &cx())
            .unwrap_err();
        assert!(redundant.to_string().contains("redundant"), "{redundant}");

        ApiOverrides::new()
            .force_non_nullable("Payload", "value", SchemaUse::Output)
            .apply(&mut ir, &cx())
            .unwrap();
        let field = presence_field(&ir);
        assert!(field.deserializer_accepts_null);
        assert!(!field.serializer_may_emit_null);

        ApiOverrides::new()
            .force_non_nullable("Payload", "value", SchemaUse::Input)
            .apply(&mut ir, &cx())
            .unwrap();
        let field = presence_field(&ir);
        assert!(!field.deserializer_accepts_null);
        assert!(!field.serializer_may_emit_null);

        let stale_field = ApiOverrides::new()
            .force_non_nullable("Payload", "missing", SchemaUse::Input)
            .apply(&mut ir, &cx())
            .unwrap_err();
        assert!(
            stale_field.to_string().contains("did not find field"),
            "{stale_field}"
        );

        let stale_schema = ApiOverrides::new()
            .force_non_nullable("Missing", "value", SchemaUse::Input)
            .apply(&mut ir, &cx())
            .unwrap_err();
        assert!(
            stale_schema
                .to_string()
                .contains("does not match any graph schema"),
            "{stale_schema}"
        );
    }

    #[test]
    fn a_field_presence_override_states_presence_on_both_axes() {
        // The source disagrees with itself the way only Go can: validation demands the key, the
        // serializer may drop it. Either override has to leave ONE answer behind, or it lands in
        // some artifacts and not others.
        let mut ir = ApiGraph {
            schemas: vec![presence_schema("dto.Profile", "Profile", true, true)],
            ..ApiGraph::default()
        };
        ApiOverrides::new()
            .force_optional("Profile", "nickname")
            .apply(&mut ir, &cx())
            .unwrap();
        assert!(presence_field(&ir).deserializer_accepts_absent);
        assert!(presence_field(&ir).serializer_may_omit);
        assert!(!presence_field(&ir).validator_requires_presence);

        ApiOverrides::new()
            .force_required("Profile", "nickname")
            .apply(&mut ir, &cx())
            .unwrap();
        assert!(!presence_field(&ir).deserializer_accepts_absent);
        assert!(!presence_field(&ir).serializer_may_omit);
        assert!(presence_field(&ir).validator_requires_presence);
    }

    #[test]
    fn a_field_presence_override_reaches_a_response_only_schema() {
        // `Profile` is only ever a response body, and there both the `required` array and the SDK
        // models are answered from the presence axis alone (`graph::direction::SchemaDirections`) —
        // so an override that moved only `required` would be silently dropped here.
        let mut ir = ApiGraph {
            operations: vec![grouped_test_operation(
                "getProfile",
                "GET",
                "/profile",
                None,
                "profile.go",
            )],
            schemas: vec![presence_schema("dto.Profile", "Profile", false, true)],
            ..ApiGraph::default()
        };
        ApiOverrides::new()
            .response(
                OperationSelector::get("/profile"),
                ResponseOverride::status(200).json_schema("dto.Profile"),
            )
            .force_required("Profile", "nickname")
            .apply(&mut ir, &cx())
            .unwrap();

        let yaml = crate::lower::to_openapi(&ir, "profiles", "/", &ir.security).unwrap();
        assert!(yaml.contains("required:\n        - nickname"), "{yaml}");
    }

    #[test]
    fn api_overrides_unknown_field_is_a_config_error() {
        let mut ir = ApiGraph {
            schemas: vec![Schema {
                id: "app.User".to_string(),
                name: "User".to_string(),
                body: Type::Object(vec![]),
                enum_source_order: Vec::new(),
                provenance: span(),
            }],
            ..ApiGraph::default()
        };

        let err = ApiOverrides::new()
            .force_required("User", "missing")
            .apply(&mut ir, &cx())
            .unwrap_err();

        assert!(err.to_string().contains("did not find field"), "{err}");
    }

    #[test]
    fn api_overrides_unknown_schema_is_a_config_error() {
        let mut ir = ApiGraph::default();

        let err = ApiOverrides::new()
            .force_required("User", "id")
            .apply(&mut ir, &cx())
            .unwrap_err();

        assert!(
            err.to_string().contains("does not match any graph schema"),
            "{err}"
        );
    }

    #[test]
    fn enum_order_transform_supports_source_and_explicit_inline_overrides() {
        let mut ir = ApiGraph {
            schemas: vec![
                Schema {
                    id: "app.Direction".to_string(),
                    name: "Direction".to_string(),
                    body: Type::Enum(vec!["gte".to_string(), "lte".to_string()]),
                    enum_source_order: vec!["lte".to_string(), "gte".to_string()],
                    provenance: span(),
                },
                Schema {
                    id: "app.Filter".to_string(),
                    name: "Filter".to_string(),
                    body: Type::Object(vec![Field {
                        json_name: "sort".to_string(),
                        serializer_may_omit: true,
                        deserializer_accepts_absent: true,
                        deserializer_accepts_null: false,
                        serializer_may_emit_null: false,
                        validator_requires_presence: false,
                        validator_rejects_null: false,
                        schema: Type::Enum(vec!["asc".to_string(), "desc".to_string()]),
                        description: None,
                        example: None,
                        meta: FieldMeta::default(),
                    }]),
                    enum_source_order: Vec::new(),
                    provenance: span(),
                },
            ],
            ..ApiGraph::default()
        };

        SetEnumOrder::source().apply(&mut ir, &cx()).unwrap();
        let Type::Enum(direction) = &ir.schemas[0].body else {
            panic!("expected named enum");
        };
        assert_eq!(direction, &vec!["lte".to_string(), "gte".to_string()]);

        SetEnumOrder::new(EnumOrder::Explicit(vec![(
            "Filter.sort".to_string(),
            vec!["desc".to_string(), "asc".to_string()],
        )]))
        .apply(&mut ir, &cx())
        .unwrap();
        let Type::Object(fields) = &ir.schemas[1].body else {
            panic!("expected object");
        };
        let Type::Enum(sort) = &fields[0].schema else {
            panic!("expected inline enum");
        };
        assert_eq!(sort, &vec!["desc".to_string(), "asc".to_string()]);
    }

    /// Every constraint a field patch carries is applied, `multipleOf` and `uniqueItems` included.
    #[test]
    fn an_openapi_field_patch_applies_multiple_of_and_unique_items() {
        let field = |name: &str, schema: Type| Field {
            json_name: name.to_string(),
            serializer_may_omit: false,
            deserializer_accepts_absent: false,
            deserializer_accepts_null: false,
            serializer_may_emit_null: false,
            validator_requires_presence: true,
            validator_rejects_null: false,
            schema,
            description: None,
            example: None,
            meta: FieldMeta::default(),
        };
        let ir = ApiGraph {
            schemas: vec![Schema {
                id: "app.Order".to_string(),
                name: "Order".to_string(),
                body: Type::Object(vec![
                    field(
                        "count",
                        Type::Primitive(Prim::Int {
                            bits: 64,
                            signed: true,
                        }),
                    ),
                    field("tags", Type::Array(Box::new(Type::Primitive(Prim::String)))),
                ]),
                enum_source_order: Vec::new(),
                provenance: span(),
            }],
            ..ApiGraph::default()
        };
        let mut count = OpenApiFieldPatch::new("count");
        count.constraints.multiple_of = Some("5".to_string());
        let mut tags = OpenApiFieldPatch::new("tags");
        tags.constraints.unique_items = true;
        let mut out = Artifacts::new();
        OpenApi31::new()
            .to("openapi.yaml")
            .schema_patch(OpenApiSchemaPatch::new("Order").field(count).field(tags))
            .generate(&ir, &mut out, &cx(), None)
            .unwrap();
        let yaml = &out.files()[0].text;
        assert!(yaml.contains("multipleOf: 5"), "{yaml}");
        assert!(yaml.contains("uniqueItems: true"), "{yaml}");

        // A `multipleOf` that is not a number greater than 0, or `uniqueItems` on a field that is
        // not an array, is no valid schema keyword: a configuration error naming the field.
        let refused = |patch: OpenApiFieldPatch| {
            let mut out = Artifacts::new();
            match OpenApi31::new()
                .to("openapi.yaml")
                .schema_patch(OpenApiSchemaPatch::new("Order").field(patch))
                .generate(&ir, &mut out, &cx(), None)
            {
                Err(crate::CoreError::Config { message }) => message,
                other => panic!("expected a configuration error, got {other:?}"),
            }
        };
        for value in ["0", "-2", "abc", "NaN", "inf"] {
            let mut count = OpenApiFieldPatch::new("count");
            count.constraints.multiple_of = Some(value.to_string());
            assert_eq!(
                refused(count),
                format!(
                    "OpenAPI schema patch sets multipleOf {value:?} on Order.count: multipleOf \
                     must be a number greater than 0"
                )
            );
        }
        let mut count = OpenApiFieldPatch::new("count");
        count.constraints.unique_items = true;
        assert_eq!(
            refused(count),
            "OpenAPI schema patch sets uniqueItems on Order.count, which is not an array"
        );
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "single OpenAPI serialization scenario verifies aliases, patches, preservation, and both encoders"
    )]
    fn openapi_helpers_patch_typed_doc_before_yaml_and_json_serialization() {
        let ir = ApiGraph {
            schemas: vec![Schema {
                id: "app.CreateBookInput".to_string(),
                name: "CreateBookInput".to_string(),
                body: Type::Object(vec![
                    Field {
                        json_name: "title".to_string(),
                        serializer_may_omit: false,
                        deserializer_accepts_absent: false,
                        deserializer_accepts_null: false,
                        serializer_may_emit_null: false,
                        validator_requires_presence: true,
                        validator_rejects_null: false,
                        schema: Type::Primitive(Prim::String),
                        description: None,
                        example: None,
                        meta: FieldMeta::default(),
                    },
                    Field {
                        json_name: "source".to_string(),
                        serializer_may_omit: true,
                        deserializer_accepts_absent: true,
                        deserializer_accepts_null: false,
                        serializer_may_emit_null: false,
                        validator_requires_presence: false,
                        validator_rejects_null: false,
                        schema: Type::Primitive(Prim::String),
                        description: Some("Source description".to_string()),
                        example: Some("source-example".to_string()),
                        meta: FieldMeta {
                            constraints: Constraints {
                                min_length: Some(2),
                                ..Constraints::default()
                            },
                            ..FieldMeta::default()
                        },
                    },
                ]),
                enum_source_order: Vec::new(),
                provenance: span(),
            }],
            ..ApiGraph::default()
        };

        let patch = OpenApiSchemaPatch::new("CreateBookInput")
            .field(
                OpenApiFieldPatch::new("title")
                    .description("Display title")
                    .min_length(3)
                    .enum_values_in_order(["beta", "alpha"])
                    .default_string("Untitled")
                    .example_string("Example Book")
                    .extension_string("x-gnr8-render", "input")
                    .extension_number("x-rank", 2)
                    .extension_bool("x-visible", true)
                    .extension_null("x-empty"),
            )
            .field(OpenApiFieldPatch::new("source").extension_bool("x-source", true));
        let mut yaml_out = Artifacts::new();
        OpenApi31::new()
            .to("openapi.yaml")
            .schema_patch(patch.clone())
            .generate(&ir, &mut yaml_out, &cx(), None)
            .unwrap();
        let yaml = yaml_out
            .files()
            .iter()
            .find(|artifact| artifact.path == "openapi.yaml")
            .unwrap()
            .text
            .as_str();
        assert!(yaml.contains("description: Display title"), "{yaml}");
        assert!(
            yaml.contains("enum:\n            - beta\n            - alpha"),
            "{yaml}"
        );
        assert!(yaml.contains("minLength: 3"), "{yaml}");
        assert!(yaml.contains("default: Untitled"), "{yaml}");
        assert!(yaml.contains("example: Example Book"), "{yaml}");
        assert!(yaml.contains("x-gnr8-render: input"), "{yaml}");
        assert!(yaml.contains("x-rank: 2"), "{yaml}");
        assert!(yaml.contains("description: Source description"), "{yaml}");
        assert!(yaml.contains("example: source-example"), "{yaml}");
        assert!(yaml.contains("x-source: true"), "{yaml}");

        let mut json_out = Artifacts::new();
        OpenApi31Json::new()
            .to("openapi.json")
            .schema_patch(patch)
            .generate(&ir, &mut json_out, &cx(), None)
            .unwrap();
        let json = json_out
            .files()
            .iter()
            .find(|artifact| artifact.path == "openapi.json")
            .unwrap()
            .text
            .as_str();
        let value: serde_json::Value = serde_json::from_str(json).unwrap();
        assert_eq!(
            value["components"]["schemas"]["CreateBookInput"]["properties"]["title"]["x-rank"],
            2
        );
        assert_eq!(
            value["components"]["schemas"]["CreateBookInput"]["properties"]["source"]
                ["description"],
            "Source description"
        );
        assert_eq!(
            value["components"]["schemas"]["CreateBookInput"]["properties"]["source"]["example"],
            "source-example"
        );
        assert_eq!(
            value["components"]["schemas"]["CreateBookInput"]["properties"]["source"]["minLength"],
            2
        );
        assert_eq!(
            value["components"]["schemas"]["CreateBookInput"]["properties"]["source"]["x-source"],
            true
        );
        let title = &value["components"]["schemas"]["CreateBookInput"]["properties"]["title"];
        assert_eq!(title["description"], "Display title");
        assert_eq!(title["enum"], serde_json::json!(["beta", "alpha"]));
        assert_eq!(title["minLength"], 3);
        assert_eq!(title["default"], "Untitled");
        assert_eq!(title["example"], "Example Book");
        assert_eq!(title["x-gnr8-render"], "input");
        assert_eq!(title["x-rank"], 2);
        assert_eq!(title["x-visible"], true);
        assert_eq!(title["x-empty"], serde_json::Value::Null);
    }

    /// A schema used in both directions, whose contract differs, so the document publishes it as two
    /// components.
    fn split_component_graph() -> ApiGraph {
        let json_body = |ref_id: &str| SchemaRef {
            ref_id: ref_id.to_string(),
            provenance: None,
        };
        ApiGraph {
            operations: vec![
                Operation {
                    id: "put".to_string(),
                    method: "PUT".to_string(),
                    path: "/shared".to_string(),
                    handler: "put".to_string(),
                    summary: None,
                    description: None,
                    group: None,
                    middleware: Vec::new(),
                    params: Vec::new(),
                    request_body: Some(json_body("dto.Shared")),
                    request_body_required: true,
                    request_body_content_type: Some("application/json".to_string()),
                    request_body_variants: Vec::new(),
                    responses: vec![Response {
                        status: 204,
                        body: None,
                        body_kind: "empty".to_string(),
                        content_type: None,
                        content_types: Vec::new(),
                        headers: Vec::new(),
                    }],
                    security: Vec::new(),
                    security_overrides_global: false,
                    provenance: span(),
                },
                Operation {
                    id: "get".to_string(),
                    method: "GET".to_string(),
                    path: "/shared".to_string(),
                    handler: "get".to_string(),
                    summary: None,
                    description: None,
                    group: None,
                    middleware: Vec::new(),
                    params: Vec::new(),
                    request_body: None,
                    request_body_required: true,
                    request_body_content_type: None,
                    request_body_variants: Vec::new(),
                    responses: vec![Response {
                        status: 200,
                        body: Some(json_body("dto.Shared")),
                        body_kind: "json".to_string(),
                        content_type: Some("application/json".to_string()),
                        content_types: vec!["application/json".to_string()],
                        headers: Vec::new(),
                    }],
                    security: Vec::new(),
                    security_overrides_global: false,
                    provenance: span(),
                },
            ],
            schemas: vec![Schema {
                id: "dto.Shared".to_string(),
                name: "Shared".to_string(),
                body: Type::Object(vec![Field {
                    json_name: "value".to_string(),
                    serializer_may_omit: true,
                    deserializer_accepts_absent: false,
                    deserializer_accepts_null: false,
                    serializer_may_emit_null: false,
                    validator_requires_presence: false,
                    validator_rejects_null: false,
                    schema: Type::Primitive(Prim::String),
                    description: None,
                    example: None,
                    meta: FieldMeta::default(),
                }]),
                enum_source_order: Vec::new(),
                provenance: span(),
            }],
            ..ApiGraph::default()
        }
    }

    /// A schema patch is keyed by the PUBLIC component name, and that name changes when a type's two
    /// directional contracts diverge. "Unknown schema" is true but useless there, so the miss names
    /// what the projection published instead — the one case where a stale patch target is not a typo.
    #[test]
    fn a_schema_patch_on_a_split_component_names_both_directions() {
        let ir = split_component_graph();

        let error = OpenApi31::new()
            .to("openapi.yaml")
            .schema_patch(
                OpenApiSchemaPatch::new("Shared")
                    .field(OpenApiFieldPatch::new("value").description("Some prose")),
            )
            .generate(&ir, &mut Artifacts::new(), &cx(), None)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("\"SharedInput\" and \"SharedOutput\""),
            "the miss has to name the two components a patch can target: {error}"
        );

        // A patch that names one of them lands, so the message points somewhere that works.
        let mut out = Artifacts::new();
        OpenApi31::new()
            .to("openapi.yaml")
            .schema_patch(
                OpenApiSchemaPatch::new("SharedInput")
                    .field(OpenApiFieldPatch::new("value").description("Some prose")),
            )
            .generate(&ir, &mut out, &cx(), None)
            .unwrap();
        let yaml = out
            .files()
            .iter()
            .find(|artifact| artifact.path == "openapi.yaml")
            .unwrap()
            .text
            .clone();
        assert!(yaml.contains("description: Some prose"), "{yaml}");

        // A name that never split keeps the bare message: a typo is still a typo.
        let typo = OpenApi31::new()
            .to("openapi.yaml")
            .schema_patch(OpenApiSchemaPatch::new("Nonexistent"))
            .generate(&ir, &mut Artifacts::new(), &cx(), None)
            .unwrap_err()
            .to_string();
        assert!(typo.ends_with("unknown schema \"Nonexistent\""), "{typo}");
    }

    #[test]
    fn openapi_field_patch_examples_support_primitive_literals() {
        let field = |json_name: &str, schema: Type| Field {
            json_name: json_name.to_string(),
            serializer_may_omit: true,
            deserializer_accepts_absent: true,
            deserializer_accepts_null: false,
            serializer_may_emit_null: false,
            validator_requires_presence: false,
            validator_rejects_null: false,
            schema,
            description: None,
            example: None,
            meta: FieldMeta::default(),
        };
        let ir = ApiGraph {
            schemas: vec![Schema {
                id: "app.PrimitiveExamples".to_string(),
                name: "PrimitiveExamples".to_string(),
                body: Type::Object(vec![
                    field("count", Type::Primitive(Prim::String)),
                    field("enabled", Type::Primitive(Prim::String)),
                    field("empty", Type::Primitive(Prim::String)),
                ]),
                enum_source_order: Vec::new(),
                provenance: span(),
            }],
            ..ApiGraph::default()
        };

        let mut out = Artifacts::new();
        OpenApi31Json::new()
            .to("openapi.json")
            .schema_patch(
                OpenApiSchemaPatch::new("PrimitiveExamples")
                    .field(OpenApiFieldPatch::new("count").example_number(7))
                    .field(OpenApiFieldPatch::new("enabled").example_bool(false))
                    .field(OpenApiFieldPatch::new("empty").example_null()),
            )
            .generate(&ir, &mut out, &cx(), None)
            .unwrap();

        let json = out
            .files()
            .iter()
            .find(|artifact| artifact.path == "openapi.json")
            .unwrap()
            .text
            .as_str();
        let value: serde_json::Value = serde_json::from_str(json).unwrap();
        let properties = &value["components"]["schemas"]["PrimitiveExamples"]["properties"];
        assert_eq!(properties["count"]["example"], 7);
        assert_eq!(properties["enabled"]["example"], false);
        assert!(properties["empty"]
            .get("example")
            .is_some_and(serde_json::Value::is_null));
    }

    #[test]
    fn sdk_package_derives_last_segment() {
        assert_eq!(sdk_package("example.com/bookstore/sdk").unwrap(), "sdk");
        assert_eq!(sdk_package("example.com/acme/gnr8sdk").unwrap(), "gnr8sdk");
        assert!(sdk_package("example.com/123").is_err());
    }

    #[test]
    fn targets_error_when_unconfigured() {
        let ir = ApiGraph::default();
        let mut out = Artifacts::new();
        assert!(matches!(
            OpenApi31::new().generate(&ir, &mut out, &cx(), None),
            Err(crate::CoreError::Config { .. })
        ));
        assert!(matches!(
            OpenApi31Json::new().generate(&ir, &mut out, &cx(), None),
            Err(crate::CoreError::Config { .. })
        ));
        assert!(matches!(
            GoSdk::new().generate(&ir, &mut out, &cx(), None),
            Err(crate::CoreError::Config { .. })
        ));
        assert!(matches!(
            GoSdk::new()
                .module("x.com/sdk")
                .generate(&ir, &mut out, &cx(), None),
            Err(crate::CoreError::Config { .. })
        ));
        assert!(matches!(
            PySdk::new().generate(&ir, &mut out, &cx(), None),
            Err(crate::CoreError::Config { .. })
        ));
        assert!(matches!(
            PySdk::new()
                .module("x.com/sdk")
                .generate(&ir, &mut out, &cx(), None),
            Err(crate::CoreError::Config { .. })
        ));
        assert!(matches!(
            StaticFiles::new().generate(&ir, &mut out, &cx(), None),
            Err(crate::CoreError::Config { .. })
        ));
        assert!(matches!(
            StaticFiles::new()
                .from("static")
                .generate(&ir, &mut out, &cx(), None),
            Err(crate::CoreError::Config { .. })
        ));
    }

    #[test]
    fn built_in_targets_declare_readiness_without_static_overlays() {
        assert_eq!(
            OpenApi31::new()
                .to("generated/openapi.yaml")
                .readiness_targets(),
            vec![ReadinessTarget::new(
                ReadinessKind::OpenApi,
                "generated/openapi.yaml",
            )]
        );
        assert_eq!(
            OpenApi31Json::new()
                .to("generated/openapi.json")
                .readiness_targets(),
            vec![ReadinessTarget::new(
                ReadinessKind::OpenApi,
                "generated/openapi.json",
            )]
        );
        assert_eq!(
            GoSdk::new().to("generated/go").readiness_targets(),
            vec![ReadinessTarget::new(ReadinessKind::Go, "generated/go")]
        );
        assert_eq!(
            PySdk::new().to("generated/python").readiness_targets(),
            vec![ReadinessTarget::new(
                ReadinessKind::Python,
                "generated/python",
            )]
        );
        assert_eq!(
            TsSdk::new().to("generated/typescript").readiness_targets(),
            vec![ReadinessTarget::new(
                ReadinessKind::TypeScript,
                "generated/typescript",
            )]
        );
        let leftover = StaticFiles::new()
            .to("generated/python")
            .include(["support.py"])
            .readiness_targets();
        assert!(leftover.is_empty(), "{leftover:?}");
    }

    #[test]
    fn static_files_target_copies_exact_files_and_recursive_dirs() {
        let root = temp_project("copies");
        std::fs::create_dir_all(root.join("static/runtime/nested")).unwrap();
        std::fs::write(root.join("static/runtime/__init__.py"), "ROOT\n").unwrap();
        std::fs::write(root.join("static/runtime/nested/tool.py"), "TOOL\n").unwrap();
        std::fs::write(root.join("static/README.md"), "README\n").unwrap();

        let mut out = Artifacts::new();
        StaticFiles::new()
            .from("static")
            .to("pkg")
            .include(["runtime/**", "README.md"])
            .generate(&ApiGraph::default(), &mut out, &Cx::new(&root), None)
            .unwrap();

        let files: Vec<_> = out
            .files()
            .iter()
            .map(|file| (file.path.as_str(), file.text.as_str()))
            .collect();
        assert_eq!(
            files,
            vec![
                ("pkg/README.md", "README\n"),
                ("pkg/runtime/__init__.py", "ROOT\n"),
                ("pkg/runtime/nested/tool.py", "TOOL\n"),
            ]
        );
        assert_eq!(
            StaticFiles::new()
                .from("static")
                .to("pkg")
                .include(["runtime/**", "README.md"])
                .output_anchors(),
            vec!["pkg/README.md".to_string(), "pkg/runtime".to_string()]
        );
    }

    #[test]
    fn static_files_target_resolves_its_declared_source_files() {
        let root = temp_project("static-inputs");
        std::fs::create_dir_all(root.join("static/runtime")).unwrap();
        std::fs::write(root.join("static/runtime/__init__.py"), "ROOT\n").unwrap();
        std::fs::write(root.join("static/README.md"), "README\n").unwrap();

        let target = StaticFiles::new()
            .from("static")
            .to("pkg")
            .include(["runtime/**", "README.md"]);
        let (source_root, names) = target.static_source_files(&Cx::new(&root)).unwrap();
        assert_eq!(source_root, root.join("static"));
        let files: Vec<std::path::PathBuf> =
            names.iter().map(|name| source_root.join(name)).collect();
        let rels: Vec<_> = files
            .iter()
            .map(|path| {
                path.strip_prefix(&root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();

        assert_eq!(rels, vec!["static/README.md", "static/runtime/__init__.py"]);
    }

    #[test]
    fn static_files_target_rejects_unsafe_includes() {
        let mut out = Artifacts::new();
        let err = StaticFiles::new()
            .from("static")
            .to("pkg")
            .include(["../secret.py"])
            .generate(&ApiGraph::default(), &mut out, &cx(), None)
            .unwrap_err();
        assert!(err.to_string().contains("invalid StaticFiles include"));
    }

    #[test]
    fn static_files_target_rejects_unsafe_source_and_output_dirs() {
        let mut out = Artifacts::new();
        let err = StaticFiles::new()
            .from("../static")
            .to("pkg")
            .include(["README.md"])
            .generate(&ApiGraph::default(), &mut out, &cx(), None)
            .unwrap_err();
        assert!(
            err.to_string().contains("invalid StaticFiles source dir"),
            "{err}"
        );

        let err = StaticFiles::new()
            .from("static")
            .to("/pkg")
            .include(["README.md"])
            .generate(&ApiGraph::default(), &mut out, &cx(), None)
            .unwrap_err();
        assert!(
            err.to_string().contains("invalid StaticFiles output dir"),
            "{err}"
        );
    }

    #[test]
    fn gosdk_target_emits_go_mod_under_output_dir() {
        let ir = ApiGraph::default();
        let target = GoSdk::new()
            .module_path("example.com/bookstore/sdk")
            .go_version("1.26.4")
            .package(SdkPackageMetadata::new().version("1.2.3"))
            .to("generated/sdk-go");

        let mut out = Artifacts::new();
        target.generate(&ir, &mut out, &cx(), None).unwrap();

        let go_mod = out
            .files()
            .iter()
            .find(|file| file.path == "generated/sdk-go/go.mod")
            .expect("GoSdk must emit go.mod so pruned SDK dirs remain buildable");
        assert_eq!(
            go_mod.text,
            "module example.com/bookstore/sdk\n\ngo 1.26.4\n"
        );
        let publishing = out
            .files()
            .iter()
            .find(|file| file.path == "generated/sdk-go/PUBLISHING.md")
            .expect("GoSdk must emit a publishing recipe with package metadata");
        assert!(publishing.text.contains("Version: `1.2.3`"));
        assert!(publishing.text.contains("go test ./..."));
        assert!(publishing
            .text
            .contains("never stores registry credentials"));
    }

    #[test]
    fn gosdk_source_only_omits_docs_and_package_metadata() {
        let ir = ApiGraph::default();
        let target = GoSdk::new()
            .module("example.com/bookstore/sdk")
            .to("generated/sdk-go")
            .source_only();

        let mut out = Artifacts::new();
        target.generate(&ir, &mut out, &cx(), None).unwrap();

        for path in [
            "generated/sdk-go/go.mod",
            "generated/sdk-go/PUBLISHING.md",
            "generated/sdk-go/README.md",
            "generated/sdk-go/reference.md",
        ] {
            assert!(
                !out.files().iter().any(|file| file.path == path),
                "source_only should not emit {path}"
            );
        }
    }

    #[test]
    fn pysdk_target_writes_under_the_output_dir_and_is_deterministic() {
        let ir = ApiGraph::default();
        let target = PySdk::new()
            .module("example.com/bookstore/sdk")
            .to("generated/sdk-py/");

        // A configured run writes one Artifact per generated Python file, all anchored under the
        // (slash-trimmed) output dir.
        let mut out = Artifacts::new();
        target.generate(&ir, &mut out, &cx(), None).unwrap();
        assert!(
            !out.files().is_empty(),
            "a configured PySdk run must emit at least one Artifact"
        );
        for artifact in out.files() {
            assert!(
                artifact.path.starts_with("generated/sdk-py/"),
                "every Artifact path must be under the output dir, got {:?}",
                artifact.path
            );
        }

        // The trimmed output dir is the loop-safety anchor (so the pipeline never re-ingests the
        // generated *.py); an unconfigured target anchors nothing.
        assert_eq!(
            target.output_anchors(),
            vec!["generated/sdk-py".to_string()]
        );
        let leftover = PySdk::new().output_anchors();
        assert!(leftover.is_empty(), "{leftover:?}");

        // Two fresh runs over the same IR yield byte-identical Artifacts (T-03-02-05).
        let mut out2 = Artifacts::new();
        target.generate(&ir, &mut out2, &cx(), None).unwrap();
        let first: Vec<(&str, &str)> = out
            .files()
            .iter()
            .map(|a| (a.path.as_str(), a.text.as_str()))
            .collect();
        let second: Vec<(&str, &str)> = out2
            .files()
            .iter()
            .map(|a| (a.path.as_str(), a.text.as_str()))
            .collect();
        assert_eq!(first, second, "two PySdk runs must be byte-identical");
    }

    #[test]
    fn pysdk_root_exports_extend_the_native_package_surface() {
        let ir = ApiGraph::default();
        let target = PySdk::new()
            .module("example.com/bookstore/sdk")
            .root_export("exceptions_user", "fail")
            .root_export("exceptions_user", "CodeActionFailure")
            .to("generated/sdk-py");

        let mut out = Artifacts::new();
        target.generate(&ir, &mut out, &cx(), None).unwrap();
        let init = out
            .files()
            .iter()
            .find(|file| file.path == "generated/sdk-py/__init__.py")
            .expect("PySdk must emit __init__.py");
        assert!(
            init.text
                .contains("from .exceptions_user import (\n    CodeActionFailure,\n    fail,\n)"),
            "{}",
            init.text
        );
        assert!(
            init.text.contains("    \"CodeActionFailure\","),
            "{}",
            init.text
        );
        assert!(init.text.contains("    \"fail\","), "{}", init.text);
    }

    #[test]
    fn pysdk_root_exports_reject_invalid_python_names() {
        let ir = ApiGraph::default();
        let mut out = Artifacts::new();
        let error = PySdk::new()
            .module("example.com/bookstore/sdk")
            .root_export("exceptions-user", "fail")
            .to("generated/sdk-py")
            .generate(&ir, &mut out, &cx(), None)
            .unwrap_err();
        assert!(error.to_string().contains("invalid module"), "{error}");
    }

    #[test]
    fn pysdk_target_emits_pyproject_metadata() {
        let ir = ApiGraph::default();
        let target = PySdk::new()
            .module("example.com/bookstore/sdk")
            .package(
                SdkPackageMetadata::new()
                    .name("bookstore-sdk")
                    .version("1.2.3")
                    .description("Bookstore SDK")
                    .license("MIT")
                    .repository("https://example.com/repo.git")
                    .homepage("https://example.com")
                    .documentation("https://example.com/docs")
                    .keywords(["bookstore", "sdk"]),
            )
            .to("generated/sdk-py");

        let mut out = Artifacts::new();
        target.generate(&ir, &mut out, &cx(), None).unwrap();

        let pyproject = out
            .files()
            .iter()
            .find(|file| file.path == "generated/sdk-py/pyproject.toml")
            .expect("PySdk must emit pyproject.toml package metadata");
        assert!(
            pyproject.text.contains("[build-system]"),
            "{}",
            pyproject.text
        );
        assert!(
            pyproject.text.contains("name = \"bookstore-sdk\""),
            "{}",
            pyproject.text
        );
        assert!(
            pyproject.text.contains("version = \"1.2.3\""),
            "{}",
            pyproject.text
        );
        assert!(
            pyproject.text.contains("dependencies = [\"pydantic>=2\"]"),
            "{}",
            pyproject.text
        );
        assert!(
            pyproject.text.contains("description = \"Bookstore SDK\""),
            "{}",
            pyproject.text
        );
        assert!(
            pyproject.text.contains("license = { text = \"MIT\" }"),
            "{}",
            pyproject.text
        );
        assert!(
            pyproject
                .text
                .contains("Repository = \"https://example.com/repo.git\""),
            "{}",
            pyproject.text
        );
        assert!(
            pyproject.text.contains("\"sdk\" = \".\""),
            "{}",
            pyproject.text
        );
        assert!(
            !pyproject.text.contains("[project.scripts]"),
            "PySdk without .cli() must not emit [project.scripts]: {}",
            pyproject.text
        );
        let publishing = out
            .files()
            .iter()
            .find(|file| file.path == "generated/sdk-py/PUBLISHING.md")
            .expect("PySdk must emit a publishing recipe with package metadata");
        assert!(publishing.text.contains("Package: `bookstore-sdk`"));
        assert!(publishing.text.contains("python3 -m build"));
    }

    #[test]
    fn pysdk_cli_emits_project_scripts_before_setuptools() {
        let ir = ApiGraph::default();
        let with_cli = PySdk::new()
            .module("example.com/bookstore/sdk")
            .package(
                SdkPackageMetadata::new()
                    .name("bookstore-sdk")
                    .version("1.2.3")
                    .description("Bookstore SDK")
                    .license("MIT")
                    .repository("https://example.com/repo.git")
                    .homepage("https://example.com")
                    .documentation("https://example.com/docs")
                    .keywords(["bookstore", "sdk"]),
            )
            .to("generated/sdk-py")
            .cli("bookstore");
        let mut cli_out = Artifacts::new();
        with_cli.generate(&ir, &mut cli_out, &cx(), None).unwrap();
        let cli_pyproject = cli_out
            .files()
            .iter()
            .find(|file| file.path == "generated/sdk-py/pyproject.toml")
            .expect("PySdk must emit pyproject.toml package metadata");
        let scripts = "[project.scripts]\n\"bookstore\" = \"sdk.cli:main\"";
        assert!(
            cli_pyproject.text.contains(scripts),
            "{}",
            cli_pyproject.text
        );
        let scripts_at = cli_pyproject
            .text
            .find(scripts)
            .expect("scripts block must be present");
        let setuptools_at = cli_pyproject
            .text
            .find("[tool.setuptools]")
            .expect("[tool.setuptools] must be present");
        assert!(
            scripts_at < setuptools_at,
            "[project.scripts] must precede [tool.setuptools]: {}",
            cli_pyproject.text
        );
    }

    #[test]
    fn pysdk_cli_rejects_empty_program() {
        let ir = ApiGraph::default();
        let mut out = Artifacts::new();
        let error = PySdk::new()
            .module("example.com/bookstore/sdk")
            .to("generated/sdk-py")
            .cli("")
            .generate(&ir, &mut out, &cx(), None)
            .unwrap_err();
        assert!(matches!(error, crate::CoreError::Config { .. }), "{error}");
        assert!(
            error.to_string().contains("cli"),
            "error must name the method: {error}"
        );
        assert!(
            error.to_string().contains("empty") || error.to_string().contains("non-empty"),
            "{error}"
        );
    }

    /// A name that kebab-normalizes cleanly can still be unusable verbatim, and verbatim is how it
    /// is emitted: `prog=`, `_PROGRAM`, and the `[project.scripts]` key an installer turns into a
    /// file in `bin/`.
    #[test]
    fn pysdk_cli_rejects_a_program_name_it_cannot_emit_verbatim() {
        for program in ["book store", "books/get", "book;rm", "..."] {
            let ir = ApiGraph::default();
            let mut out = Artifacts::new();
            let error = PySdk::new()
                .module("example.com/bookstore/sdk")
                .to("generated/sdk-py")
                .cli(program)
                .generate(&ir, &mut out, &cx(), None)
                .unwrap_err();
            assert!(
                matches!(error, crate::CoreError::Config { .. }),
                "{program:?}: {error}"
            );
            assert!(
                error.to_string().contains(program),
                "the error must quote the name: {error}"
            );
        }
        let ir = ApiGraph::default();
        let mut out = Artifacts::new();
        PySdk::new()
            .module("example.com/bookstore/sdk")
            .to("generated/sdk-py")
            .cli("book_store.v2")
            .generate(&ir, &mut out, &cx(), None)
            .expect("a conventional console-script name stays accepted");
    }

    #[test]
    fn pysdk_cli_rejects_source_only() {
        let ir = ApiGraph::default();
        let mut out = Artifacts::new();
        let error = PySdk::new()
            .module("example.com/bookstore/sdk")
            .to("generated/sdk-py")
            .cli("bookstore")
            .source_only()
            .generate(&ir, &mut out, &cx(), None)
            .unwrap_err();
        assert!(matches!(error, crate::CoreError::Config { .. }), "{error}");
        let message = error.to_string();
        assert!(message.contains("cli"), "{message}");
        assert!(
            message.contains("source_only") || message.contains("package_metadata"),
            "{message}"
        );
    }

    #[test]
    fn gosdk_cli_rejects_empty_program() {
        let ir = ApiGraph::default();
        let mut out = Artifacts::new();
        let error = GoSdk::new()
            .module("example.com/bookstore/sdk")
            .to("generated/sdk-go")
            .cli("")
            .generate(&ir, &mut out, &cx(), None)
            .unwrap_err();
        assert!(matches!(error, crate::CoreError::Config { .. }), "{error}");
        assert!(
            error.to_string().contains("cli"),
            "error must name the method: {error}"
        );
        assert!(
            error.to_string().contains("empty") || error.to_string().contains("non-empty"),
            "{error}"
        );
    }

    #[test]
    fn gosdk_cli_rejects_a_program_name_it_cannot_emit_verbatim() {
        for program in ["book store", "books/get", "book;rm", "..."] {
            let ir = ApiGraph::default();
            let mut out = Artifacts::new();
            let error = GoSdk::new()
                .module("example.com/bookstore/sdk")
                .to("generated/sdk-go")
                .cli(program)
                .generate(&ir, &mut out, &cx(), None)
                .unwrap_err();
            assert!(
                matches!(error, crate::CoreError::Config { .. }),
                "{program:?}: {error}"
            );
            assert!(
                error.to_string().contains(program),
                "the error must quote the name: {error}"
            );
        }
    }

    /// Go has no `[project.scripts]` equivalent — `cmd/<program>/main.go` compiles standalone —
    /// so `.cli(...)` with `.source_only()` is not a contradiction.
    #[test]
    fn gosdk_cli_allows_source_only() {
        let ir = ApiGraph::default();
        let mut out = Artifacts::new();
        GoSdk::new()
            .module("example.com/bookstore/sdk")
            .to("generated/sdk-go")
            .cli("bookstore")
            .source_only()
            .generate(&ir, &mut out, &cx(), None)
            .expect("GoSdk::cli does not require package metadata");
    }

    #[test]
    fn pysdk_source_only_omits_docs_and_package_metadata() {
        let ir = ApiGraph::default();
        let target = PySdk::new()
            .module("example.com/bookstore/sdk")
            .to("generated/sdk-py")
            .source_only();

        let mut out = Artifacts::new();
        target.generate(&ir, &mut out, &cx(), None).unwrap();

        for path in [
            "generated/sdk-py/README.md",
            "generated/sdk-py/reference.md",
            "generated/sdk-py/pyproject.toml",
            "generated/sdk-py/PUBLISHING.md",
        ] {
            assert!(
                !out.files().iter().any(|file| file.path == path),
                "source_only should not emit {path}"
            );
        }
    }

    #[test]
    fn tssdk_target_errors_when_unconfigured() {
        // An unconfigured TsSdk (no module / no dir) is a typed Config error, not a panic — exactly
        // like PySdk/GoSdk; only the proper noun differs.
        let ir = ApiGraph::default();
        let mut out = Artifacts::new();
        assert!(
            matches!(
                TsSdk::new().generate(&ir, &mut out, &cx(), None),
                Err(crate::CoreError::Config { .. })
            ),
            "TsSdk with no module must be a Config error"
        );
        assert!(
            matches!(
                TsSdk::new()
                    .module("x.com/sdk")
                    .generate(&ir, &mut out, &cx(), None),
                Err(crate::CoreError::Config { .. })
            ),
            "TsSdk with a module but no output dir must be a Config error"
        );
    }

    #[test]
    fn tssdk_target_writes_under_the_output_dir_and_is_deterministic() {
        let ir = ApiGraph::default();
        let target = TsSdk::new()
            .module("example.com/bookstore/sdk")
            .to("generated/sdk-ts/");

        // A configured run writes one Artifact per generated TypeScript file, all anchored under the
        // (slash-trimmed) output dir.
        let mut out = Artifacts::new();
        target.generate(&ir, &mut out, &cx(), None).unwrap();
        assert!(
            !out.files().is_empty(),
            "a configured TsSdk run must emit at least one Artifact"
        );
        for artifact in out.files() {
            assert!(
                artifact.path.starts_with("generated/sdk-ts/"),
                "every Artifact path must be under the output dir, got {:?}",
                artifact.path
            );
        }

        // The trimmed output dir is the loop-safety anchor (so the pipeline never re-ingests the
        // generated *.ts); an unconfigured target anchors nothing.
        assert_eq!(
            target.output_anchors(),
            vec!["generated/sdk-ts".to_string()]
        );
        let leftover = TsSdk::new().output_anchors();
        assert!(leftover.is_empty(), "{leftover:?}");

        // Two fresh runs over the same IR yield byte-identical Artifacts (T-05-02-03 determinism).
        let mut out2 = Artifacts::new();
        target.generate(&ir, &mut out2, &cx(), None).unwrap();
        let first: Vec<(&str, &str)> = out
            .files()
            .iter()
            .map(|a| (a.path.as_str(), a.text.as_str()))
            .collect();
        let second: Vec<(&str, &str)> = out2
            .files()
            .iter()
            .map(|a| (a.path.as_str(), a.text.as_str()))
            .collect();
        assert_eq!(first, second, "two TsSdk runs must be byte-identical");
    }

    #[test]
    fn tssdk_package_configuration_enables_metadata() {
        let ir = ApiGraph::default();
        let mut out = Artifacts::new();
        TsSdk::new()
            .module("@example/bookstore-sdk")
            .to("generated/sdk-ts")
            .package(SdkPackageMetadata::new().version("2.0.0"))
            .generate(&ir, &mut out, &cx(), None)
            .unwrap();

        for path in [
            "generated/sdk-ts/package.json",
            "generated/sdk-ts/tsconfig.json",
            "generated/sdk-ts/PUBLISHING.md",
        ] {
            assert!(
                out.files().iter().any(|file| file.path == path),
                "package configuration should emit {path}"
            );
        }
    }

    #[test]
    fn python_sources_error_when_unconfigured() {
        // Both Python sources reject zero inputs and many inputs with a typed Config error, exactly
        // like GoGin — the single-input guard is identical; only the proper noun differs.
        let cx = cx();
        assert!(
            matches!(
                FastApi::new().load(&cx, None),
                Err(crate::CoreError::Config { .. })
            ),
            "FastApi with no inputs must be a Config error"
        );
        assert!(
            matches!(
                FastApi::new().inputs(["a", "b"]).load(&cx, None),
                Err(crate::CoreError::Config { .. })
            ),
            "FastApi with many inputs must be a Config error"
        );
        assert!(
            matches!(
                Flask::new().load(&cx, None),
                Err(crate::CoreError::Config { .. })
            ),
            "Flask with no inputs must be a Config error"
        );
        assert!(
            matches!(
                Flask::new().inputs(["a", "b"]).load(&cx, None),
                Err(crate::CoreError::Config { .. })
            ),
            "Flask with many inputs must be a Config error"
        );
    }

    #[test]
    fn go_gin_supports_separate_route_and_schema_packages() {
        let project = temp_project("go-gin-scopes");
        std::fs::create_dir_all(project.join("ginstub")).unwrap();
        std::fs::create_dir_all(project.join("internal/api")).unwrap();
        std::fs::create_dir_all(project.join("internal/dto")).unwrap();
        std::fs::write(
            project.join("go.mod"),
            r"module example.com/scoped

go 1.22

require github.com/gin-gonic/gin v0.0.0

replace github.com/gin-gonic/gin => ./ginstub
",
        )
        .unwrap();
        std::fs::write(
            project.join("ginstub/go.mod"),
            "module github.com/gin-gonic/gin\n\ngo 1.22\n",
        )
        .unwrap();
        std::fs::write(
            project.join("ginstub/gin.go"),
            r"package gin

type HandlerFunc func(*Context)
type Engine struct{}
type Context struct{}

func (e *Engine) POST(string, HandlerFunc) {}
func (c *Context) ShouldBindJSON(any) error { return nil }
func (c *Context) JSON(int, any) {}
",
        )
        .unwrap();
        std::fs::write(
            project.join("internal/dto/models.go"),
            r#"package dto

type CreateRequest struct {
	Name string `json:"name"`
}

type CreateResponse struct {
	ID string `json:"id"`
}
"#,
        )
        .unwrap();
        std::fs::write(
            project.join("internal/api/handlers.go"),
            r#"package api

import (
	"example.com/scoped/internal/dto"
	"github.com/gin-gonic/gin"
)

type Server struct{ R *gin.Engine }

func (s Server) Register() {
	s.R.POST("/items", s.create)
}

func (s Server) create(c *gin.Context) {
	var input dto.CreateRequest
	_ = c.ShouldBindJSON(&input)
	c.JSON(200, dto.CreateResponse{})
}
"#,
        )
        .unwrap();

        let graph = GoGin::new()
            .inputs(["."])
            .route_packages(["./internal/api"])
            .schema_packages(["./internal/dto"])
            .load(&Cx::new(project), None)
            .unwrap();

        assert_eq!(graph.operations.len(), 1);
        let op = &graph.operations[0];
        assert_eq!(op.path, "/items");
        assert_eq!(
            op.request_body.as_ref().map(|body| body.ref_id.as_str()),
            Some("internal/dto.CreateRequest")
        );
        assert!(graph
            .schemas
            .iter()
            .any(|schema| schema.id == "internal/dto.CreateResponse"));
    }

    #[test]
    fn nestjs_source_errors_when_unconfigured() {
        // The TypeScript source rejects zero inputs and many inputs with a typed Config error,
        // exactly like the Python/Go sources — the single-input guard is identical; only the proper
        // noun differs. It calls the SAME build_graph (language detected from the target, rule 3/4).
        let cx = cx();
        assert!(
            matches!(
                NestJs::new().load(&cx, None),
                Err(crate::CoreError::Config { .. })
            ),
            "NestJs with no inputs must be a Config error"
        );
        assert!(
            matches!(
                NestJs::new().inputs(["a", "b"]).load(&cx, None),
                Err(crate::CoreError::Config { .. })
            ),
            "NestJs with many inputs must be a Config error"
        );
    }

    #[test]
    fn header_prepends_to_go_files_only_and_is_idempotent() {
        let mut out = Artifacts::new();
        out.create("openapi.yaml", "openapi: 3.1.0\n").unwrap();
        out.create("sdk/client.go", "package sdk\n").unwrap();
        Header::generated().run(&mut out, &cx()).unwrap();
        let go = out
            .files()
            .iter()
            .find(|f| f.path == "sdk/client.go")
            .unwrap();
        assert!(
            go.text
                .starts_with("// Code generated by gnr8. DO NOT EDIT.\n"),
            "go file gets the header: {:?}",
            go.text
        );
        let yaml = out
            .files()
            .iter()
            .find(|f| f.path == "openapi.yaml")
            .unwrap();
        assert!(
            !yaml.text.contains("Code generated"),
            "non-go file is untouched"
        );
        // Idempotent: running twice does not double the header.
        Header::generated().run(&mut out, &cx()).unwrap();
        let go2 = out
            .files()
            .iter()
            .find(|f| f.path == "sdk/client.go")
            .unwrap();
        assert_eq!(go2.text.matches("Code generated").count(), 1);
    }

    #[test]
    fn format_command_rewrites_artifacts_before_host_ownership() {
        let mut out = Artifacts::new();
        out.create("generated/openapi.json", "{\"openapi\":\"3.1.0\"}\n")
            .unwrap();
        FormatCommand::new("/bin/sh")
            .args([
                "-c",
                "printf '{\"openapi\":\"3.1.0\",\"formatted\":true}\\n' > generated/openapi.json",
            ])
            .run(&mut out, &cx())
            .unwrap();

        let artifact = out
            .files()
            .iter()
            .find(|artifact| artifact.path == "generated/openapi.json")
            .unwrap();
        assert_eq!(
            artifact.text,
            "{\"openapi\":\"3.1.0\",\"formatted\":true}\n"
        );
    }

    #[test]
    fn format_command_allocates_unique_temp_dirs_concurrently() {
        const WORKERS: usize = 16;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(WORKERS));
        let handles: Vec<_> = (0..WORKERS)
            .map(|_| {
                let barrier = std::sync::Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    create_unique_postprocess_dir(std::path::Path::new("/tmp/project"))
                })
            })
            .collect();
        let paths: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap().unwrap())
            .collect();
        let unique: std::collections::BTreeSet<_> = paths.iter().cloned().collect();
        for path in &unique {
            std::fs::remove_dir(path).unwrap();
        }
        assert_eq!(unique.len(), WORKERS);
    }

    #[test]
    fn format_command_rejects_undeclared_artifacts() {
        let mut out = Artifacts::new();
        out.create("generated/openapi.json", "{}\n").unwrap();
        let err = FormatCommand::new("/bin/sh")
            .args([
                "-c",
                "mkdir -p generated && printf x > generated/extra.json",
            ])
            .run(&mut out, &cx())
            .unwrap_err();
        assert!(err.to_string().contains("undeclared artifact"), "{err}");
    }

    fn static_docs(dir: &str) -> BuiltinTarget {
        BuiltinTarget::StaticDocs(StaticDocs::new().to(dir))
    }

    /// Run a `StaticDocs` declaration through its one entry point, the `generate_target` arm.
    fn generate_static_docs(
        docs: &BuiltinTarget,
        siblings: &[(usize, &BuiltinTarget)],
    ) -> Result<Artifacts, crate::CoreError> {
        let mut out = Artifacts::new();
        super::generate_target(
            docs,
            &ApiGraph::default(),
            &mut out,
            &cx(),
            None,
            &PlanTargets::new(siblings),
        )?;
        Ok(out)
    }

    #[test]
    fn static_docs_without_dir_is_a_config_error() {
        let docs = static_docs("");
        let err = generate_static_docs(&docs, &[(0, &docs)]).unwrap_err();
        assert!(
            matches!(err, crate::CoreError::Config { .. }),
            "an empty dir is a configuration error: {err:?}"
        );
        assert!(err.to_string().contains("StaticDocs"), "{err}");
        assert!(err.to_string().contains(".to("), "{err}");
    }

    #[test]
    fn static_docs_dir_inside_an_sdk_dir_is_refused_naming_both() {
        let go = BuiltinTarget::GoSdk(
            GoSdk::new()
                .module("example.com/bookstore/sdk")
                .to("generated/sdk"),
        );
        let py = BuiltinTarget::PySdk(PySdk::new().module("bookstore").to("generated/py/"));
        for (dir, sdk, sdk_dir) in [
            ("generated/sdk/docs", &go, "generated/sdk"),
            ("generated/sdk", &go, "generated/sdk"),
            ("generated/sdk/", &go, "generated/sdk"),
            ("generated", &go, "generated/sdk"),
            ("generated/py/reference", &py, "generated/py"),
        ] {
            let docs = static_docs(dir);
            let err = generate_static_docs(&docs, &[(0, sdk), (1, &docs)]).unwrap_err();
            let text = err.to_string();
            assert!(
                matches!(err, crate::CoreError::Config { .. }),
                "{dir}: {err:?}"
            );
            assert!(text.contains("StaticDocs"), "{dir}: {text}");
            assert!(text.contains(sdk.label()), "{dir}: {text}");
            assert!(text.contains(sdk_dir), "{dir}: {text}");
            assert!(text.contains(dir.trim_end_matches('/')), "{dir}: {text}");
        }

        // A sibling directory that merely shares a name prefix is not nested.
        let docs = static_docs("generated/sdk-docs");
        generate_static_docs(&docs, &[(0, &go), (1, &docs)])
            .expect("a sibling directory with a shared name prefix is not inside the SDK");
    }

    /// A schema patch edits only the OpenAPI document it is declared on, while docs pages and their
    /// samples read the graph. In one plan with `StaticDocs`, a patch that changes a fact a docs
    /// page prints would make the two artifacts disagree, so it is refused and the user is pointed
    /// to the one place every artifact reads: the graph.
    #[test]
    fn static_docs_refuses_a_schema_patch_that_changes_a_documented_field_fact() {
        let docs = static_docs("generated/docs");
        let mut pattern = OpenApiFieldPatch::new("title");
        pattern.constraints.pattern = Some("^[a-z]+$".to_string());
        let mut multiple_of = OpenApiFieldPatch::new("title");
        multiple_of.constraints.multiple_of = Some("5".to_string());
        let mut unique_items = OpenApiFieldPatch::new("title");
        unique_items.constraints.unique_items = true;
        let cases: [(OpenApiFieldPatch, &str); 8] = [
            (OpenApiFieldPatch::new("title").min_length(3), "minLength"),
            (
                OpenApiFieldPatch::new("title").enum_values(["a", "b"]),
                "enum",
            ),
            (
                OpenApiFieldPatch::new("title").description("Shown in docs"),
                "description",
            ),
            (
                OpenApiFieldPatch::new("title").default_string("x"),
                "default",
            ),
            (OpenApiFieldPatch::new("title").example_number(4), "example"),
            (pattern, "pattern"),
            (multiple_of, "multipleOf"),
            (unique_items, "uniqueItems"),
        ];
        for (field, fact) in cases {
            for (label, openapi) in [
                (
                    "OpenApi31",
                    BuiltinTarget::OpenApi31(
                        OpenApi31::new()
                            .to("generated/openapi.yaml")
                            .schema_patch(OpenApiSchemaPatch::new("Book").field(field.clone())),
                    ),
                ),
                (
                    "OpenApi31Json",
                    BuiltinTarget::OpenApi31Json(
                        OpenApi31Json::new()
                            .to("generated/openapi.json")
                            .schema_patch(OpenApiSchemaPatch::new("Book").field(field.clone())),
                    ),
                ),
            ] {
                let err = generate_static_docs(&docs, &[(0, &openapi), (1, &docs)]).unwrap_err();
                let text = err.to_string();
                assert!(
                    matches!(err, crate::CoreError::Config { .. }),
                    "{label} {fact}: {err:?}"
                );
                assert!(text.contains("StaticDocs"), "{text}");
                assert!(text.contains(label), "{text}");
                assert!(text.contains("Book.title"), "{text}");
                assert!(text.contains(&format!("`{fact}`")), "{text}");
                assert!(text.contains("Transform"), "{text}");
            }
        }

        // Vendor extensions are not printed on a docs page, so a patch that only adds them leaves
        // the two artifacts agreeing.
        let extensions_only = BuiltinTarget::OpenApi31(
            OpenApi31::new().to("generated/openapi.yaml").schema_patch(
                OpenApiSchemaPatch::new("Book")
                    .field(OpenApiFieldPatch::new("title").extension_bool("x-public", true)),
            ),
        );
        generate_static_docs(&docs, &[(0, &extensions_only), (1, &docs)])
            .expect("an extension-only patch changes nothing a docs page prints");
    }

    /// An SDK's `reference.md` prints the same field facts a `StaticDocs` page prints, from the
    /// same docs model, so an SDK that writes its docs refuses the same patch even with no
    /// `StaticDocs` in the plan; one declared `without_docs()` prints no field fact and is left
    /// alone.
    #[test]
    fn sdk_docs_refuse_a_schema_patch_that_changes_a_documented_field_fact() {
        let mut field = OpenApiFieldPatch::new("title");
        field.constraints.multiple_of = Some("2".to_string());
        field.constraints.unique_items = true;
        let openapi = BuiltinTarget::OpenApi31(
            OpenApi31::new()
                .to("generated/openapi.yaml")
                .schema_patch(OpenApiSchemaPatch::new("Book").field(field)),
        );
        for sdk in [
            BuiltinTarget::PySdk(PySdk::new().module("bookstore").to("generated/py")),
            BuiltinTarget::TsSdk(TsSdk::new().module("bookstore").to("generated/ts")),
        ] {
            let mut out = Artifacts::new();
            let err = super::generate_target(
                &sdk,
                &ApiGraph::default(),
                &mut out,
                &cx(),
                None,
                &PlanTargets::new(&[(0, &openapi), (1, &sdk)]),
            )
            .unwrap_err();
            let text = err.to_string();
            assert!(matches!(err, crate::CoreError::Config { .. }), "{err:?}");
            assert!(text.contains(sdk.label()), "{text}");
            assert!(text.contains("reference.md"), "{text}");
            assert!(text.contains("Book.title"), "{text}");
            assert!(text.contains("`multipleOf`, `uniqueItems`"), "{text}");
            assert!(text.contains("without_docs()"), "{text}");
            assert!(
                out.files().is_empty(),
                "nothing is emitted before the refusal"
            );
        }
        let quiet = BuiltinTarget::PySdk(
            PySdk::new()
                .module("bookstore")
                .to("generated/py")
                .without_docs(),
        );
        let mut out = Artifacts::new();
        super::generate_target(
            &quiet,
            &ApiGraph::default(),
            &mut out,
            &cx(),
            None,
            &PlanTargets::new(&[(0, &openapi), (1, &quiet)]),
        )
        .expect("an SDK that writes no docs prints no field fact");
    }

    #[test]
    fn plan_targets_yields_sibling_sdks_in_plan_order() {
        let ts = BuiltinTarget::TsSdk(TsSdk::new().module("bookstore").to("generated/ts"));
        let openapi = BuiltinTarget::OpenApi31(OpenApi31::new().to("generated/openapi.yaml"));
        let go_one = BuiltinTarget::GoSdk(GoSdk::new().module("example.com/one").to("gen/one"));
        let py = BuiltinTarget::PySdk(PySdk::new().module("bookstore").to("generated/py"));
        let docs = static_docs("generated/docs");
        let go_two = BuiltinTarget::GoSdk(GoSdk::new().module("example.com/two").to("gen/two"));
        let targets = [
            (0, &ts),
            (1, &openapi),
            (2, &go_one),
            (4, &py),
            (5, &docs),
            (6, &go_two),
        ];
        let plan = PlanTargets::new(&targets);
        let seen: Vec<(ContractTestLanguage, String)> = plan
            .sdks()
            .map(|sdk| {
                let dir = match sdk {
                    SiblingSdk::Go(t) => t.dir.clone(),
                    SiblingSdk::Python(t) => t.dir.clone(),
                    SiblingSdk::TypeScript(t) => t.dir.clone(),
                };
                (sdk.language(), dir)
            })
            .collect();
        assert_eq!(
            seen,
            vec![
                (ContractTestLanguage::TypeScript, "generated/ts".to_string()),
                (ContractTestLanguage::Go, "gen/one".to_string()),
                (ContractTestLanguage::Python, "generated/py".to_string()),
                (ContractTestLanguage::Go, "gen/two".to_string()),
            ]
        );
        assert_eq!(PlanTargets::new(&[]).sdks().count(), 0);
    }

    #[test]
    fn empty_api_overrides_still_sorts_schema_uses() {
        let mut graph = ApiGraph {
            schema_uses: vec![
                crate::graph::SchemaUseRoot {
                    schema_id: "pkg.Zebra".to_string(),
                    use_: crate::graph::SchemaUse::Output,
                },
                crate::graph::SchemaUseRoot {
                    schema_id: "pkg.Alpha".to_string(),
                    use_: crate::graph::SchemaUse::Input,
                },
            ],
            ..ApiGraph::default()
        };
        let cx = Cx::new(std::path::PathBuf::from("."));
        ApiOverrides::new()
            .apply(&mut graph, &cx)
            .expect("empty ApiOverrides succeeds");
        assert_eq!(
            graph
                .schema_uses
                .iter()
                .map(|r| r.schema_id.as_str())
                .collect::<Vec<_>>(),
            vec!["pkg.Alpha", "pkg.Zebra"]
        );
    }

    #[test]
    fn disabled_contract_test_suites_still_validates_target_exclusions() {
        let graph = ApiGraph::default();
        let spec = BuiltinTarget::GoSdk(
            GoSdk::new()
                .to("sdks/go")
                .module("example.com/sdk")
                .without_contract_tests()
                .exclude(OperationSelector::operation("nonexistentOp")),
        );
        let err = super::target_contract_test_suites(&spec, &graph)
            .expect_err("disabled contract_tests must still reject invalid operation exclusions");
        assert!(
            err.to_string().contains("nonexistentOp"),
            "unexpected error: {err}"
        );

        let bad_root = BuiltinTarget::GoSdk(
            GoSdk::new()
                .to("sdks/go")
                .module("example.com/sdk")
                .without_contract_tests()
                .model_root("NoSuchSchema"),
        );
        let err = super::target_contract_test_suites(&bad_root, &graph)
            .expect_err("disabled contract_tests must still reject invalid model roots");
        assert!(
            err.to_string().contains("NoSuchSchema"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn go_test_file_header_prefix_ignores_only_valid_test_bodies() {
        let valid_a = b"//go:build unit\npackage app\n\nimport (\n\t\"testing\"\n)\n\nfunc TestOne(t *testing.T) {\n\tprintln(\"a\")\n}\n";
        let valid_b = b"//go:build unit\npackage app\n\nimport (\n\t\"testing\"\n)\n\nfunc TestOne(t *testing.T) {\n\tprintln(\"b\")\n\t// extra body\n}\n";
        assert_eq!(
            go_test_file_header_prefix(valid_a),
            go_test_file_header_prefix(valid_b),
            "editing only the test function body must keep the header prefix identical"
        );
        assert!(go_test_file_header_prefix(valid_a).is_some());

        // Changing build tag, package name, or imports changes the header prefix.
        let diff_build = b"//go:build integration\npackage app\n\nimport (\n\t\"testing\"\n)\n\nfunc TestOne(t *testing.T) {}\n";
        let diff_pkg = b"//go:build unit\npackage app_test\n\nimport (\n\t\"testing\"\n)\n\nfunc TestOne(t *testing.T) {}\n";
        let diff_import = b"//go:build unit\npackage app\n\nimport (\n\t\"fmt\"\n\t\"testing\"\n)\n\nfunc TestOne(t *testing.T) {}\n";
        assert_ne!(
            go_test_file_header_prefix(valid_a),
            go_test_file_header_prefix(diff_build)
        );
        assert_ne!(
            go_test_file_header_prefix(valid_a),
            go_test_file_header_prefix(diff_pkg)
        );
        assert_ne!(
            go_test_file_header_prefix(valid_a),
            go_test_file_header_prefix(diff_import)
        );

        // Malformed headers, missing separators, unterminated comments/strings, and embed/C
        // imports must fail closed (`None`) so the entire file is hashed.
        for fail_closed in [
            &b"package\n"[..],
            &b"package _\nfunc TestX() {}\n"[..],
            &b"package p func TestX() {}\n"[..],
            &b"/* unterminated\npackage p\nfunc TestX() {}\n"[..],
            &b"package p\nimport \"unterminated\nfunc TestX() {}\n"[..],
            &b"package p\nimport \"fmt\" \"os\"\nfunc TestX() {}\n"[..],
            &b"package p\ngarbage token\nfunc TestX() {}\n"[..],
            &b"package p\nimport \"embed\"\n//go:embed data.txt\nvar data string\n"[..],
            &b"package p\nimport _ \"embed\"\nfunc TestX() {}\n"[..],
            &b"package p\nimport \"C\"\nfunc TestX() {}\n"[..],
            &b"package p\nimport \"\\x65mbed\"\nfunc TestX() {}\n"[..],
        ] {
            assert!(
                go_test_file_header_prefix(fail_closed).is_none(),
                "expected fail-closed full hashing for {:?}",
                String::from_utf8_lossy(fail_closed)
            );
        }
    }

    #[test]
    fn parse_local_replacements_handles_quoted_paths_and_blocks() {
        let cx = go_module_cx("parse-quoted-replace");
        let dir_with_space = cx.project_root.join("dir with space");
        let dir_raw = cx.project_root.join("raw-mod");
        std::fs::create_dir_all(&dir_with_space).expect("create spaced dir");
        std::fs::create_dir_all(&dir_raw).expect("create raw dir");
        std::fs::write(
            cx.project_root.join("go.mod"),
            concat!(
                "module example.com/root\n\n",
                "go 1.22\n\n",
                "replace example.com/one => \"./dir with space\" // trailing comment\n",
                "replace (\n",
                "    example.com/two v1.0.0 => `./raw-mod`\n",
                "    example.com/remote => example.com/other v1.2.3\n",
                ")\n",
            ),
        )
        .expect("write go.mod");

        let reps = parse_local_replacements(&cx.project_root).expect("parse replacements");
        let _ = std::fs::remove_dir_all(&cx.project_root);
        assert_eq!(reps.len(), 2);
        assert_eq!(reps[0].module_path, "example.com/one");
        assert_eq!(reps[0].dir, dir_with_space);
        assert_eq!(reps[1].module_path, "example.com/two");
        assert_eq!(reps[1].dir, dir_raw);
    }

    /// Helper: make an isolated temporary workspace with a pure-stdlib Go module under `core/` and
    /// two sibling local replacement modules under `used/` and `unused/`.
    fn make_go_differential_workspace(label: &str) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-diff-{label}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let core = root.join("core");
        let used = root.join("used");
        let unused = root.join("unused");
        std::fs::create_dir_all(core.join("pkg")).expect("create core/pkg");
        std::fs::create_dir_all(&used).expect("create used");
        std::fs::create_dir_all(&unused).expect("create unused");

        std::fs::write(used.join("go.mod"), "module example.com/used\n\ngo 1.22\n")
            .expect("used/go.mod");
        std::fs::write(
            used.join("used.go"),
            "package used\n\ntype UsedModel struct {\n\tAlpha string `json:\"alpha\"`\n}\n",
        )
        .expect("used/used.go");

        std::fs::write(
            unused.join("go.mod"),
            "module example.com/unused\n\ngo 1.22\n",
        )
        .expect("unused/go.mod");
        std::fs::write(
            unused.join("unused.go"),
            "package unused\n\ntype UnusedModel struct {\n\tQuiet string `json:\"quiet\"`\n}\n",
        )
        .expect("unused/unused.go");

        std::fs::write(
            core.join("go.mod"),
            concat!(
                "module example.com/core\n\n",
                "go 1.22\n\n",
                "require (\n",
                "\texample.com/used v0.0.0\n",
                "\texample.com/unused v0.0.0\n",
                ")\n\n",
                "replace (\n",
                "\texample.com/used => ../used\n",
                "\texample.com/unused => ../unused\n",
                ")\n",
            ),
        )
        .expect("core/go.mod");
        std::fs::write(
            core.join("pkg/app.go"),
            concat!(
                "package pkg\n\n",
                "import \"example.com/used\"\n\n",
                "type CoreModel struct {\n",
                "\tNested used.UsedModel `json:\"nested\"`\n",
                "}\n",
            ),
        )
        .expect("core/pkg/app.go");
        std::fs::write(
            core.join("pkg/app_test.go"),
            concat!(
                "package pkg\n\n",
                "import \"testing\"\n\n",
                "func TestCore(t *testing.T) {\n",
                "\t_ = CoreModel{}\n",
                "}\n",
            ),
        )
        .expect("core/pkg/app_test.go");

        (root, core, used, unused)
    }

    fn go_gin_cache_entries(cx: &Cx) -> Vec<PathBuf> {
        let dir = cache_dir(cx).join("sources").join("go-gin");
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return Vec::new();
        };
        let mut out: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
            .collect();
        out.sort();
        out
    }

    #[test]
    fn go_gin_differential_test_file_body_hits_cache_while_header_and_malformed_edits_invalidate() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let (root, core, _used, _unused) = make_go_differential_workspace("test-files");
        let cx = Cx::new(root.clone());
        let src = GoGin::new().inputs(["core"]);

        // 1. Warm cache.
        let initial = src.load(&cx, None).expect("initial GoGin load");
        let entries_before = go_gin_cache_entries(&cx);
        assert_eq!(
            entries_before.len(),
            1,
            "initial load must write one cache entry"
        );
        let key_before = entries_before[0].clone();

        // 2. Edit ONLY the body of `app_test.go`: must reuse the exact same cache key (HIT) and
        // match a fresh uncached extraction.
        std::fs::write(
            core.join("pkg/app_test.go"),
            concat!(
                "package pkg\n\n",
                "import \"testing\"\n\n",
                "func TestCore(t *testing.T) {\n",
                "\t_ = CoreModel{}\n",
                "\t// edited body only\n",
                "}\n",
            ),
        )
        .expect("edit test body");
        let after_body_edit = src.load(&cx, None).expect("load after test body edit");
        assert_eq!(
            go_gin_cache_entries(&cx),
            vec![key_before.clone()],
            "editing only a *_test.go function body must hit the existing cache key"
        );
        assert_eq!(initial, after_body_edit);

        // 3. Conflicting test package name in `app_test.go` must invalidate the cache key, miss
        // the cached clean graph, and decline caching the resulting `source.load.failed` graph.
        let key_clean =
            go_gin_cache_key(&core, &[], &[], &extractor("h1"), &cx).expect("clean key");
        std::fs::write(
            core.join("pkg/app_test.go"),
            "package wrongname\n\nimport \"testing\"\n\nfunc TestCore(t *testing.T) {}\n",
        )
        .expect("write conflicting test package name");
        assert_ne!(
            Some(key_clean),
            go_gin_cache_key(&core, &[], &[], &extractor("h1"), &cx),
            "changing package name in *_test.go must invalidate the cache key"
        );
        let cached_conflict = src.load(&cx, None).expect("load with conflicting test pkg");
        assert!(cached_conflict
            .diagnostics
            .iter()
            .any(|d| d.code == "source.load.failed"));
        assert_eq!(go_gin_cache_entries(&cx), vec![key_before]);
        let _ = std::fs::remove_dir_all(cache_dir(&cx));
        assert_eq!(
            cached_conflict,
            src.load(&cx, None).expect("fresh conflicting test pkg")
        );

        // 4. Malformed header in `app_test.go` must invalidate cache and match fresh extraction.
        std::fs::write(
            core.join("pkg/app_test.go"),
            "package pkg func Broken() {}\n",
        )
        .expect("write malformed test header");
        let cached_malformed = src.load(&cx, None).expect("load malformed test header");
        let _ = std::fs::remove_dir_all(cache_dir(&cx));
        assert_eq!(
            cached_malformed,
            src.load(&cx, None).expect("fresh malformed test header")
        );

        // 5. Restore valid `app_test.go`, warm cache, then add a test-only package.
        let _ = std::fs::remove_dir_all(cache_dir(&cx));
        std::fs::write(
            core.join("pkg/app_test.go"),
            "package pkg\n\nimport \"testing\"\n\nfunc TestCore(t *testing.T) {}\n",
        )
        .expect("restore valid app_test.go");
        let _ = src.load(&cx, None).expect("rewarm clean load");
        let entries_before_testonly = go_gin_cache_entries(&cx);
        assert_eq!(entries_before_testonly.len(), 1);
        std::fs::create_dir_all(core.join("testonly")).expect("create testonly dir");
        std::fs::write(
            core.join("testonly/only_test.go"),
            "package testonly\n\nimport \"testing\"\n\nfunc TestOnly(t *testing.T) {}\n",
        )
        .expect("write testonly file");
        let cached_testonly = src.load(&cx, None).expect("load with test-only pkg");
        assert_ne!(go_gin_cache_entries(&cx), entries_before_testonly);
        let _ = std::fs::remove_dir_all(cache_dir(&cx));
        assert_eq!(
            cached_testonly,
            src.load(&cx, None).expect("fresh load with test-only pkg")
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    fn read_single_go_gin_cache_entry(cx: &Cx) -> (PathBuf, GoGinSourceCacheEntry) {
        let entry_path = go_gin_cache_entries(cx)
            .into_iter()
            .next()
            .expect("cache entry written");
        let entry: GoGinSourceCacheEntry =
            serde_json::from_slice(&std::fs::read(&entry_path).expect("read entry"))
                .expect("decode entry");
        (entry_path, entry)
    }

    #[test]
    fn go_gin_differential_local_replacement_closure_hit_and_miss() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let (root, _core, used, unused) = make_go_differential_workspace("replacements-hit-miss");
        let cx = Cx::new(root.clone());
        let src = GoGin::new().inputs(["core"]);

        // 1. Initial load: `example.com/used` is imported, `example.com/unused` is not.
        let initial = src.load(&cx, None).expect("initial load");
        let (entry_path, initial_entry) = read_single_go_gin_cache_entry(&cx);
        assert!(
            initial_entry.resolved_closure,
            "clean load must record a resolved module closure"
        );
        assert_eq!(
            initial_entry
                .used_replacements
                .iter()
                .map(|r| r.module_path.as_str())
                .collect::<Vec<_>>(),
            vec!["example.com/used"],
            "only the imported local replacement must be recorded in used_replacements"
        );

        // 2. Edit the UNIMPORTED local replacement `.go` file: must HIT cache (no new entry,
        // cache bytes untouched).
        let entry_bytes_before = std::fs::read(&entry_path).expect("read entry bytes");
        std::fs::write(
            unused.join("unused.go"),
            "package unused\n\ntype UnusedModel struct {\n\tChanged string `json:\"changed\"`\n}\n",
        )
        .expect("edit unused replacement");
        let after_unused_edit = src.load(&cx, None).expect("load after unused edit");
        assert_eq!(after_unused_edit, initial);
        assert_eq!(
            std::fs::read(&entry_path).expect("read entry bytes after"),
            entry_bytes_before,
            "editing an unimported local replacement must hit the cached entry without rewriting"
        );

        // 3. Edit the IMPORTED local replacement `.go` file: `verify_replacement_digests` must
        // MISS and re-extract, updating the cache with the new digest and graph.
        std::fs::write(
            used.join("used.go"),
            concat!(
                "package used\n\n",
                "type UsedModel struct {\n",
                "\tAlpha string `json:\"alpha\"`\n",
                "\tBeta  int    `json:\"beta\"`\n",
                "}\n",
            ),
        )
        .expect("edit used replacement");
        let after_used_edit = src.load(&cx, None).expect("load after used edit");
        let _ = std::fs::remove_dir_all(cache_dir(&cx));
        let fresh_after_used = src.load(&cx, None).expect("fresh load after used edit");
        assert_eq!(
            after_used_edit, fresh_after_used,
            "editing an imported local replacement must miss cache and match fresh extraction"
        );
        let (_, updated_entry) = read_single_go_gin_cache_entry(&cx);
        assert_ne!(
            updated_entry.used_replacements[0].digest, initial_entry.used_replacements[0].digest,
            "updated entry must record the new replacement digest"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn go_gin_differential_local_replacement_new_import_and_incomplete_load() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let (root, core, _used, unused) = make_go_differential_workspace("replacements-new-import");
        let cx = Cx::new(root.clone());
        let src = GoGin::new().inputs(["core"]);

        // 1. Newly import the previously-unimported replacement in `core/pkg/app.go`: base key
        // misses, new entry records BOTH replacements, and subsequent edits to `unused/` now miss.
        std::fs::write(
            core.join("pkg/app.go"),
            concat!(
                "package pkg\n\n",
                "import (\n",
                "\t\"example.com/unused\"\n",
                "\t\"example.com/used\"\n",
                ")\n\n",
                "type CoreModel struct {\n",
                "\tNested used.UsedModel     `json:\"nested\"`\n",
                "\tAdded  unused.UnusedModel `json:\"added\"`\n",
                "}\n",
            ),
        )
        .expect("add import of unused replacement");
        let _after_new_import = src.load(&cx, None).expect("load after importing unused");
        let (both_entry_path, both_entry) = read_single_go_gin_cache_entry(&cx);
        assert_eq!(
            both_entry
                .used_replacements
                .iter()
                .map(|r| r.module_path.as_str())
                .collect::<Vec<_>>(),
            vec!["example.com/unused", "example.com/used"],
            "newly imported replacement must now be tracked in used_replacements"
        );
        let both_bytes_before = std::fs::read(&both_entry_path).expect("read both bytes");
        std::fs::write(
            unused.join("unused.go"),
            "package unused\n\ntype UnusedModel struct {\n\tChanged string `json:\"changed\"`\n\tExtra bool `json:\"extra\"`\n}\n",
        )
        .expect("edit newly imported replacement");
        let _ = src
            .load(&cx, None)
            .expect("load after editing newly imported");
        assert_ne!(
            std::fs::read(&both_entry_path).expect("read both bytes after"),
            both_bytes_before,
            "editing a newly imported replacement must invalidate and refresh the cache entry"
        );

        // 2. Loads with `source.load.*` failures (compile/type errors or missing dependencies)
        // must decline caching completely so transient or broken states never persist.
        std::fs::write(
            core.join("pkg/app.go"),
            "package pkg\n\ntype Broken struct {\n\tMissing UnknownType\n}\n",
        )
        .expect("introduce compile error");
        let _ = std::fs::remove_dir_all(cache_dir(&cx));
        let broken = src.load(&cx, None).expect("load with type error");
        assert!(
            broken
                .diagnostics
                .iter()
                .any(|d| d.code == "source.load.failed"),
            "expected source.load.failed diagnostic: {:?}",
            broken.diagnostics
        );
        assert!(
            go_gin_cache_entries(&cx).is_empty(),
            "loads with source.load.* diagnostics must decline caching completely"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn go_test_header_fails_closed_on_carriage_return_in_raw_import_literal() {
        assert!(
            go_test_file_header_prefix(b"package p\nimport `em\rbed`\nfunc TestA() {}\n")
                .is_none(),
            "raw backtick import containing \\r must fail closed so `em\\rbed` cannot bypass embed detection"
        );
        assert!(
            go_test_file_header_prefix(b"package p\nimport `C\r`\nfunc TestA() {}\n").is_none(),
            "raw backtick import containing \\r must fail closed so `C\\r` cannot bypass cgo detection"
        );
    }

    #[test]
    fn is_local_module_path_accepts_bare_dot_and_dotdot() {
        assert!(is_local_module_path("."));
        assert!(is_local_module_path(".."));
        assert!(is_local_module_path("./sub"));
        assert!(is_local_module_path("../sub"));
        assert!(is_local_module_path(".\\sub"));
        assert!(is_local_module_path("..\\sub"));
        assert!(is_local_module_path("/abs/sub"));
        assert!(is_local_module_path("\\foo"));
        assert!(is_local_module_path("c:/x"));
        assert!(is_local_module_path("c:x"));
        assert!(is_local_module_path("D:\\repo"));
        assert!(!is_local_module_path("example.org/a"));
        assert!(!is_local_module_path("..foo"));
        assert!(!is_local_module_path(".foo"));
        assert!(!is_local_module_path("1:notdrive"));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn go_gin_cache_bracket_rejects_concurrent_main_or_replacement_mutation() {
        let (root, core, used, _unused) = make_go_differential_workspace("toctou-bracket");
        let cx = Cx::new(root.clone());
        let before = go_gin_scope_surface(&core, &cx).expect("before surface");
        let pat_dirs = super::relative_pattern_dir_presence_digest(&core, &[], &[])
            .expect("empty pattern dirs");
        let pre_reps =
            snapshot_external_replacement_digests(&before, &root).expect("pre replacement digests");
        let loaded_modules = vec![
            "example.com/core".to_string(),
            "example.com/used".to_string(),
        ];
        let sha = |p: &std::path::Path| {
            let bytes = std::fs::read(p).expect("read");
            crate::analyze::helper::ParsedLocalFileDigest {
                path: p.to_string_lossy().into_owned(),
                sha256: super::sha256_hex(&bytes),
            }
        };
        let reported = vec![
            sha(&core.join("go.mod")),
            sha(&core.join("pkg/app.go")),
            sha(&core.join("pkg/app_test.go")),
            sha(&used.join("go.mod")),
            sha(&used.join("used.go")),
        ];
        let loaded_dirs = vec![
            core.join("pkg").to_string_lossy().into_owned(),
            used.to_string_lossy().into_owned(),
        ];
        let root_dirs = vec![core.join("pkg").to_string_lossy().into_owned()];

        // Unchanged inputs succeed.
        assert!(
            verify_go_gin_cache_bracket(
                &core,
                &cx,
                &before,
                &pat_dirs,
                Some(&pre_reps),
                "example.com/core",
                &loaded_modules,
                &loaded_dirs,
                &root_dirs,
                &root_dirs,
                &[],
                &reported,
                &[],
                false,
                Some(before.main_vendor_dir_present),
                &pat_dirs,
                &[],
                &[]
            )
            .is_some(),
            "unchanged pre/post snapshots must pass bracket check"
        );
        // Missing pre-snapshot for used replacement is rejected.
        assert!(
            verify_go_gin_cache_bracket(
                &core,
                &cx,
                &before,
                &pat_dirs,
                None,
                "example.com/core",
                &loaded_modules,
                &loaded_dirs,
                &root_dirs,
                &root_dirs,
                &[],
                &reported,
                &[],
                false,
                Some(before.main_vendor_dir_present),
                &pat_dirs,
                &[],
                &[]
            )
            .is_none(),
            "missing pre-extraction replacement snapshot must refuse caching"
        );

        // Concurrent edit to imported replacement during extraction is rejected.
        std::fs::write(
            used.join("used.go"),
            "package used\n\ntype UsedModel struct {\n\tMutated bool `json:\"mutated\"`\n}\n",
        )
        .expect("mutate used replacement");
        assert!(
            verify_go_gin_cache_bracket(
                &core,
                &cx,
                &before,
                &pat_dirs,
                Some(&pre_reps),
                "example.com/core",
                &loaded_modules,
                &loaded_dirs,
                &root_dirs,
                &root_dirs,
                &[],
                &reported,
                &[],
                false,
                Some(before.main_vendor_dir_present),
                &pat_dirs,
                &[],
                &[]
            )
            .is_none(),
            "concurrent replacement mutation must refuse caching"
        );

        // Concurrent edit to main module during extraction is rejected.
        let before2 = go_gin_scope_surface(&core, &cx).expect("before2 surface");
        let pre_reps2 =
            snapshot_external_replacement_digests(&before2, &root).expect("pre2 digests");
        std::fs::write(
            core.join("pkg/app.go"),
            "package pkg\n\ntype Changed struct{}\n",
        )
        .expect("mutate main module");
        assert!(
            verify_go_gin_cache_bracket(
                &core,
                &cx,
                &before2,
                &pat_dirs,
                Some(&pre_reps2),
                "example.com/core",
                &loaded_modules,
                &loaded_dirs,
                &root_dirs,
                &root_dirs,
                &[],
                &reported,
                &[],
                false,
                Some(before2.main_vendor_dir_present),
                &pat_dirs,
                &[],
                &[]
            )
            .is_none(),
            "concurrent main-module mutation must refuse caching"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn go_gin_differential_overlapping_module_prefix_invalidates_on_ambiguity() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-overlap-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let core = root.join("core");
        let mod_a = root.join("mod-a");
        let mod_b = root.join("mod-b");
        std::fs::create_dir_all(core.join("pkg")).expect("mkdir core/pkg");
        std::fs::create_dir_all(&mod_a).expect("mkdir mod-a");
        std::fs::create_dir_all(&mod_b).expect("mkdir mod-b");

        std::fs::write(mod_a.join("go.mod"), "module example.org/a\n\ngo 1.22\n")
            .expect("write mod-a go.mod");
        std::fs::write(
            mod_a.join("a.go"),
            "package a\n\ntype A struct{ ID string `json:\"id\"` }\n",
        )
        .expect("write a.go");

        std::fs::write(mod_b.join("go.mod"), "module example.org/a/b\n\ngo 1.22\n")
            .expect("write mod-b go.mod");
        std::fs::write(
            mod_b.join("b.go"),
            "package b\n\ntype B struct{ Name string `json:\"name\"` }\n",
        )
        .expect("write b.go");

        std::fs::write(
            core.join("go.mod"),
            concat!(
                "module example.org/core\n\ngo 1.22\n\n",
                "require (\n",
                "\texample.org/a v0.0.0\n",
                "\texample.org/a/b v0.0.0\n",
                ")\n\n",
                "replace (\n",
                "\texample.org/a => ../mod-a\n",
                "\texample.org/a/b => ../mod-b\n",
                ")\n",
            ),
        )
        .expect("write core go.mod");
        std::fs::write(
            core.join("pkg/app.go"),
            concat!(
                "package pkg\n\n",
                "import \"example.org/a/b\"\n\n",
                "type AppModel struct {\n",
                "\tItem b.B `json:\"item\"`\n",
                "}\n",
            ),
        )
        .expect("write core app.go");

        let cx = Cx::new(root.clone());
        let src = GoGin::new().inputs(["core"]);
        let _initial = src.load(&cx, None).expect("initial load");
        let (_, initial_entry) = read_single_go_gin_cache_entry(&cx);
        let tracked: Vec<&str> = initial_entry
            .used_replacements
            .iter()
            .map(|r| r.module_path.as_str())
            .collect();
        assert!(
            tracked.contains(&"example.org/a") && tracked.contains(&"example.org/a/b"),
            "overlapping parent module prefix example.org/a must be tracked alongside example.org/a/b, got {tracked:?}"
        );

        // Adding `b/conflict.go` under `mod-a` makes `import "example.org/a/b"` ambiguous in Go!
        std::fs::create_dir_all(mod_a.join("b")).expect("mkdir mod-a/b");
        std::fs::write(
            mod_a.join("b/conflict.go"),
            "package b\n\ntype Conflict struct{}\n",
        )
        .expect("write conflicting package");

        let cached_after = src.load(&cx, None).expect("load after ambiguous pkg added");
        let _ = std::fs::remove_dir_all(cache_dir(&cx));
        let fresh_after = src.load(&cx, None).expect("fresh load after ambiguous pkg");
        assert_eq!(
            cached_after, fresh_after,
            "overlapping-prefix replacement edit must invalidate cache and match fresh extraction"
        );
        assert!(
            !fresh_after.diagnostics.is_empty(),
            "adding ambiguous package under parent module must surface a Go load diagnostic"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn go_gin_differential_bare_dotdot_replacement_invalidates() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-dotdot-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let core = root.join("core");
        std::fs::create_dir_all(core.join("pkg")).expect("mkdir core/pkg");

        // Parent directory (`..` from `core`) is itself a Go module.
        std::fs::write(
            root.join("go.mod"),
            "module example.org/parent\n\ngo 1.22\n",
        )
        .expect("write parent go.mod");
        std::fs::write(
            root.join("parent.go"),
            "package parent\n\ntype ParentModel struct{ Alpha string `json:\"alpha\"` }\n",
        )
        .expect("write parent.go");

        std::fs::write(
            core.join("go.mod"),
            concat!(
                "module example.org/core\n\ngo 1.22\n\n",
                "require example.org/parent v0.0.0\n\n",
                "replace example.org/parent => ..\n",
            ),
        )
        .expect("write core go.mod");
        std::fs::write(
            core.join("pkg/app.go"),
            concat!(
                "package pkg\n\n",
                "import \"example.org/parent\"\n\n",
                "type CoreModel struct{ parent.ParentModel }\n",
            ),
        )
        .expect("write app.go");

        let cx = Cx::new(root.clone());
        let src = GoGin::new().inputs(["core"]);
        let initial = src.load(&cx, None).expect("initial load");
        let (entry_path, entry) = read_single_go_gin_cache_entry(&cx);
        assert!(
            entry
                .used_replacements
                .iter()
                .any(|r| r.module_path == "example.org/parent"),
            "bare `..` replacement must be recognized as local and tracked"
        );
        let before_bytes = std::fs::read(&entry_path).expect("read entry bytes");

        std::fs::write(
            root.join("parent.go"),
            concat!(
                "package parent\n\n",
                "type ParentModel struct{\n",
                "\tAlpha string `json:\"alpha\"`\n",
                "\tBeta  int    `json:\"beta\"`\n",
                "}\n",
            ),
        )
        .expect("edit parent.go");
        let cached_after = src.load(&cx, None).expect("load after parent edit");
        assert_ne!(
            std::fs::read(&entry_path).expect("read updated entry"),
            before_bytes,
            "editing bare `..` replacement must rewrite the cache entry"
        );
        let _ = std::fs::remove_dir_all(cache_dir(&cx));
        let fresh_after = src.load(&cx, None).expect("fresh load after parent edit");
        assert_ne!(cached_after, initial);
        assert_eq!(cached_after, fresh_after);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    #[allow(clippy::too_many_lines)]
    fn go_gin_differential_symlinked_and_skipped_scope_replacements_invalidate() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!(
            "gnr8-go-symrep-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let core = root.join("core");
        let target1 = root.join("target1");
        let target2 = root.join("target2");
        let skipped = core.join(".gnr8").join("nm");
        std::fs::create_dir_all(core.join("pkg")).expect("mkdir core/pkg");
        std::fs::create_dir_all(&target1).expect("mkdir target1");
        std::fs::create_dir_all(&target2).expect("mkdir target2");
        std::fs::create_dir_all(&skipped).expect("mkdir .gnr8/nm");

        let linked_mod = "module example.org/linked\n\ngo 1.22\n";
        std::fs::write(target1.join("go.mod"), linked_mod).expect("write t1 go.mod");
        std::fs::write(
            target1.join("linked.go"),
            "package linked\n\ntype Linked struct{ V1 string `json:\"v1\"` }\n",
        )
        .expect("write t1 linked.go");
        std::fs::write(target2.join("go.mod"), linked_mod).expect("write t2 go.mod");
        std::fs::write(
            target2.join("linked.go"),
            "package linked\n\ntype Linked struct{ V2 string `json:\"v2\"` }\n",
        )
        .expect("write t2 linked.go");

        std::fs::write(skipped.join("go.mod"), "module example.org/nm\n\ngo 1.22\n")
            .expect("write nm go.mod");
        std::fs::write(
            skipped.join("nm.go"),
            "package nm\n\ntype Nm struct{ One string `json:\"one\"` }\n",
        )
        .expect("write nm.go");

        symlink(&target1, root.join("link")).expect("create external symlink");
        std::fs::write(
            core.join("go.mod"),
            concat!(
                "module example.org/core\n\ngo 1.22\n\n",
                "require (\n",
                "\texample.org/linked v0.0.0\n",
                "\texample.org/nm v0.0.0\n",
                ")\n\n",
                "replace (\n",
                "\texample.org/linked => ../link\n",
                "\texample.org/nm => ./.gnr8/nm\n",
                ")\n",
            ),
        )
        .expect("write core go.mod");
        std::fs::write(
            core.join("pkg/app.go"),
            concat!(
                "package pkg\n\n",
                "import (\n",
                "\t\"example.org/linked\"\n",
                "\t\"example.org/nm\"\n",
                ")\n\n",
                "type App struct {\n",
                "\tlinked.Linked\n",
                "\tnm.Nm\n",
                "}\n",
            ),
        )
        .expect("write app.go");

        let cx = Cx::new(root.clone());
        let src = GoGin::new().inputs(["core"]);
        let initial = src.load(&cx, None).expect("initial load");
        let surface1 = go_gin_scope_surface(&core, &cx).expect("surface1");
        assert_eq!(
            surface1.external_replacements.len(),
            2,
            "both symlinked and skipped-dir replacements must be tracked externally"
        );
        assert!(
            surface1
                .external_replacements
                .iter()
                .all(|ext| ext.must_hash_conservatively),
            "symlinked and skipped-dir replacements must be hashed conservatively"
        );

        // 1. Edit file inside `core/.gnr8/nm`: must invalidate and match fresh load.
        std::fs::write(
            skipped.join("nm.go"),
            "package nm\n\ntype Nm struct{ One string `json:\"one\"`; Two int `json:\"two\"` }\n",
        )
        .expect("edit nm.go");
        let after_nm = src.load(&cx, None).expect("load after nm edit");
        assert_ne!(after_nm, initial);
        let _ = std::fs::remove_dir_all(cache_dir(&cx));
        let fresh_nm = src.load(&cx, None).expect("fresh load after nm edit");
        assert_eq!(after_nm, fresh_nm);

        // 2. Retarget `../link` from `target1` to `target2` (same `go.mod` bytes!):
        // `replacement_manifests_digest` must change and load must match fresh extraction.
        std::fs::remove_file(root.join("link")).expect("remove old symlink");
        symlink(&target2, root.join("link")).expect("retarget symlink");
        let surface2 = go_gin_scope_surface(&core, &cx).expect("surface2");
        assert_ne!(
            surface1.replacement_manifests_digest, surface2.replacement_manifests_digest,
            "retargeting a symlinked replacement must change replacement_manifests_digest"
        );
        let after_retarget = src.load(&cx, None).expect("load after retarget");
        let _ = std::fs::remove_dir_all(cache_dir(&cx));
        let fresh_retarget = src.load(&cx, None).expect("fresh load after retarget");
        assert_eq!(after_retarget, fresh_retarget);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn go_gin_wildcard_prefix_matches_initially_empty_replacement() {
        assert!(super::pattern_may_match_module(
            "example.org/a...",
            "example.org/abc"
        ));
        assert!(super::pattern_may_match_module(
            "example.org/a...",
            "example.org"
        ));
        assert!(!super::pattern_may_match_module(
            "example.org/ab...",
            "example.org/a"
        ));
        assert!(!super::pattern_may_match_module(
            "example.org/a/...",
            "example.org/abc"
        ));

        let root = std::env::temp_dir().join(format!(
            "gnr8-go-wildcard-rep-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let core = root.join("core");
        let rep = root.join("abc");
        std::fs::create_dir_all(core.join("pkg")).expect("mkdir core/pkg");
        std::fs::create_dir_all(&rep).expect("mkdir abc");
        std::fs::write(rep.join("go.mod"), "module example.org/abc\n\ngo 1.22\n")
            .expect("write rep go.mod");
        std::fs::write(
            core.join("go.mod"),
            concat!(
                "module example.org/core\n\ngo 1.22\n\n",
                "require example.org/abc v0.0.0\n\n",
                "replace example.org/abc => ../abc\n",
            ),
        )
        .expect("write core go.mod");
        std::fs::write(
            core.join("pkg/core.go"),
            "package pkg\n\ntype Core struct{ ID string `json:\"id\"` }\n",
        )
        .expect("write core.go");

        let cx = Cx::new(root.clone());
        let src = GoGin::new()
            .inputs(["core"])
            .packages(["./pkg", "example.org/a..."]);
        let before = src.load(&cx, None).expect("initial load with empty abc");

        // Now add a Go file with a load error inside the initially empty `example.org/abc`
        // replacement; `example.org/a...` matches `example.org/abc` and must invalidate the cache
        // and surface the new package's load diagnostic.
        std::fs::write(
            rep.join("added.go"),
            "package abc\n\nvar _ = undefinedWildcardSymbol\n",
        )
        .expect("write added.go");
        let after = src
            .load(&cx, None)
            .expect("cached load must invalidate for example.org/a... -> example.org/abc");
        let _ = std::fs::remove_dir_all(cache_dir(&cx));
        let fresh = src.load(&cx, None).expect("fresh load");
        assert_eq!(after, fresh);
        assert_ne!(
            before, after,
            "mid-component wildcard example.org/a... must observe changes in example.org/abc"
        );
        assert!(
            after
                .diagnostics
                .iter()
                .any(|d| d.message.contains("undefinedWildcardSymbol")),
            "expected diagnostic from example.org/abc via example.org/a..., got: {:?}",
            after.diagnostics
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_explicitly_imported_symlinked_child_package_inside_replacement_invalidates() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!(
            "gnr8-go-symchild-rep-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let core = root.join("core");
        let rep = root.join("rep");
        let outside = root.join("outside_pkg");
        std::fs::create_dir_all(core.join("pkg")).expect("mkdir core/pkg");
        std::fs::create_dir_all(&rep).expect("mkdir rep");
        std::fs::create_dir_all(&outside).expect("mkdir outside_pkg");

        std::fs::write(rep.join("go.mod"), "module example.org/rep\n\ngo 1.22\n")
            .expect("write rep go.mod");
        std::fs::write(
            outside.join("child.go"),
            "package linkedpkg\n\ntype Child struct{ V1 string `json:\"v1\"` }\n",
        )
        .expect("write child.go v1");
        symlink(&outside, rep.join("linkedpkg")).expect("symlink rep/linkedpkg -> outside_pkg");

        std::fs::write(
            core.join("go.mod"),
            concat!(
                "module example.org/core\n\ngo 1.22\n\n",
                "require example.org/rep v0.0.0\n\n",
                "replace example.org/rep => ../rep\n",
            ),
        )
        .expect("write core go.mod");
        std::fs::write(
            core.join("pkg/app.go"),
            concat!(
                "package pkg\n\n",
                "import \"example.org/rep/linkedpkg\"\n\n",
                "type App struct {\n",
                "\tlinkedpkg.Child\n",
                "}\n",
            ),
        )
        .expect("write app.go");

        let cx = Cx::new(root.clone());
        let src = GoGin::new().inputs(["core"]);
        let before = src.load(&cx, None).expect("initial load");
        assert!(
            !cache_dir(&cx).exists()
                || std::fs::read_dir(cache_dir(&cx))
                    .expect("read cache dir")
                    .next()
                    .is_none(),
            "explicitly imported external symlinked child dir inside a replacement must decline caching"
        );

        // Edit the target of the explicitly imported symlinked child package.
        std::fs::write(
            outside.join("child.go"),
            "package linkedpkg\n\ntype Child struct{ V1 string `json:\"v1\"`; V2 int `json:\"v2\"` }\n",
        )
        .expect("edit child.go v2");
        let after = src
            .load(&cx, None)
            .expect("load after symlinked child edit");
        assert_ne!(
            before, after,
            "editing an explicitly imported symlinked child package inside a replacement must not serve stale cache"
        );
        let _ = std::fs::remove_dir_all(cache_dir(&cx));
        let fresh = src.load(&cx, None).expect("fresh load");
        assert_eq!(after, fresh);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_explicitly_imported_package_under_node_modules_declines_caching() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!(
            "gnr8-go-nm-import-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let core = root.join("core");
        let rep = root.join("rep");
        let outside = root.join("outside_nm_pkg");
        std::fs::create_dir_all(core.join("pkg")).expect("mkdir core/pkg");
        std::fs::create_dir_all(rep.join("node_modules")).expect("mkdir rep/node_modules");
        std::fs::create_dir_all(&outside).expect("mkdir outside");

        std::fs::write(rep.join("go.mod"), "module example.org/rep\n\ngo 1.22\n")
            .expect("write rep go.mod");
        std::fs::write(
            outside.join("nm.go"),
            "package linkedpkg\n\ntype NmChild struct{ V1 string `json:\"v1\"` }\n",
        )
        .expect("write nm.go v1");
        symlink(&outside, rep.join("node_modules/linkedpkg"))
            .expect("symlink rep/node_modules/linkedpkg -> outside");

        std::fs::write(
            core.join("go.mod"),
            concat!(
                "module example.org/core\n\ngo 1.22\n\n",
                "require example.org/rep v0.0.0\n\n",
                "replace example.org/rep => ../rep\n",
            ),
        )
        .expect("write core go.mod");
        std::fs::write(
            core.join("pkg/app.go"),
            concat!(
                "package pkg\n\n",
                "import \"example.org/rep/node_modules/linkedpkg\"\n\n",
                "type App struct {\n",
                "\tlinkedpkg.NmChild\n",
                "}\n",
            ),
        )
        .expect("write app.go");

        let cx = Cx::new(root.clone());
        let src = GoGin::new().inputs(["core"]);
        let before = src.load(&cx, None).expect("initial load");
        // Cache must NOT have been written because `rep/node_modules/linkedpkg` was skipped by the walker.
        assert!(
            !cache_dir(&cx).exists()
                || std::fs::read_dir(cache_dir(&cx))
                    .expect("read cache dir")
                    .next()
                    .is_none(),
            "explicitly imported package under node_modules must decline Go source caching"
        );

        std::fs::write(
            outside.join("nm.go"),
            "package linkedpkg\n\ntype NmChild struct{ V1 string `json:\"v1\"`; V2 int `json:\"v2\"` }\n",
        )
        .expect("edit nm.go v2");
        let after = src
            .load(&cx, None)
            .expect("load after editing node_modules symlinked package");
        assert_ne!(
            before, after,
            "editing an explicitly imported package under node_modules must not serve stale cache"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_in_scope_symlink_retargeting_invalidates_even_with_identical_contents() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!(
            "gnr8-go-inscope-sym-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let core = root.join("core");
        std::fs::create_dir_all(core.join("a")).expect("mkdir a");
        std::fs::create_dir_all(core.join("b")).expect("mkdir b");
        std::fs::write(core.join("go.mod"), "module example.org/core\n\ngo 1.22\n")
            .expect("write go.mod");
        let identical = "package sub\n\ntype Same struct{ X string `json:\"x\"` }\n";
        std::fs::write(core.join("a/sub.go"), identical).expect("write a/sub.go");
        std::fs::write(core.join("b/sub.go"), identical).expect("write b/sub.go");
        symlink(core.join("a"), core.join("dir_link")).expect("symlink dir_link -> a");

        let d1 = super::hash_go_scope_dir(&core, &root).expect("digest pointing at a");
        std::fs::remove_file(core.join("dir_link")).expect("remove dir_link");
        symlink(core.join("b"), core.join("dir_link")).expect("symlink dir_link -> b");
        let d2 = super::hash_go_scope_dir(&core, &root).expect("digest pointing at b");
        assert_ne!(
            d1, d2,
            "retargeting an in-scope symlinked directory must invalidate even when targets have identical file contents"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn go_gin_default_pattern_invalidates_when_go_package_added_under_node_modules() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-nm-add-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let core = root.join("core");
        std::fs::create_dir_all(core.join("pkg")).expect("mkdir core/pkg");
        std::fs::write(core.join("go.mod"), "module example.org/core\n\ngo 1.22\n")
            .expect("write go.mod");
        std::fs::write(
            core.join("pkg/app.go"),
            "package pkg\n\ntype App struct{ ID string `json:\"id\"` }\n",
        )
        .expect("write app.go");

        let cx = Cx::new(root.clone());
        let src = GoGin::new().inputs(["core"]);
        let before = src.load(&cx, None).expect("initial load");
        assert!(
            !before.schemas.iter().any(|s| s.name == "NodeModulesDTO"),
            "initial graph should not contain NodeModulesDTO"
        );
        assert!(
            cache_dir(&cx).exists()
                && std::fs::read_dir(cache_dir(&cx))
                    .expect("read cache dir")
                    .next()
                    .is_some(),
            "clean default extraction must populate Go source cache"
        );

        // Go's `./...` walks `node_modules` (only `.`/`_`/`testdata`/`vendor` are ignored by Go).
        // Adding a Go package under `node_modules/newpkg/dto.go` must invalidate the cache and
        // extract the new schema rather than returning a stale cache hit.
        let nm_pkg = core.join("node_modules/newpkg");
        std::fs::create_dir_all(&nm_pkg).expect("mkdir node_modules/newpkg");
        std::fs::write(
            nm_pkg.join("dto.go"),
            "package newpkg\n\ntype NodeModulesDTO struct{ Name string `json:\"name\"` }\n",
        )
        .expect("write node_modules/newpkg/dto.go");

        let after = src
            .load(&cx, None)
            .expect("load after adding node_modules/newpkg/dto.go");
        assert!(
            after.schemas.iter().any(|s| s.name == "NodeModulesDTO"),
            "adding a Go package under node_modules must invalidate cache and extract NodeModulesDTO"
        );

        let _ = std::fs::remove_dir_all(cache_dir(&cx));
        let fresh = src.load(&cx, None).expect("fresh load");
        assert_eq!(after, fresh);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_unimported_external_symlink_under_node_modules_caches_cleanly_and_invalidates_on_change(
    ) {
        use std::os::unix::fs::symlink;

        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-nm-unimported-sym-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let core = root.join("core");
        let rep = root.join("rep");
        let pnpm_store_a = root.join("pnpm_store_a");
        let pnpm_store_b = root.join("pnpm_store_b");
        std::fs::create_dir_all(core.join("pkg")).expect("mkdir core/pkg");
        std::fs::create_dir_all(core.join("eval/node_modules"))
            .expect("mkdir core/eval/node_modules");
        std::fs::create_dir_all(rep.join("node_modules")).expect("mkdir rep/node_modules");
        std::fs::create_dir_all(&pnpm_store_a).expect("mkdir pnpm_store_a");
        std::fs::create_dir_all(&pnpm_store_b).expect("mkdir pnpm_store_b");

        std::fs::write(pnpm_store_a.join("index.js"), "export const v = 1;\n")
            .expect("write pnpm_store_a");
        std::fs::write(pnpm_store_b.join("index.js"), "export const v = 2;\n")
            .expect("write pnpm_store_b");
        std::fs::write(rep.join("go.mod"), "module example.org/rep\n\ngo 1.22\n")
            .expect("write rep go.mod");
        std::fs::write(
            rep.join("rep.go"),
            "package rep\n\ntype RepDTO struct{ ID string `json:\"id\"` }\n",
        )
        .expect("write rep.go");
        symlink(&pnpm_store_a, rep.join("node_modules/playwright"))
            .expect("symlink rep/node_modules/playwright");
        symlink(&pnpm_store_a, core.join("eval/node_modules/playwright"))
            .expect("symlink core/eval/node_modules/playwright");

        std::fs::write(
            core.join("go.mod"),
            concat!(
                "module example.org/core\n\ngo 1.22\n\n",
                "require example.org/rep v0.0.0\n\n",
                "replace example.org/rep => ../rep\n",
            ),
        )
        .expect("write core go.mod");
        std::fs::write(
            core.join("pkg/app.go"),
            concat!(
                "package pkg\n\n",
                "import \"example.org/rep\"\n\n",
                "type App struct {\n",
                "\trep.RepDTO\n",
                "}\n",
            ),
        )
        .expect("write app.go");

        let cx = Cx::new(root.clone());
        let src = GoGin::new().inputs(["core"]);
        let first = src.load(&cx, None).expect("initial load");
        assert!(
            cache_dir(&cx).exists()
                && std::fs::read_dir(cache_dir(&cx))
                    .expect("read cache dir")
                    .next()
                    .is_some(),
            "unimported external directory symlinks (e.g. pnpm node_modules) must still cache cleanly"
        );

        let before_digest = super::hash_go_scope_dir(&core, &root).expect("core digest before");
        // Retargeting the symlink must invalidate the digest.
        std::fs::remove_file(core.join("eval/node_modules/playwright"))
            .expect("remove old symlink");
        symlink(&pnpm_store_b, core.join("eval/node_modules/playwright"))
            .expect("retarget symlink");
        let after_retarget = super::hash_go_scope_dir(&core, &root).expect("core digest retarget");
        assert_ne!(
            before_digest, after_retarget,
            "retargeting an unwalked external symlink must invalidate the walk digest"
        );

        // Replacing the symlink with a real Go package directory must invalidate and extract it.
        std::fs::remove_file(core.join("eval/node_modules/playwright"))
            .expect("remove symlink before real dir");
        std::fs::create_dir_all(core.join("eval/node_modules/playwright"))
            .expect("mkdir real playwright dir");
        std::fs::write(
            core.join("eval/node_modules/playwright/dto.go"),
            "package playwright\n\ntype ReplacedLinkDTO struct{ Name string `json:\"name\"` }\n",
        )
        .expect("write dto.go");
        let second = src
            .load(&cx, None)
            .expect("load after replacing symlink with real Go package");
        assert_ne!(first, second);
        assert!(
            second.schemas.iter().any(|s| s.name == "ReplacedLinkDTO"),
            "replacing an unwalked symlink with a real Go package must invalidate cache and extract it"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_relative_pattern_traversing_empty_external_symlink_declines_caching() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!(
            "gnr8-go-emptylink-pat-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let core = root.join("core");
        let outside_empty = root.join("outside_empty");
        std::fs::create_dir_all(core.join("pkg")).expect("mkdir core/pkg");
        std::fs::create_dir_all(&outside_empty).expect("mkdir outside_empty");
        std::fs::write(core.join("go.mod"), "module example.org/core\n\ngo 1.22\n")
            .expect("write go.mod");
        std::fs::write(
            core.join("pkg/app.go"),
            "package pkg\n\ntype App struct{ ID string `json:\"id\"` }\n",
        )
        .expect("write app.go");
        symlink(&outside_empty, core.join("emptylink")).expect("symlink core/emptylink");

        let cx = Cx::new(root.clone());
        let src = GoGin::new()
            .inputs(["core"])
            .packages(["./pkg", "./emptylink/..."]);
        let before = src.load(&cx, None).expect("initial load");
        assert!(
            !cache_dir(&cx).exists()
                || std::fs::read_dir(cache_dir(&cx))
                    .expect("read cache dir")
                    .next()
                    .is_none(),
            "a configured relative pattern traversing an empty external symlink must decline caching"
        );

        // Adding a Go file under the external symlink target must be picked up immediately.
        std::fs::write(
            outside_empty.join("later.go"),
            "package emptylink\n\ntype LaterDTO struct{ Flag bool `json:\"flag\"` }\n",
        )
        .expect("write later.go");
        let after = src
            .load(&cx, None)
            .expect("load after populating empty external symlink target");
        assert_ne!(before, after);
        assert!(
            after.schemas.iter().any(|s| s.name == "LaterDTO"),
            "populating an empty external symlink matched by ./emptylink/... must extract LaterDTO"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_subdir_input_relative_pattern_traversing_empty_external_symlink_declines_caching() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!(
            "gnr8-go-sub-emptylink-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let core = root.join("core");
        let sub = core.join("sub");
        let outside_empty = root.join("outside_empty");
        std::fs::create_dir_all(sub.join("pkg")).expect("mkdir core/sub/pkg");
        std::fs::create_dir_all(&outside_empty).expect("mkdir outside_empty");
        std::fs::write(core.join("go.mod"), "module example.org/core\n\ngo 1.22\n")
            .expect("write go.mod");
        std::fs::write(
            sub.join("pkg/app.go"),
            "package pkg\n\ntype SubApp struct{ ID string `json:\"id\"` }\n",
        )
        .expect("write app.go");
        // External symlink sits under `core/sub/foo`, NOT `core/foo`: Go resolves `./foo/...`
        // relative to `inputs(["core/sub"])`, not the module root `core`.
        symlink(&outside_empty, sub.join("foo")).expect("symlink core/sub/foo");

        let cx = Cx::new(root.clone());
        let src = GoGin::new()
            .inputs(["core/sub"])
            .packages(["./pkg", "./foo/..."]);
        let before = src.load(&cx, None).expect("initial load");
        assert!(
            !cache_dir(&cx).exists()
                || std::fs::read_dir(cache_dir(&cx))
                    .expect("read cache dir")
                    .next()
                    .is_none(),
            "relative pattern ./foo/... under inputs([\"core/sub\"]) traversing empty external symlink core/sub/foo must decline caching"
        );

        std::fs::write(
            outside_empty.join("later.go"),
            "package foo\n\ntype SubLaterDTO struct{ Flag bool `json:\"flag\"` }\n",
        )
        .expect("write later.go");
        let after = src
            .load(&cx, None)
            .expect("load after populating core/sub/foo target");
        assert_ne!(before, after);
        assert!(
            after.schemas.iter().any(|s| s.name == "SubLaterDTO"),
            "populating core/sub/foo target must extract SubLaterDTO without stale cache"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_overlapping_module_empty_external_symlink_shadowing_loaded_import_declines_caching() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!(
            "gnr8-go-overlap-symshadow-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let core = root.join("core");
        let mod_a = root.join("mod-a");
        let mod_a_b = root.join("mod-a-b");
        let outside_b = root.join("outside_b");
        std::fs::create_dir_all(core.join("pkg")).expect("mkdir core/pkg");
        std::fs::create_dir_all(&mod_a).expect("mkdir mod-a");
        std::fs::create_dir_all(&mod_a_b).expect("mkdir mod-a-b");
        std::fs::create_dir_all(&outside_b).expect("mkdir outside_b");

        std::fs::write(mod_a.join("go.mod"), "module example.org/a\n\ngo 1.22\n")
            .expect("write mod-a go.mod");
        std::fs::write(mod_a.join("a.go"), "package a\n\ntype OnlyA struct{}\n")
            .expect("write mod-a/a.go");
        // Initially empty external symlink `mod-a/b` corresponds to Go import path `example.org/a/b`,
        // competing with loaded overlapping replacement `example.org/a/b` (`mod-a-b`).
        symlink(&outside_b, mod_a.join("b")).expect("symlink mod-a/b -> outside_b");

        std::fs::write(
            mod_a_b.join("go.mod"),
            "module example.org/a/b\n\ngo 1.22\n",
        )
        .expect("write mod-a-b go.mod");
        std::fs::write(
            mod_a_b.join("b.go"),
            "package b\n\ntype FromB struct{ Name string `json:\"name\"` }\n",
        )
        .expect("write mod-a-b/b.go");

        std::fs::write(
            core.join("go.mod"),
            concat!(
                "module example.org/core\n\ngo 1.22\n\n",
                "require (\n",
                "\texample.org/a v0.0.0\n",
                "\texample.org/a/b v0.0.0\n",
                ")\n\n",
                "replace example.org/a => ../mod-a\n",
                "replace example.org/a/b => ../mod-a-b\n",
            ),
        )
        .expect("write core go.mod");
        std::fs::write(
            core.join("pkg/app.go"),
            concat!(
                "package pkg\n\n",
                "import \"example.org/a/b\"\n\n",
                "type App struct {\n",
                "\tb.FromB\n",
                "}\n",
            ),
        )
        .expect("write core/pkg/app.go");

        let cx = Cx::new(root.clone());
        let src = GoGin::new().inputs(["core"]);
        let before = src.load(&cx, None).expect("initial load");
        assert!(
            before.diagnostics.is_empty(),
            "initial load should succeed cleanly before conflict.go exists: {:?}",
            before.diagnostics
        );
        assert!(
            !cache_dir(&cx).exists()
                || std::fs::read_dir(cache_dir(&cx))
                    .expect("read cache dir")
                    .next()
                    .is_none(),
            "unwalked external symlink mod-a/b whose import path shadows loaded example.org/a/b must decline caching"
        );

        // Adding conflict.go inside mod-a/b's target creates an ambiguous import error in Go.
        std::fs::write(
            outside_b.join("conflict.go"),
            "package b\n\ntype Conflict struct{}\n",
        )
        .expect("write outside_b/conflict.go");
        let after = src
            .load(&cx, None)
            .expect("load after adding conflict.go under mod-a/b");
        assert!(
            !after.diagnostics.is_empty(),
            "adding conflict.go under shadowed external symlink mod-a/b must surface Go's ambiguous-import diagnostic instead of returning stale cached success"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_in_scope_local_replacement_empty_external_symlink_shadowing_loaded_import_declines_caching(
    ) {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!(
            "gnr8-go-inscope-rep-symshadow-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let core = root.join("core");
        // Replacement `example.org/a` lives INSIDE `core/` (`./mod-a`), so it is covered by the
        // main scope walk rather than `external_replacements`.
        let mod_a = core.join("mod-a");
        let mod_a_b = root.join("mod-a-b");
        let outside_b = root.join("outside_b");
        std::fs::create_dir_all(core.join("pkg")).expect("mkdir core/pkg");
        std::fs::create_dir_all(&mod_a).expect("mkdir core/mod-a");
        std::fs::create_dir_all(&mod_a_b).expect("mkdir mod-a-b");
        std::fs::create_dir_all(&outside_b).expect("mkdir outside_b");

        std::fs::write(mod_a.join("go.mod"), "module example.org/a\n\ngo 1.22\n")
            .expect("write core/mod-a/go.mod");
        std::fs::write(mod_a.join("a.go"), "package a\n\ntype OnlyA struct{}\n")
            .expect("write core/mod-a/a.go");
        // Initially empty external symlink `core/mod-a/b` corresponds to Go import path
        // `example.org/a/b` under the enclosing in-scope replacement `./mod-a`.
        symlink(&outside_b, mod_a.join("b")).expect("symlink core/mod-a/b -> outside_b");

        std::fs::write(
            mod_a_b.join("go.mod"),
            "module example.org/a/b\n\ngo 1.22\n",
        )
        .expect("write mod-a-b go.mod");
        std::fs::write(
            mod_a_b.join("b.go"),
            "package b\n\ntype FromB struct{ Name string `json:\"name\"` }\n",
        )
        .expect("write mod-a-b/b.go");

        std::fs::write(
            core.join("go.mod"),
            concat!(
                "module example.org/core\n\ngo 1.22\n\n",
                "require (\n",
                "\texample.org/a v0.0.0\n",
                "\texample.org/a/b v0.0.0\n",
                ")\n\n",
                "replace example.org/a => ./mod-a\n",
                "replace example.org/a/b => ../mod-a-b\n",
            ),
        )
        .expect("write core go.mod");
        std::fs::write(
            core.join("pkg/app.go"),
            concat!(
                "package pkg\n\n",
                "import \"example.org/a/b\"\n\n",
                "type App struct {\n",
                "\tb.FromB\n",
                "}\n",
            ),
        )
        .expect("write core/pkg/app.go");

        let cx = Cx::new(root.clone());
        let src = GoGin::new().inputs(["core"]);
        let before = src.load(&cx, None).expect("initial load");
        assert!(
            before.diagnostics.is_empty(),
            "initial load should succeed cleanly before conflict.go exists: {:?}",
            before.diagnostics
        );
        assert!(
            !cache_dir(&cx).exists()
                || std::fs::read_dir(cache_dir(&cx))
                    .expect("read cache dir")
                    .next()
                    .is_none(),
            "unwalked external symlink core/mod-a/b inside an in-scope replacement must decline caching when example.org/a/b is loaded"
        );

        std::fs::write(
            outside_b.join("conflict.go"),
            "package b\n\ntype Conflict struct{}\n",
        )
        .expect("write outside_b/conflict.go");
        let after = src
            .load(&cx, None)
            .expect("load after adding conflict.go under core/mod-a/b");
        assert!(
            !after.diagnostics.is_empty(),
            "adding conflict.go under in-scope replacement's external symlink core/mod-a/b must surface Go's ambiguous-import diagnostic instead of returning stale cached success"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn go_gin_parent_escaping_package_pattern_into_unused_replacement_invalidates() {
        assert!(super::pattern_may_match_module(
            "../shared/newpkg/...",
            "example.org/shared"
        ));
        assert!(super::pattern_may_match_module(
            "./../shared/newpkg/...",
            "example.org/shared"
        ));
        assert!(super::pattern_may_match_module(
            "/abs/shared/newpkg/...",
            "example.org/shared"
        ));
        assert!(super::pattern_may_match_module(
            "C:/shared/newpkg/...",
            "example.org/shared"
        ));
        assert!(!super::pattern_may_match_module(
            "./internal/http/...",
            "example.org/shared"
        ));

        let root = std::env::temp_dir().join(format!(
            "gnr8-go-parent-pat-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let svc = root.join("svc");
        let shared = root.join("shared");
        std::fs::create_dir_all(svc.join("internal/http")).expect("mkdir svc/internal/http");
        std::fs::create_dir_all(&shared).expect("mkdir shared");
        std::fs::write(
            shared.join("go.mod"),
            "module example.org/shared\n\ngo 1.22\n",
        )
        .expect("write shared/go.mod");
        std::fs::write(
            shared.join("base.go"),
            "package shared\n\ntype Base struct{}\n",
        )
        .expect("write shared/base.go");
        std::fs::write(
            svc.join("go.mod"),
            concat!(
                "module example.org/svc\n\ngo 1.22\n\n",
                "require example.org/shared v0.0.0\n\n",
                "replace example.org/shared => ../shared\n",
            ),
        )
        .expect("write svc/go.mod");
        std::fs::write(
            svc.join("internal/http/app.go"),
            "package http\n\ntype AppDTO struct{ ID string `json:\"id\"` }\n",
        )
        .expect("write app.go");

        let cx = Cx::new(root.clone());
        let surface = super::go_gin_scope_surface(&svc, &cx).expect("scope surface");
        let loaded_modules = vec!["example.org/svc".to_string()];
        let abs_pattern = shared.join("newpkg/...").to_string_lossy().into_owned();
        for escaping_pattern in [
            "../shared/newpkg/...",
            "./../shared/newpkg/...",
            abs_pattern.as_str(),
        ] {
            let route_patterns = vec![
                "./internal/http/...".to_string(),
                escaping_pattern.to_string(),
            ];
            let summary = super::compute_used_replacement_digests(
                &surface,
                &loaded_modules,
                &[],
                &route_patterns,
                &[],
                &root,
            )
            .expect("compute used replacements");
            assert!(
                summary
                    .used_replacements
                    .iter()
                    .any(|rep| rep.module_path == "example.org/shared"),
                "escaping pattern '{escaping_pattern}' must conservatively record external replacement example.org/shared even when absent from loaded_modules"
            );
            let entry = super::GoGinSourceCacheEntry {
                version: super::GO_GIN_SOURCE_CACHE_VERSION,
                key: "k".to_string(),
                resolved_closure: summary.resolved_closure,
                used_replacements: summary.used_replacements,
                external_root_deps: super::ExternalRootDepsDigest::empty(),
                local_binding: None,
                graph: serde_json::from_value(serde_json::json!({
                    "module": "example.org/svc",
                    "base_path": "/",
                    "title": "API",
                    "operations": [],
                    "schemas": [],
                    "diagnostics": [],
                    "security": []
                }))
                .expect("empty ApiGraph"),
            };
            assert!(super::verify_replacement_digests(&entry, &surface, &root));

            // Adding a file under `../shared/newpkg` must immediately invalidate `entry`.
            let newpkg = shared.join("newpkg");
            std::fs::create_dir_all(&newpkg).expect("mkdir shared/newpkg");
            std::fs::write(
                newpkg.join("routes.go"),
                "package newpkg\n\ntype NewPkgDTO struct{ Name string `json:\"name\"` }\n",
            )
            .expect("write shared/newpkg/routes.go");
            assert!(
                !super::verify_replacement_digests(&entry, &surface, &root),
                "adding shared/newpkg/routes.go must invalidate cached entry keyed with '{escaping_pattern}'"
            );
            std::fs::remove_dir_all(&newpkg).expect("cleanup shared/newpkg");
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn go_gin_external_file_pattern_outside_module_is_not_cached_across_edits() {
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-ext-file-pat-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let svc = root.join("svc");
        let other = root.join("other");
        let store_dir = root.join("store");
        std::fs::create_dir_all(&svc).expect("mkdir svc");
        std::fs::create_dir_all(&other).expect("mkdir other");
        std::fs::write(svc.join("go.mod"), "module example.org/svc\n\ngo 1.22\n")
            .expect("write svc/go.mod");
        std::fs::write(
            svc.join("app.go"),
            "package svc\n\ntype AppDTO struct{ ID string `json:\"id\"` }\n",
        )
        .expect("write svc/app.go");
        std::fs::write(
            other.join("x.go"),
            "package other\n\ntype OtherDTO struct{ Name string `json:\"name\"` }\n",
        )
        .expect("write other/x.go");

        let store = crate::store::Store::at(&store_dir);
        let cx = Cx::new(root.clone());
        let src = GoGin::new()
            .inputs(["svc"])
            .schema_packages(["../other/x.go"]);

        // First load succeeds cleanly, and must NOT cache because `../other/x.go` is a
        // command-line-arguments package (`pkg.Module == nil`) outside the hashed module tree.
        let first = src.load(&cx, Some(&store)).expect("first load");
        assert!(
            first.diagnostics.is_empty(),
            "first load should have no diagnostics: {:?}",
            first.diagnostics
        );

        // Introduce a compile/type error in `other/x.go`: the second load must NOT return a stale
        // cached clean graph — it must surface Go's `source.load.failed` diagnostic.
        std::fs::write(other.join("x.go"), "package other\n\nvar _ = Undefined\n")
            .expect("break other/x.go");
        let second = src.load(&cx, Some(&store)).expect("second load");
        assert!(
            second
                .diagnostics
                .iter()
                .any(|d| d.code == "source.load.failed"),
            "editing external file-pattern package ../other/x.go must not serve stale cached success: {:?}",
            second.diagnostics
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parse_local_replacements_rejects_malformed_parenthesized_replace_syntax() {
        let cx = go_module_cx("parse-malformed-parens");
        for malformed in [
            "module example.com/root\n\ngo 1.22\n\nreplace ( example.com/a => ../a\n)\n",
            "module example.com/root\n\ngo 1.22\n\nreplace (\n\texample.com/a => ../a\n) example.com/b => ../b\n",
            "module example.com/root\n\ngo 1.22\n\nreplace (\n\texample.com/a => ../a\n",
        ] {
            std::fs::write(cx.project_root.join("go.mod"), malformed).expect("write malformed go.mod");
            assert!(
                parse_local_replacements(&cx.project_root).is_none(),
                "malformed replace syntax must fail closed: {malformed:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&cx.project_root);
    }

    #[test]
    fn go_gin_initially_missing_external_pattern_is_not_cached() {
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-missing-ext-pat-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let svc = root.join("svc");
        let other = root.join("other");
        let store_dir = root.join("store");
        std::fs::create_dir_all(&svc).expect("mkdir svc");
        std::fs::create_dir_all(&other).expect("mkdir other");
        std::fs::write(svc.join("go.mod"), "module example.org/svc\n\ngo 1.22\n")
            .expect("write svc/go.mod");
        std::fs::write(
            svc.join("app.go"),
            "package svc\n\ntype AppDTO struct{ ID string `json:\"id\"` }\n",
        )
        .expect("write svc/app.go");

        let store = crate::store::Store::at(&store_dir);
        let cx = Cx::new(root.clone());
        let src = GoGin::new()
            .inputs(["svc"])
            .schema_packages(["../other/x.go"]);

        // First load runs while `../other/x.go` does not exist yet: must NOT cache the error.
        let first = src.load(&cx, Some(&store)).expect("first load");
        assert!(
            first
                .diagnostics
                .iter()
                .any(|d| d.code == "source.load.failed"),
            "missing external file pattern must surface source.load.failed: {:?}",
            first.diagnostics
        );
        assert!(
            go_gin_cache_entries(&cx).is_empty(),
            "escaping pattern must decline caching even when loaded_package_dirs is empty"
        );

        // Creating `../other/x.go` must immediately succeed without serving the stale error.
        std::fs::write(
            other.join("x.go"),
            "package other\n\ntype LaterExternalDTO struct{ Name string `json:\"name\"` }\n",
        )
        .expect("create other/x.go");
        let second = src.load(&cx, Some(&store)).expect("second load");
        assert!(
            second.diagnostics.is_empty(),
            "creating external file-pattern target must succeed cleanly: {:?}",
            second.diagnostics
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_local_cache_rejects_symlinked_cache_file_and_dir() {
        use std::os::unix::fs::symlink;

        let cx = go_module_cx("cache-local-symlink-reject");
        let key = "9".repeat(64);
        let outside = cx.project_root.join("outside.json");

        // Prepare a valid cache payload outside `.gnr8/cache`.
        let tmp_cx = go_module_cx("cache-local-symlink-payload");
        save_go_gin_cache(&tmp_cx, &key, None, &ApiGraph::default());
        let valid_bytes =
            std::fs::read(go_gin_cache_path(&tmp_cx, &key)).expect("read valid cache payload");
        std::fs::write(&outside, &valid_bytes).expect("write outside payload");

        // Symlinked cache file must never be read as a hit and must not be written through.
        let cache_file = go_gin_cache_path(&cx, &key);
        std::fs::create_dir_all(cache_file.parent().expect("cache parent")).expect("mkdir cache");
        symlink(&outside, &cache_file).expect("symlink cache file");
        assert!(
            load_go_gin_cache(&cx, &key, None, None, None).is_none(),
            "symlinked local Go source cache file must be rejected"
        );

        // Symlinked cache directory must never be written through.
        let _ = std::fs::remove_dir_all(cx.project_root.join(".gnr8"));
        let outside_dir = cx.project_root.join("outside-dir");
        std::fs::create_dir_all(&outside_dir).expect("mkdir outside-dir");
        let sources_dir = cache_dir(&cx).join("sources");
        std::fs::create_dir_all(&sources_dir).expect("mkdir sources");
        symlink(&outside_dir, sources_dir.join("go-gin")).expect("symlink go-gin dir");
        save_go_gin_cache(&cx, &key, None, &ApiGraph::default());
        assert!(
            !outside_dir.join(format!("{key}.json")).exists(),
            "symlinked local Go source cache directory must never be written through"
        );

        let _ = std::fs::remove_dir_all(&cx.project_root);
        let _ = std::fs::remove_dir_all(&tmp_cx.project_root);
    }

    #[test]
    fn go_gin_stdlib_import_shadowed_by_empty_replacement_invalidates() {
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-stdlib-shadow-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let core = root.join("core");
        let ext = root.join("ext");
        let store_dir = root.join("store");
        std::fs::create_dir_all(&core).expect("mkdir core");
        std::fs::create_dir_all(&ext).expect("mkdir ext");
        std::fs::write(ext.join("go.mod"), "module fmt\n\ngo 1.22\n").expect("write ext/go.mod");
        std::fs::write(
            core.join("go.mod"),
            concat!(
                "module example.org/core\n\ngo 1.22\n\n",
                "require fmt v0.0.0\n\n",
                "replace fmt => ../ext\n",
            ),
        )
        .expect("write core/go.mod");
        std::fs::write(
            core.join("app.go"),
            concat!(
                "package core\n\n",
                "import \"fmt\"\n\n",
                "type AppDTO struct{ Label string `json:\"label\"` }\n\n",
                "func label() string { return fmt.Sprint(\"ok\") }\n",
            ),
        )
        .expect("write core/app.go");

        let store = crate::store::Store::at(&store_dir);
        let cx = Cx::new(root.clone());
        let src = GoGin::new().inputs(["core"]);

        let first = src.load(&cx, Some(&store)).expect("first load");
        assert!(
            first.diagnostics.is_empty(),
            "first load should succeed: {:?}",
            first.diagnostics
        );

        // Populating `ext/fmt.go` makes `import "fmt"` ambiguous with stdlib `fmt`.
        std::fs::write(
            ext.join("fmt.go"),
            "package fmt\n\nfunc Sprint(a ...any) string { return \"\" }\n",
        )
        .expect("write ext/fmt.go");
        let second = src.load(&cx, Some(&store)).expect("second load");
        let _ = std::fs::remove_dir_all(cache_dir(&cx));
        let _ = std::fs::remove_dir_all(&store_dir);
        let fresh = src.load(&cx, None).expect("fresh load");
        assert_eq!(
            second, fresh,
            "adding Go files to a replacement shadowing a loaded stdlib package must invalidate cache"
        );
        assert!(
            !fresh.diagnostics.is_empty(),
            "expected ambiguous-import load error after populating replacement for fmt"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn go_gin_unnormalized_package_pattern_does_not_serve_stale_cache() {
        assert!(super::pattern_may_match_module(
            "example.org//abc/...",
            "example.org/abc"
        ));
        assert!(super::pattern_may_match_module(
            "example.org/./abc/...",
            "example.org/abc"
        ));

        let root = std::env::temp_dir().join(format!(
            "gnr8-go-unnorm-pat-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let core = root.join("core");
        let ext = root.join("ext");
        let store_dir = root.join("store");
        std::fs::create_dir_all(&core).expect("mkdir core");
        std::fs::create_dir_all(&ext).expect("mkdir ext");
        std::fs::write(ext.join("go.mod"), "module example.org/abc\n\ngo 1.22\n")
            .expect("write ext/go.mod");
        std::fs::write(
            core.join("go.mod"),
            concat!(
                "module example.org/core\n\ngo 1.22\n\n",
                "require example.org/abc v0.0.0\n\n",
                "replace example.org/abc => ../ext\n",
            ),
        )
        .expect("write core/go.mod");
        std::fs::write(
            core.join("app.go"),
            "package core\n\ntype AppDTO struct{ ID string `json:\"id\"` }\n",
        )
        .expect("write core/app.go");

        let store = crate::store::Store::at(&store_dir);
        let cx = Cx::new(root.clone());
        let src = GoGin::new()
            .inputs(["core"])
            .packages([".", "example.org//abc/..."]);

        let _first = src.load(&cx, Some(&store)).expect("first load");
        assert!(
            go_gin_cache_entries(&cx).is_empty(),
            "unnormalized package pattern example.org//abc/... must decline caching"
        );

        std::fs::write(
            ext.join("broken.go"),
            "package abc\n\nvar _ = UndefinedExternal\n",
        )
        .expect("write ext/broken.go");
        let second = src.load(&cx, Some(&store)).expect("second load");
        assert!(
            second
                .diagnostics
                .iter()
                .any(|d| d.message.contains("UndefinedExternal")),
            "unnormalized pattern must observe edits in matched replacement: {:?}",
            second.diagnostics
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn go_gin_cgo_including_test_file_body_invalidates_on_test_edit() {
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-cgo-test-body-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let core = root.join("core");
        std::fs::create_dir_all(&core).expect("mkdir core");
        std::fs::write(core.join("go.mod"), "module example.org/core\n\ngo 1.22\n")
            .expect("write go.mod");
        std::fs::write(
            core.join("prod.go"),
            concat!(
                "package core\n\n",
                "/*\n",
                "#define package\n",
                "#define core\n",
                "#define const enum {\n",
                "#include \"a_test.go\"\n",
                "};\n",
                "*/\n",
                "import \"C\"\n\n",
                "var _ [C.MAGIC - 2]byte\n",
            ),
        )
        .expect("write prod.go");
        std::fs::write(core.join("a_test.go"), "package core\n\nconst MAGIC = 2\n")
            .expect("write a_test.go v1");

        let cx = Cx::new(root.clone());
        let s1 = go_gin_scope_surface(&core, &cx).expect("surface v1");
        assert!(
            s1.main_has_cgo,
            "production file importing \"C\" must mark scope as cgo-enabled"
        );

        std::fs::write(core.join("a_test.go"), "package core\n\nconst MAGIC = 1\n")
            .expect("write a_test.go v2");
        let s2 = go_gin_scope_surface(&core, &cx).expect("surface v2");
        assert_ne!(
            s1.main_digest, s2.main_digest,
            "editing a_test.go body must invalidate main_digest when a production file imports \"C\""
        );

        // Verify pure-Go `import _ "embed"` does NOT falsely trigger cgo full-test hashing.
        std::fs::write(
            core.join("prod.go"),
            "package core\n\nimport _ \"embed\"\n\ntype Pure struct{ ID string `json:\"id\"` }\n",
        )
        .expect("write pure prod.go");
        let pure1 = go_gin_scope_surface(&core, &cx).expect("pure surface v1");
        assert!(!pure1.main_has_cgo);
        std::fs::write(core.join("a_test.go"), "package core\n\nconst MAGIC = 99\n")
            .expect("write a_test.go v3");
        let pure2 = go_gin_scope_surface(&core, &cx).expect("pure surface v2");
        assert_eq!(
            pure1.main_digest, pure2.main_digest,
            "without cgo, editing a_test.go body must keep main_digest identical"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn go_gin_explicit_pattern_into_skipped_gnr8_or_git_dir_is_not_cached() {
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-skipped-pat-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let core = root.join("core");
        let hidden = core.join(".gnr8/sub");
        let store_dir = root.join("store");
        std::fs::create_dir_all(&hidden).expect("mkdir .gnr8/sub");
        std::fs::write(core.join("go.mod"), "module example.org/core\n\ngo 1.22\n")
            .expect("write go.mod");
        std::fs::write(
            core.join("app.go"),
            "package core\n\ntype AppDTO struct{ ID string `json:\"id\"` }\n",
        )
        .expect("write app.go");

        let store = crate::store::Store::at(&store_dir);
        let cx = Cx::new(root.clone());
        let src = GoGin::new()
            .inputs(["core"])
            .packages([".", "./.gnr8/sub/..."]);

        let first = src.load(&cx, Some(&store)).expect("first load");
        assert!(
            go_gin_cache_entries(&cx).is_empty(),
            "explicit pattern under skipped .gnr8 directory must decline caching"
        );

        std::fs::write(
            hidden.join("extra.go"),
            "package sub\n\ntype HiddenDTO struct{ Flag bool `json:\"flag\"` }\n",
        )
        .expect("write hidden/extra.go");
        let second = src.load(&cx, Some(&store)).expect("second load");
        assert_ne!(first, second);
        assert!(
            second.schemas.iter().any(|s| s.name == "HiddenDTO"),
            "adding first package under ./.gnr8/sub/... must not serve stale cache"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn go_gin_empty_vendor_dir_invalidates_surface_digest() {
        let cx = go_module_cx("empty-vendor-dir");
        std::fs::write(
            cx.project_root.join("app.go"),
            "package app\n\ntype App struct{ ID string `json:\"id\"` }\n",
        )
        .expect("write app.go");

        let before = go_gin_scope_surface(&cx.project_root, &cx).expect("surface without vendor");
        std::fs::create_dir_all(cx.project_root.join("vendor")).expect("mkdir empty vendor");
        let after = go_gin_scope_surface(&cx.project_root, &cx).expect("surface with empty vendor");
        let _ = std::fs::remove_dir_all(&cx.project_root);
        assert_ne!(
            before.main_digest, after.main_digest,
            "creating an empty vendor/ directory must invalidate main_digest"
        );
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_symlinked_vendor_with_subdir_input_declines_caching_and_observes_edits() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!(
            "gnr8-go-vendor-sym-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let svc = root.join("svc");
        let sub = svc.join("sub");
        let extvendor = root.join("extvendor");
        std::fs::create_dir_all(&sub).expect("mkdir svc/sub");
        std::fs::create_dir_all(extvendor.join("example.com/dep"))
            .expect("mkdir extvendor/example.com/dep");
        std::fs::write(
            svc.join("go.mod"),
            "module example.com/svc\n\ngo 1.22\n\nrequire example.com/dep v1.0.0\n",
        )
        .expect("write svc/go.mod");
        std::fs::write(
            sub.join("app.go"),
            concat!(
                "package sub\n\n",
                "import \"example.com/dep\"\n\n",
                "type CoreModel struct { Nested dep.Model `json:\"nested\"` }\n",
            ),
        )
        .expect("write svc/sub/app.go");
        std::fs::write(
            extvendor.join("modules.txt"),
            "# example.com/dep v1.0.0\n## explicit; go 1.22\nexample.com/dep\n",
        )
        .expect("write modules.txt");
        std::fs::write(
            extvendor.join("example.com/dep/dep.go"),
            "package dep\n\ntype Model struct { ID string `json:\"id\"` }\n",
        )
        .expect("write dep.go v1");
        symlink(&extvendor, svc.join("vendor")).expect("symlink svc/vendor -> extvendor");

        let cx = Cx::new(root.clone());
        let src = GoGin::new().inputs(["svc/sub"]);
        let first = src.load(&cx, None).expect("first load");
        assert!(
            first.diagnostics.is_empty(),
            "first vendored load should succeed: {:?}",
            first.diagnostics
        );
        assert!(
            go_gin_cache_entries(&cx).is_empty(),
            "symlinked vendor directory must decline caching"
        );

        std::fs::write(
            extvendor.join("example.com/dep/dep.go"),
            "package dep\n\ntype Renamed struct { ID string `json:\"id\"` }\n",
        )
        .expect("rename Model in dep.go");
        let second = src.load(&cx, None).expect("second load");
        assert!(
            second
                .diagnostics
                .iter()
                .any(|d| d.code == "source.load.failed"),
            "editing vendored package behind symlink with subdir input must surface load failure: {:?}",
            second.diagnostics
        );

        // Also test real `vendor/` containing a symlinked package directory `vendor/example.com/dep`.
        std::fs::remove_file(svc.join("vendor")).expect("remove vendor symlink");
        std::fs::create_dir_all(svc.join("vendor/example.com")).expect("mkdir real vendor");
        std::fs::copy(
            extvendor.join("modules.txt"),
            svc.join("vendor/modules.txt"),
        )
        .expect("copy modules.txt");
        symlink(
            extvendor.join("example.com/dep"),
            svc.join("vendor/example.com/dep"),
        )
        .expect("symlink vendor/example.com/dep");
        assert!(
            go_gin_scope_surface(&sub, &cx).is_none(),
            "symlinked package dir beneath real vendor/ must decline caching"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_symlinked_module_root_with_relative_replacement_declines_caching() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!(
            "gnr8-go-sym-root-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let proj = root.join("proj");
        let real_parent = root.join("real");
        let real_svc = real_parent.join("svc");
        let lexical_ext = proj.join("ext");
        std::fs::create_dir_all(&proj).expect("mkdir proj");
        std::fs::create_dir_all(&real_svc).expect("mkdir real/svc");
        std::fs::create_dir_all(&lexical_ext).expect("mkdir proj/ext");
        std::fs::write(
            lexical_ext.join("go.mod"),
            "module example.org/ext\n\ngo 1.22\n",
        )
        .expect("write lexical ext go.mod");
        std::fs::write(
            real_svc.join("go.mod"),
            concat!(
                "module example.org/svc\n\ngo 1.22\n\n",
                "require example.org/ext v0.0.0\n\n",
                "replace example.org/ext => ../ext\n",
            ),
        )
        .expect("write real/svc/go.mod");
        std::fs::write(
            real_svc.join("app.go"),
            "package svc\n\ntype App struct{ ID string `json:\"id\"` }\n",
        )
        .expect("write real/svc/app.go");
        symlink(&real_svc, proj.join("svc")).expect("symlink proj/svc -> real/svc");

        let cx = Cx::new(proj.clone());
        assert!(
            go_gin_scope_surface(&proj.join("svc"), &cx).is_none(),
            "symlinked module root must decline caching so relative replacements cannot diverge from canonical target"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_block_form_module_directive_still_detects_symlink_shadowing() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!(
            "gnr8-go-block-mod-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let core = root.join("core");
        let mod_a_b = root.join("mod-a-b");
        let outside_b = root.join("outside_b");
        std::fs::create_dir_all(core.join("pkg")).expect("mkdir core/pkg");
        std::fs::create_dir_all(&mod_a_b).expect("mkdir mod-a-b");
        std::fs::create_dir_all(&outside_b).expect("mkdir outside_b");

        std::fs::write(
            mod_a_b.join("go.mod"),
            "module example.org/a/b\n\ngo 1.22\n",
        )
        .expect("write mod-a-b go.mod");
        std::fs::write(
            mod_a_b.join("b.go"),
            "package b\n\ntype FromModB struct{ Value string `json:\"value\"` }\n",
        )
        .expect("write mod-a-b/b.go");
        std::fs::write(
            core.join("go.mod"),
            concat!(
                "module (\n",
                "\texample.org/a\n",
                ")\n\n",
                "go 1.22\n\n",
                "require example.org/a/b v0.0.0\n\n",
                "replace example.org/a/b => ../mod-a-b\n",
            ),
        )
        .expect("write block-form core/go.mod");
        std::fs::write(
            core.join("pkg/app.go"),
            concat!(
                "package pkg\n\n",
                "import \"example.org/a/b\"\n\n",
                "type App struct { b.FromModB }\n",
            ),
        )
        .expect("write core/pkg/app.go");
        symlink(&outside_b, core.join("b")).expect("symlink core/b -> outside_b");

        assert_eq!(
            super::parse_go_mod_module_path(&core.join("go.mod")).as_deref(),
            Some("example.org/a")
        );

        let cx = Cx::new(root.clone());
        let src = GoGin::new().inputs(["core"]);
        let _first = src.load(&cx, None).expect("first load");
        assert!(
            go_gin_cache_entries(&cx).is_empty(),
            "block-form module directive must still detect unwalked symlink shadowing example.org/a/b"
        );

        std::fs::write(outside_b.join("conflict.go"), "package b\n").expect("write conflict.go");
        let second = src.load(&cx, None).expect("second load");
        assert!(
            second
                .diagnostics
                .iter()
                .any(|d| d.code == "source.load.failed"),
            "adding conflict.go behind shadowed symlink under block-form module must surface ambiguous import: {:?}",
            second.diagnostics
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_in_scope_relative_symlinks_share_store_across_checkouts() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!(
            "gnr8-go-rel-sym-store-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let wt_a = root.join("checkout-a");
        let wt_b = root.join("checkout-b");
        for wt in [&wt_a, &wt_b] {
            std::fs::create_dir_all(wt.join("web/node_modules/.pnpm/pkg@1/node_modules/pkg"))
                .expect("mkdir pnpm pkg");
            std::fs::write(wt.join("go.mod"), "module example.org/app\n\ngo 1.22\n")
                .expect("write go.mod");
            std::fs::write(
                wt.join("app.go"),
                "package app\n\ntype App struct{ ID string `json:\"id\"` }\n",
            )
            .expect("write app.go");
            symlink(
                ".pnpm/pkg@1/node_modules/pkg",
                wt.join("web/node_modules/pkg"),
            )
            .expect("create relative pnpm symlink");
        }

        let cx_a = Cx::new(wt_a.clone());
        let cx_b = Cx::new(wt_b.clone());
        let ext = extractor("helper-v1");
        let key_a = go_gin_cache_key(&wt_a, &[], &[], &ext, &cx_a).expect("key_a");
        let key_b = go_gin_cache_key(&wt_b, &[], &[], &ext, &cx_b).expect("key_b");
        assert_eq!(
            key_a, key_b,
            "two checkouts with identical relative in-scope symlinks must compute the exact same cache key for Store sharing"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn go_gin_bracket_and_key_guards_reject_unvisited_dirs_and_active_gowork() {
        let (root, core, _used, _unused) = make_go_differential_workspace("guards-pin");
        let cx = Cx::new(root.clone());
        let surface = go_gin_scope_surface(&core, &cx).expect("surface");
        let pat_dirs = super::relative_pattern_dir_presence_digest(&core, &[], &[])
            .expect("empty pattern dirs");
        let pre_reps = snapshot_external_replacement_digests(&surface, &root)
            .expect("pre replacement digests");
        let loaded_modules = vec!["example.com/core".to_string()];

        // 1. A loaded package directory outside the walked set must cause bracket rejection.
        let unvisited = root
            .join("outside-unvisited-pkg")
            .to_string_lossy()
            .into_owned();
        assert!(
            verify_go_gin_cache_bracket(
                &core,
                &cx,
                &surface,
                &pat_dirs,
                Some(&pre_reps),
                "example.com/core",
                &loaded_modules,
                &[unvisited],
                &[],
                &[],
                &[],
                &[],
                &[],
                false,
                Some(surface.main_vendor_dir_present),
                &pat_dirs,
                &[],
                &[],
            )
            .is_none(),
            "loaded_package_dirs entry outside visited dirs must decline caching"
        );
        // A loaded package import path containing `.git` must also decline caching.
        assert!(
            verify_go_gin_cache_bracket(
                &core,
                &cx,
                &surface,
                &pat_dirs,
                Some(&pre_reps),
                "example.com/core",
                &loaded_modules,
                &[],
                &[],
                &[],
                &["example.com/core/.git/foo".to_string()],
                &[],
                &[],
                false,
                Some(surface.main_vendor_dir_present),
                &pat_dirs,
                &[],
                &[],
            )
            .is_none(),
            "loaded_package_paths containing .git segment must decline caching"
        );

        // 2. Active `GOWORK`, external `GOFLAGS`, or `GOPACKAGESDRIVER` must decline caching.
        let tc = "go1.27.0\nlinux\namd64\n\nauto";
        let active_work =
            ExtractorIdentity::for_test_with_env("h1", tc, "/tmp/custom/go.work", false);
        let active_overlay = ExtractorIdentity::for_test_with_env("h1", tc, "", true);
        let off_work = ExtractorIdentity::for_test_with_env("h1", tc, "off", false);
        let empty_work = ExtractorIdentity::for_test_with_env("h1", tc, "", false);
        assert!(
            super::go_gin_cache_key_for_load(&core, &[], &[], &active_work, &cx, Some(&surface))
                .is_none(),
            "active GOWORK from go env must decline caching"
        );
        assert!(
            super::go_gin_cache_key_for_load(&core, &[], &[], &active_overlay, &cx, Some(&surface))
                .is_none(),
            "active GOFLAGS overlay/modfile/toolexec from go env must decline caching"
        );
        assert!(
            super::go_gin_cache_key_for_load(&core, &[], &[], &off_work, &cx, Some(&surface))
                .is_some(),
            "GOWORK=off must allow caching"
        );
        assert!(
            super::go_gin_cache_key_for_load(&core, &[], &[], &empty_work, &cx, Some(&surface))
                .is_some(),
            "empty GOWORK must allow caching"
        );
        let driver_dir = root.join("fake-bin");
        std::fs::create_dir_all(&driver_dir).expect("mkdir fake-bin");
        std::fs::write(driver_dir.join("gopackagesdriver"), "#!/bin/sh\n")
            .expect("write fake driver");
        assert!(!super::go_packages_driver_active_from(
            Some(std::ffi::OsStr::new("off")),
            Some(driver_dir.as_os_str()),
        ));
        assert!(super::go_packages_driver_active_from(
            Some(std::ffi::OsStr::new("/usr/local/bin/custom-driver")),
            None,
        ));
        assert!(super::go_packages_driver_active_from(
            None,
            Some(driver_dir.as_os_str()),
        ));
        assert!(!super::go_packages_driver_active_from(
            None,
            Some(core.as_os_str()),
        ));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn go_gin_cache_key_declines_custom_cgo_env_and_mismatched_gomod() {
        let (root, core, _used, _unused) = make_go_differential_workspace("cgo-gomod-guard");
        let cx = Cx::new(root.clone());
        let surface = go_gin_scope_surface(&core, &cx).expect("surface");
        let tc = "go1.27.0\nlinux\namd64\n\nauto";
        let real_gomod = core.join("go.mod");
        let real_gomod_str = real_gomod.to_string_lossy();

        let matching = ExtractorIdentity::for_test_with_guards(
            "h1",
            tc,
            "",
            false,
            false,
            Some(&real_gomod_str),
        );
        assert!(
            super::go_gin_cache_key_for_load(&core, &[], &[], &matching, &cx, Some(&surface))
                .is_some(),
            "matching GOMOD and default cgo env must allow caching"
        );

        let custom_cgo = ExtractorIdentity::for_test_with_guards(
            "h1",
            tc,
            "",
            false,
            true,
            Some(&real_gomod_str),
        );
        assert!(
            super::go_gin_cache_key_for_load(&core, &[], &[], &custom_cgo, &cx, Some(&surface))
                .is_none(),
            "custom cgo/compiler env must decline caching"
        );

        for bad_gomod in ["", "/dev/null", "nonexistent/go.mod"] {
            let mismatched = ExtractorIdentity::for_test_with_guards(
                "h1",
                tc,
                "",
                false,
                false,
                Some(bad_gomod),
            );
            assert!(
                super::go_gin_cache_key_for_load(&core, &[], &[], &mismatched, &cx, Some(&surface))
                    .is_none(),
                "mismatched or suppressed GOMOD ({bad_gomod:?}) must decline caching"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn go_gin_cache_key_changes_with_route_schema_and_guarded_patterns() {
        let cx = go_module_cx("pattern-key-distinct");
        std::fs::write(
            cx.project_root.join("app.go"),
            "package app\n\ntype App struct{ ID string `json:\"id\"` }\n",
        )
        .expect("write app.go");
        let ext = extractor("helper-v1");

        // Use import-path patterns (which `relative_pattern_dir_presence_digest` skips) so the
        // route/schema pattern loops and domain separation are exercised directly.
        let default_key =
            go_gin_cache_key(&cx.project_root, &[], &[], &ext, &cx).expect("default key");
        let route_only = go_gin_cache_key(
            &cx.project_root,
            &["example.com/app/routes/...".to_string()],
            &[],
            &ext,
            &cx,
        )
        .expect("route-only key");
        let schema_only = go_gin_cache_key(
            &cx.project_root,
            &[],
            &["example.com/app/schemas/...".to_string()],
            &ext,
            &cx,
        )
        .expect("schema-only key");
        let route_and_schema = go_gin_cache_key(
            &cx.project_root,
            &["example.com/app/routes/...".to_string()],
            &["example.com/app/schemas/...".to_string()],
            &ext,
            &cx,
        )
        .expect("route+schema key");
        let swapped = go_gin_cache_key(
            &cx.project_root,
            &["example.com/app/schemas/...".to_string()],
            &["example.com/app/routes/...".to_string()],
            &ext,
            &cx,
        )
        .expect("swapped key");
        // Remote/stdlib wildcard patterns outside the main module must decline caching.
        for remote_wild in ["example.org/other/...", "all", "std", "cmd"] {
            assert!(
                go_gin_cache_key(&cx.project_root, &[remote_wild.to_string()], &[], &ext, &cx)
                    .is_none(),
                "remote/stdlib wildcard pattern {remote_wild:?} must decline caching"
            );
        }

        assert_ne!(
            default_key, route_only,
            "route patterns must change the cache key"
        );
        assert_ne!(
            default_key, schema_only,
            "schema patterns must change the cache key"
        );
        assert_ne!(
            route_only, schema_only,
            "route and schema patterns must occupy distinct domains"
        );
        assert_ne!(route_only, route_and_schema);
        assert_ne!(schema_only, route_and_schema);
        assert_ne!(route_and_schema, swapped);

        // Identical pattern string placed in routes vs schemas must still produce distinct keys
        // (kills any mutation that drops the schema domain separator).
        let same_as_route = go_gin_cache_key(
            &cx.project_root,
            &["example.org/app/pkg".to_string()],
            &[],
            &ext,
            &cx,
        )
        .expect("same pattern in routes");
        let same_as_schema = go_gin_cache_key(
            &cx.project_root,
            &[],
            &["example.org/app/pkg".to_string()],
            &ext,
            &cx,
        )
        .expect("same pattern in schemas");
        assert_ne!(
            same_as_route, same_as_schema,
            "identical pattern string in routes vs schemas must occupy distinct key domains"
        );

        // Guarded query/skipped/dot-wildcard pattern forms must all decline caching.
        for bad in [
            "pattern=example.org/abc/...",
            "./.git/...",
            "example.org/app/.git/sub",
            "./.g...",
            "./.gnr8/...",
        ] {
            assert!(
                go_gin_cache_key(&cx.project_root, &[bad.to_string()], &[], &ext, &cx).is_none(),
                "route pattern {bad:?} must decline caching"
            );
            assert!(
                go_gin_cache_key(&cx.project_root, &[], &[bad.to_string()], &ext, &cx).is_none(),
                "schema pattern {bad:?} must decline caching"
            );
        }

        let _ = std::fs::remove_dir_all(&cx.project_root);
    }

    #[test]
    fn go_gin_production_cgo_declines_caching_cleanly() {
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-cgo-decline-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let core = root.join("core");
        let ext = root.join("ext");
        std::fs::create_dir_all(&core).expect("mkdir core");
        std::fs::create_dir_all(&ext).expect("mkdir ext");
        std::fs::write(ext.join("go.mod"), "module example.org/ext\n\ngo 1.22\n")
            .expect("write ext go.mod");
        std::fs::write(ext.join("config.inc"), "#define MAGIC 2\n").expect("write config.inc");
        std::fs::write(
            core.join("go.mod"),
            concat!(
                "module example.org/core\n\ngo 1.22\n\n",
                "require example.org/ext v0.0.0\n\n",
                "replace example.org/ext => ../ext\n",
            ),
        )
        .expect("write core go.mod");
        std::fs::write(
            core.join("prod.go"),
            concat!(
                "package core\n\n",
                "/*\n",
                "#include \"../ext/config.inc\"\n",
                "*/\n",
                "import \"C\"\n\n",
                "var _ [C.MAGIC - 2]byte\n",
            ),
        )
        .expect("write core prod.go");

        let cx = Cx::new(root.clone());
        let surface = go_gin_scope_surface(&core, &cx).expect("surface");
        assert!(surface.main_has_cgo);
        assert!(
            go_gin_cache_key(&core, &[], &[], &extractor("h1"), &cx).is_none(),
            "production cgo in the main module must decline caching so unbounded #include/CGO_* inputs cannot serve stale graphs"
        );
        let pat_dirs =
            super::relative_pattern_dir_presence_digest(&core, &[], &[]).expect("pat dirs");
        let pre_reps =
            snapshot_external_replacement_digests(&surface, &root).expect("pre rep digests");
        assert!(
            verify_go_gin_cache_bracket(
                &core,
                &cx,
                &surface,
                &pat_dirs,
                Some(&pre_reps),
                "example.org/core",
                &["example.org/core".to_string()],
                &[],
                &[],
                &[],
                &["example.org/core".to_string()],
                &[],
                &[],
                false,
                Some(surface.main_vendor_dir_present),
                &pat_dirs,
                &[],
                &[],
            )
            .is_none(),
            "bracket must also refuse caching when main_has_cgo is true"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn go_gin_standalone_c_h_and_template_go_still_cache_and_preserve_test_narrowing() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-cgo-narrow-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let core = root.join("core");
        let rep = root.join("rep");
        std::fs::create_dir_all(core.join("node_modules/nan")).expect("mkdir node_modules/nan");
        std::fs::create_dir_all(core.join("testdata")).expect("mkdir testdata");
        std::fs::create_dir_all(rep.join("testdata")).expect("mkdir rep/testdata");

        std::fs::write(rep.join("go.mod"), "module example.org/rep\n\ngo 1.22\n")
            .expect("write rep go.mod");
        std::fs::write(
            rep.join("rep.go"),
            "package rep\n\ntype RepDTO struct{ Name string `json:\"name\"` }\n",
        )
        .expect("write rep.go");
        // Standalone `.h`/`.c` files plus non-cgo template `.go` fixtures (even with CRLF + struct
        // backtick tags) inside both main and the used replacement must NOT set `has_cgo`.
        std::fs::write(core.join("node_modules/nan/nan.h"), "#define NAN_VER 1\n")
            .expect("write nan.h");
        std::fs::write(
            core.join("testdata/probe.c"),
            "int probe(void) { return 0; }\n",
        )
        .expect("write probe.c");
        std::fs::write(
            core.join("testdata/tmpl.go"),
            "package {{.Name}}\r\n\r\ntype {{.Type}} struct { ID string `json:\"id\"` }\r\n",
        )
        .expect("write core tmpl.go");
        std::fs::write(rep.join("notes.h"), "#define REP_NOTE 1\n").expect("write notes.h");
        std::fs::write(
            rep.join("testdata/tmpl.go"),
            "package {{.Name}}\r\n\r\ntype Gen struct { Name string `json:\"name\"` }\r\n",
        )
        .expect("write rep tmpl.go");

        std::fs::write(
            core.join("go.mod"),
            concat!(
                "module example.org/core\n\ngo 1.22\n\n",
                "require example.org/rep v0.0.0\n\n",
                "replace example.org/rep => ../rep\n",
            ),
        )
        .expect("write core go.mod");
        std::fs::write(
            core.join("app.go"),
            concat!(
                "package core\n\n",
                "import \"example.org/rep\"\n\n",
                "type CoreDTO struct { R rep.RepDTO `json:\"r\"` }\n",
            ),
        )
        .expect("write app.go");
        std::fs::write(
            core.join("app_test.go"),
            "package core\n\nfunc testHelper() int { return 1 }\n",
        )
        .expect("write app_test.go v1");

        let cx = Cx::new(root.clone());
        let s1 = go_gin_scope_surface(&core, &cx).expect("surface with standalone .c/.h and tmpl");
        assert!(
            !s1.main_has_cgo,
            "standalone .c/.h and template .go files without import \"C\" must not set main_has_cgo"
        );
        std::fs::write(
            core.join("app_test.go"),
            "package core\n\nfunc testHelper() int { return 2 }\n",
        )
        .expect("edit app_test.go body");
        let s2 = go_gin_scope_surface(&core, &cx).expect("surface after test body edit");
        assert_eq!(
            s1.main_digest, s2.main_digest,
            "standalone .c/.h and template files must not defeat *_test.go body narrowing"
        );

        // Real extraction with a used replacement carrying standalone `.h` and `testdata/tmpl.go`
        // MUST still cache cleanly.
        let src = GoGin::new().inputs(["core"]);
        let first = src.load(&cx, None).expect("first load");
        assert!(first.diagnostics.is_empty(), "{:?}", first.diagnostics);
        assert_eq!(
            go_gin_cache_entries(&cx).len(),
            1,
            "pure-Go repo with standalone .c/.h and template .go fixtures in main and used replacement must cache"
        );

        // Editing standalone `.c`/`.h` still invalidates `main_digest` because it is a Go input.
        std::fs::write(
            core.join("testdata/probe.c"),
            "int probe(void) { return 1; }\n",
        )
        .expect("edit probe.c");
        let s3 = go_gin_scope_surface(&core, &cx).expect("surface after probe.c edit");
        assert_ne!(s2.main_digest, s3.main_digest);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn go_gin_replacement_cgo_and_swig_trigger_cgo_guards() {
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-rep-cgo-swig-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let core = root.join("core");
        let rep = root.join("rep");
        std::fs::create_dir_all(&core).expect("mkdir core");
        std::fs::create_dir_all(&rep).expect("mkdir rep");
        std::fs::write(rep.join("go.mod"), "module example.org/rep\n\ngo 1.22\n")
            .expect("write rep go.mod");
        std::fs::write(rep.join("notes.h"), "#define REP_NOTE 1\n").expect("write notes.h");
        std::fs::write(
            rep.join("cgo.go"),
            "package rep\n\n/*\n#include \"notes.h\"\n*/\nimport \"C\"\n\nvar _ = C.REP_NOTE\n",
        )
        .expect("write rep/cgo.go");
        std::fs::write(
            core.join("go.mod"),
            concat!(
                "module example.org/core\n\ngo 1.22\n\n",
                "require example.org/rep v0.0.0\n\n",
                "replace example.org/rep => ../rep\n",
            ),
        )
        .expect("write core go.mod");
        std::fs::write(
            core.join("app.go"),
            "package core\n\ntype App struct{ ID string `json:\"id\"` }\n",
        )
        .expect("write app.go");

        let cx = Cx::new(root.clone());
        let surface = go_gin_scope_surface(&core, &cx).expect("surface");
        assert!(!surface.main_has_cgo);
        let pat_dirs =
            super::relative_pattern_dir_presence_digest(&core, &[], &[]).expect("pat dirs");
        let pre_reps = snapshot_external_replacement_digests(&surface, &root).expect("pre reps");
        assert!(
            verify_go_gin_cache_bracket(
                &core,
                &cx,
                &surface,
                &pat_dirs,
                Some(&pre_reps),
                "example.org/core",
                &[
                    "example.org/core".to_string(),
                    "example.org/rep".to_string(),
                ],
                &[],
                &[],
                &[],
                &[
                    "example.org/core".to_string(),
                    "example.org/rep".to_string(),
                ],
                &[],
                &[],
                false,
                Some(surface.main_vendor_dir_present),
                &pat_dirs,
                &[],
                &[],
            )
            .is_none(),
            "real import \"C\" in a used replacement must decline caching"
        );

        // Both `.swig` and `.swigcxx` interface files must trigger cgo/SWIG mode.
        let swig_path = core.join("iface.swig");
        std::fs::write(&swig_path, "%module iface\n").expect("write iface.swig");
        assert!(
            go_gin_scope_surface(&core, &cx)
                .expect("swig surface")
                .main_has_cgo,
            ".swig files must mark the scope as cgo/SWIG-enabled"
        );
        std::fs::remove_file(&swig_path).expect("remove iface.swig");
        let swigcxx_path = core.join("iface.swigcxx");
        std::fs::write(&swigcxx_path, "%module iface\n").expect("write iface.swigcxx");
        assert!(
            go_gin_scope_surface(&core, &cx)
                .expect("swigcxx surface")
                .main_has_cgo,
            ".swigcxx files must mark the scope as cgo/SWIG-enabled"
        );
        std::fs::remove_file(&swigcxx_path).expect("remove iface.swigcxx");

        // An unreadable non-test `.go` file must fail closed as `has_cgo = true` (when the OS
        // enforces 0000 permissions for the current UID).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let unreadable = core.join("secret.go");
            std::fs::write(&unreadable, "package core\n").expect("write secret.go");
            std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000))
                .expect("chmod 000");
            if std::fs::read(&unreadable).is_err() {
                assert!(
                    go_gin_scope_surface(&core, &cx)
                        .expect("unreadable surface")
                        .main_has_cgo,
                    "unreadable non-test .go file must fail closed as cgo-enabled"
                );
            }
            let _ = std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o644));
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_import_path_patterns_still_cache_with_unrelated_pnpm_symlinks() {
        use std::os::unix::fs::symlink;

        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-import-pat-pnpm-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        std::fs::create_dir_all(root.join("web/node_modules/.pnpm/pkg@1/node_modules/pkg"))
            .expect("mkdir pnpm pkg");
        std::fs::write(root.join("go.mod"), "module example.org/p\n\ngo 1.22\n")
            .expect("write go.mod");
        std::fs::write(
            root.join("app.go"),
            "package p\n\ntype AppDTO struct{ ID string `json:\"id\"` }\n",
        )
        .expect("write app.go");
        symlink(
            ".pnpm/pkg@1/node_modules/pkg",
            root.join("web/node_modules/pkg"),
        )
        .expect("create relative pnpm symlink");

        let cx = Cx::new(root.clone());
        for pat in ["example.org/p", "example.org/p/..."] {
            let _ = std::fs::remove_dir_all(cache_dir(&cx));
            let src = GoGin::new().inputs(["."]).packages([pat]);
            let graph = src.load(&cx, None).expect("load import-path pattern");
            assert!(graph.diagnostics.is_empty(), "{:?}", graph.diagnostics);
            assert_eq!(
                go_gin_cache_entries(&cx).len(),
                1,
                "import-path pattern {pat:?} must still cache with an unrelated pnpm symlink"
            );
        }

        // An import-path pattern explicitly targeting the unwalked symlink must decline caching.
        let _ = std::fs::remove_dir_all(cache_dir(&cx));
        let targeting = GoGin::new()
            .inputs(["."])
            .packages(["example.org/p", "example.org/p/web/node_modules/pkg/..."]);
        let _ = targeting.load(&cx, None).expect("load targeting symlink");
        assert!(
            go_gin_cache_entries(&cx).is_empty(),
            "import-path pattern explicitly targeting an unwalked symlink must decline caching"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_dangling_symlink_still_caches_and_invalidates_when_target_appears() {
        use std::os::unix::fs::symlink;

        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-dangling-sym-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let core = root.join("core");
        std::fs::create_dir_all(core.join("pkg")).expect("mkdir core/pkg");
        std::fs::write(core.join("go.mod"), "module example.org/core\n\ngo 1.22\n")
            .expect("write go.mod");
        std::fs::write(
            core.join("pkg/app.go"),
            "package pkg\n\ntype AppDTO struct{ ID string `json:\"id\"` }\n",
        )
        .expect("write app.go");
        // 1. Editor lock-style dangling symlink must not disable caching on a healthy module.
        symlink("user@host.1234", core.join("pkg/.#notes.md")).expect("symlink lock");

        let cx = Cx::new(root.clone());
        let src = GoGin::new().inputs(["core"]);
        let first = src
            .load(&cx, None)
            .expect("first load with dangling lock symlink");
        assert!(first.diagnostics.is_empty(), "{:?}", first.diagnostics);
        assert_eq!(
            go_gin_cache_entries(&cx).len(),
            1,
            "dangling symlinks outside vendor must not disable caching"
        );

        // 2. Adding a dangling `.go` symlink invalidates the cache (Go fails to open it), and
        // creating its missing target invalidates again so the new schema is observed.
        symlink(root.join("deferred.go"), core.join("pkg/deferred.go"))
            .expect("symlink deferred.go");
        let broken = src.load(&cx, None).expect("load with dangling .go symlink");
        assert!(
            broken
                .diagnostics
                .iter()
                .any(|d| d.code == "source.load.failed"),
            "dangling .go symlink must surface Go list error: {:?}",
            broken.diagnostics
        );
        std::fs::write(
            root.join("deferred.go"),
            "package pkg\n\ntype AppearedDTO struct{ OK bool `json:\"ok\"` }\n",
        )
        .expect("create deferred target");
        let second = src
            .load(&cx, None)
            .expect("second load after target appears");
        assert!(second.diagnostics.is_empty(), "{:?}", second.diagnostics);
        assert!(
            second.schemas.iter().any(|s| s.name == "AppearedDTO"),
            "creating the target of a previously dangling symlink must invalidate the cache"
        );

        // A symlink cycle must still fail closed (`None`) and never cache.
        symlink("b", core.join("pkg/a")).expect("symlink a -> b");
        symlink("a", core.join("pkg/b")).expect("symlink b -> a");
        assert!(
            go_gin_scope_surface(&core, &cx).is_none(),
            "cyclic symlinks must still decline caching"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn go_gin_unresolved_skipped_dir_import_declines_caching() {
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-skipped-unres-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let core = root.join("core");
        std::fs::create_dir_all(&core).expect("mkdir core");
        std::fs::write(core.join("go.mod"), "module example.org/p\n\ngo 1.22\n")
            .expect("write go.mod");
        std::fs::write(
            core.join("app.go"),
            concat!(
                "package p\n\n",
                "import \"example.org/p/.gnr8/foo\"\n\n",
                "type App struct { F foo.Foo `json:\"f\"` }\n",
            ),
        )
        .expect("write app.go");
        let cx = Cx::new(root.clone());
        let src = GoGin::new().inputs(["core"]);
        let before_add = src.load(&cx, None).expect("broken load");
        assert!(
            before_add
                .diagnostics
                .iter()
                .any(|d| d.code == "source.load.failed"),
            "expected unresolved import diagnostic: {:?}",
            before_add.diagnostics
        );
        assert!(
            go_gin_cache_entries(&cx).is_empty(),
            "unresolved import into skipped .gnr8 must decline caching"
        );
        std::fs::create_dir_all(core.join(".gnr8/foo")).expect("mkdir .gnr8/foo");
        std::fs::write(
            core.join(".gnr8/foo/foo.go"),
            "package foo\n\ntype Foo struct{ ID string `json:\"id\"` }\n",
        )
        .expect("write .gnr8/foo/foo.go");
        let after_add = src.load(&cx, None).expect("fixed load");
        assert!(
            after_add.diagnostics.is_empty(),
            "{:?}",
            after_add.diagnostics
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn go_gin_overlapping_replace_into_skipped_dir_declines_caching() {
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-skipped-amb-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let core = root.join("core");
        let ext = root.join("ext");
        std::fs::create_dir_all(&core).expect("mkdir core");
        std::fs::create_dir_all(&ext).expect("mkdir ext");
        std::fs::write(
            ext.join("go.mod"),
            "module example.org/p/.gnr8/foo\n\ngo 1.22\n",
        )
        .expect("write ext go.mod");
        std::fs::write(
            ext.join("foo.go"),
            "package foo\n\ntype Foo struct{ ID string `json:\"id\"` }\n",
        )
        .expect("write ext/foo.go");
        std::fs::write(
            core.join("go.mod"),
            concat!(
                "module example.org/p\n\ngo 1.22\n\n",
                "require example.org/p/.gnr8/foo v0.0.0\n\n",
                "replace example.org/p/.gnr8/foo => ../ext\n",
            ),
        )
        .expect("write core go.mod");
        std::fs::write(
            core.join("app.go"),
            concat!(
                "package p\n\n",
                "import \"example.org/p/.gnr8/foo\"\n\n",
                "type App struct { F foo.Foo `json:\"f\"` }\n",
            ),
        )
        .expect("write core/app.go");
        let cx = Cx::new(root.clone());
        let src = GoGin::new().inputs(["core"]);
        let clean = src.load(&cx, None).expect("clean overlapping load");
        assert!(clean.diagnostics.is_empty(), "{:?}", clean.diagnostics);
        assert!(
            go_gin_cache_entries(&cx).is_empty(),
            "loaded package path containing .gnr8 must decline caching"
        );
        std::fs::create_dir_all(core.join(".gnr8/foo")).expect("mkdir .gnr8/foo");
        std::fs::write(core.join(".gnr8/foo/conflict.go"), "package foo\n")
            .expect("write conflict.go");
        let ambiguous = src.load(&cx, None).expect("ambiguous load");
        assert!(
            ambiguous
                .diagnostics
                .iter()
                .any(|d| d.code == "source.load.failed"),
            "expected ambiguous import diagnostic: {:?}",
            ambiguous.diagnostics
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn go_gin_empty_relative_pattern_directory_deletion_invalidates_cache() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-empty-pat-dir-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let core = root.join("core");
        std::fs::create_dir_all(core.join("extra")).expect("mkdir core/extra");
        std::fs::write(core.join("go.mod"), "module example.org/e\n\ngo 1.22\n")
            .expect("write go.mod");
        std::fs::write(
            core.join("app.go"),
            "package e\n\ntype App struct{ ID string `json:\"id\"` }\n",
        )
        .expect("write app.go");
        let cx = Cx::new(root.clone());
        let src = GoGin::new().inputs(["core"]).packages([".", "./extra/..."]);
        let with_extra = src.load(&cx, None).expect("load with extra");
        assert!(
            with_extra.diagnostics.is_empty(),
            "{:?}",
            with_extra.diagnostics
        );
        assert_eq!(go_gin_cache_entries(&cx).len(), 1);
        std::fs::remove_dir(core.join("extra")).expect("rmdir extra");
        let without_extra = src.load(&cx, None).expect("load without extra");
        assert!(
            without_extra
                .diagnostics
                .iter()
                .any(|d| d.code == "source.load.failed"),
            "removing empty ./extra directory must invalidate cache and surface lstat error: {:?}",
            without_extra.diagnostics
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn go_gin_non_portable_provenance_is_not_shared_via_store() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-store-prov-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let store_dir = root.join("store");
        let wt_a = root.join("checkout-a");
        let wt_b = root.join("checkout-b");
        for wt in [&wt_a, &wt_b] {
            std::fs::create_dir_all(wt.join("sub")).expect("mkdir sub");
            std::fs::create_dir_all(wt.join("other")).expect("mkdir other");
            std::fs::write(wt.join("go.mod"), "module example.org/p\n\ngo 1.22\n")
                .expect("write go.mod");
            std::fs::write(wt.join("sub/sub.go"), "package sub\n").expect("write sub.go");
            std::fs::write(
                wt.join("other/other.go"),
                "package other\n\ntype OtherDTO struct{ ID string `json:\"id\"` }\n",
            )
            .expect("write other.go");
        }

        let store = crate::store::Store::at(&store_dir);
        let src = GoGin::new()
            .inputs(["sub"])
            .packages(["example.org/p/other"]);
        let cx_a = Cx::new(wt_a.clone());
        let cx_b = Cx::new(wt_b.clone());

        let graph_a = src.load(&cx_a, Some(&store)).expect("load checkout A");
        let schema_a = graph_a
            .schemas
            .iter()
            .find(|s| s.name == "OtherDTO")
            .expect("OtherDTO in A");
        assert!(
            schema_a.provenance.file.contains("checkout-a"),
            "expected checkout-a absolute provenance, got {:?}",
            schema_a.provenance.file
        );
        assert_eq!(
            go_gin_cache_entries(&cx_a).len(),
            1,
            "local cache should still be populated for checkout A"
        );

        let graph_b = src.load(&cx_b, Some(&store)).expect("load checkout B");
        let schema_b = graph_b
            .schemas
            .iter()
            .find(|s| s.name == "OtherDTO")
            .expect("OtherDTO in B");
        assert!(
            schema_b.provenance.file.contains("checkout-b")
                && !schema_b.provenance.file.contains("checkout-a"),
            "checkout B must not inherit checkout A's absolute provenance via Store: {:?}",
            schema_b.provenance.file
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_ancestor_symlink_above_project_root_divergent_replace_declines_caching() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!(
            "gnr8-go-anc-sym-rep-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let real_sub = root.join("real/sub");
        let real_proj = real_sub.join("proj");
        let real_svc = real_proj.join("svc");
        let lexical_ext = root.join("ext");
        let physical_ext = root.join("real/ext");
        std::fs::create_dir_all(&real_svc).expect("mkdir real/sub/proj/svc");
        std::fs::create_dir_all(&lexical_ext).expect("mkdir lexical ext");
        std::fs::create_dir_all(&physical_ext).expect("mkdir physical ext");
        std::fs::write(
            lexical_ext.join("go.mod"),
            "module example.org/ext\n\ngo 1.22\n",
        )
        .expect("write lexical ext go.mod");
        std::fs::write(
            physical_ext.join("go.mod"),
            "module example.org/ext\n\ngo 1.22\n",
        )
        .expect("write physical ext go.mod");
        std::fs::write(
            real_svc.join("go.mod"),
            concat!(
                "module example.org/svc\n\ngo 1.22\n\n",
                "require example.org/ext v0.0.0\n\n",
                "replace example.org/ext => ../../../ext\n",
            ),
        )
        .expect("write svc go.mod");
        std::fs::write(
            real_svc.join("app.go"),
            "package svc\n\ntype App struct{ ID string `json:\"id\"` }\n",
        )
        .expect("write svc app.go");
        // Symlink ABOVE `project_root = root/alias/proj` so `proj` and `svc` are real dirs, while
        // `../../../ext` resolves to `root/ext` lexically and `root/real/ext` physically.
        symlink(&real_sub, root.join("alias")).expect("symlink root/alias -> root/real/sub");

        let proj_via_alias = root.join("alias/proj");
        let svc_via_alias = proj_via_alias.join("svc");
        let cx = Cx::new(proj_via_alias);
        assert!(
            go_gin_scope_surface(&svc_via_alias, &cx).is_none(),
            "divergent lexical vs physical relative replace under an ancestor symlink above project_root must decline caching"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn go_gin_bookstore_example_writes_and_reuses_source_cache_with_remote_deps() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let example_dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/bookstore");
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-bookstore-cache-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let store_dir = root.join("store");
        let wt_a = root.join("checkout-a");
        let wt_b = root.join("checkout-b");
        for wt in [&wt_a, &wt_b] {
            std::fs::create_dir_all(wt.join("web/node_modules/nan"))
                .expect("mkdir web/node_modules/nan");
            for file in ["go.mod", "go.sum", "main.go", "models.go"] {
                std::fs::copy(example_dir.join(file), wt.join(file)).expect("copy bookstore file");
            }
            // Standalone header + (on Unix) dangling editor lock to verify realistic monorepo trees
            // still write and share cache entries across checkouts.
            std::fs::write(wt.join("web/node_modules/nan/nan.h"), "#define NAN_H 1\n")
                .expect("write nan.h");
            #[cfg(unix)]
            std::os::unix::fs::symlink("user@host.999", wt.join("web/.#README.md"))
                .expect("write dangling lock symlink");
        }

        let store = crate::store::Store::at(&store_dir);
        let src = GoGin::new().inputs(["."]);
        let cx_a = Cx::new(wt_a.clone());
        let cx_b = Cx::new(wt_b.clone());

        let first = src.load(&cx_a, Some(&store)).expect("load bookstore A");
        assert!(
            !first.diagnostics.iter().any(|d| d.severity == "ERROR"),
            "unexpected error diagnostics on bookstore: {:?}",
            first.diagnostics
        );
        assert!(
            !first.operations.is_empty(),
            "expected extracted bookstore operations"
        );
        assert_eq!(
            go_gin_cache_entries(&cx_a).len(),
            1,
            "bookstore with remote gin deps must write a local source cache entry"
        );
        let store_ns_dir = store_dir.join("sources").join("go-gin");
        let store_entries_after_a: Vec<_> = std::fs::read_dir(&store_ns_dir)
            .expect("read store go-gin-source dir")
            .filter_map(Result::ok)
            .collect();
        assert_eq!(
            store_entries_after_a.len(),
            1,
            "portable bookstore graph must publish one Store entry"
        );

        let second = src.load(&cx_b, Some(&store)).expect("load bookstore B");
        assert_eq!(second, first);
        assert_eq!(
            go_gin_cache_entries(&cx_b).len(),
            1,
            "checkout B must hydrate local cache from Store"
        );
        let store_entries_after_b: Vec<_> = std::fs::read_dir(&store_ns_dir)
            .expect("read store go-gin-source dir after B")
            .filter_map(Result::ok)
            .collect();
        assert_eq!(
            store_entries_after_b.len(),
            1,
            "checkout B must share checkout A's Store entry without writing a duplicate"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn go_gin_empty_directory_shadowing_overlapping_replace_invalidates_cache() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-empty-shadow-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let core = root.join("core");
        let ext = root.join("ext");
        std::fs::create_dir_all(core.join("sub")).expect("mkdir empty core/sub");
        std::fs::create_dir_all(&ext).expect("mkdir ext");
        std::fs::write(ext.join("go.mod"), "module example.org/p/sub\n\ngo 1.22\n")
            .expect("write ext go.mod");
        std::fs::write(
            ext.join("sub.go"),
            "package sub\n\nvar _ = UndefinedThing\n",
        )
        .expect("write broken ext/sub.go");
        std::fs::write(
            core.join("go.mod"),
            concat!(
                "module example.org/p\n\ngo 1.22\n\n",
                "require example.org/p/sub v0.0.0\n\n",
                "replace example.org/p/sub => ../ext\n",
            ),
        )
        .expect("write core go.mod");
        std::fs::write(
            core.join("app.go"),
            "package p\n\ntype App struct{ ID string `json:\"id\"` }\n",
        )
        .expect("write core/app.go");

        let cx = Cx::new(root.clone());
        let src = GoGin::new()
            .inputs(["core"])
            .packages(["example.org/p/..."]);
        let first = src.load(&cx, None).expect("first load with empty core/sub");
        assert!(first.diagnostics.is_empty(), "{:?}", first.diagnostics);
        assert_eq!(go_gin_cache_entries(&cx).len(), 1);

        // Removing the empty main-module `sub/` directory unshadows `example.org/p/sub => ../ext`.
        std::fs::remove_dir(core.join("sub")).expect("rmdir core/sub");
        let second = src
            .load(&cx, None)
            .expect("second load after removing empty core/sub");
        assert!(
            second
                .diagnostics
                .iter()
                .any(|d| d.code == "source.load.failed"),
            "removing empty shadowing directory must invalidate cache and expose replacement error: {:?}",
            second.diagnostics
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn go_gin_moved_non_portable_local_cache_reextracts_and_operation_span_blocks_store() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-move-local-cache-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let orig = root.join("checkout-orig");
        let moved = root.join("checkout-moved");
        std::fs::create_dir_all(orig.join("sub")).expect("mkdir sub");
        std::fs::create_dir_all(orig.join("other")).expect("mkdir other");
        std::fs::write(orig.join("go.mod"), "module example.org/p\n\ngo 1.22\n")
            .expect("write go.mod");
        std::fs::write(orig.join("sub/sub.go"), "package sub\n").expect("write sub.go");
        std::fs::write(
            orig.join("other/other.go"),
            "package other\n\ntype OtherDTO struct{ ID string `json:\"id\"` }\n",
        )
        .expect("write other.go");

        let src = GoGin::new()
            .inputs(["sub"])
            .packages(["example.org/p/other"]);
        let cx_orig = Cx::new(orig.clone());
        let g1 = src.load(&cx_orig, None).expect("load orig");
        let s1 = g1
            .schemas
            .iter()
            .find(|s| s.name == "OtherDTO")
            .expect("OtherDTO orig");
        assert!(s1.provenance.file.contains("checkout-orig"));
        assert_eq!(go_gin_cache_entries(&cx_orig).len(), 1);

        // Move the entire checkout WITH its `.gnr8/cache` intact to a new directory path.
        std::fs::rename(&orig, &moved).expect("rename checkout");
        let cx_moved = Cx::new(moved.clone());
        let g2 = src.load(&cx_moved, None).expect("load moved");
        let s2 = g2
            .schemas
            .iter()
            .find(|s| s.name == "OtherDTO")
            .expect("OtherDTO moved");
        assert!(
            s2.provenance.file.contains("checkout-moved")
                && !s2.provenance.file.contains("checkout-orig"),
            "moved local cache with non-portable provenance must not serve old checkout paths: {:?}",
            s2.provenance.file
        );

        // Also pin `graph_is_store_portable` on Operation::provenance.file.
        let mut op_graph = ApiGraph::default();
        op_graph.operations.push(crate::graph::Operation {
            id: "getItem".to_string(),
            method: "GET".to_string(),
            path: "/items".to_string(),
            handler: "getItem".to_string(),
            summary: None,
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
            provenance: crate::graph::SourceSpan {
                file: "/abs/checkout-a/routes.go".to_string(),
                start_line: 10,
                end_line: 10,
            },
        });
        assert!(
            !super::graph_is_store_portable(&op_graph, &moved, None, None),
            "absolute Operation::provenance.file must mark graph non-portable"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn go_gin_malformed_headers_and_nested_relative_pattern_dir_states() {
        for bad_src in [
            "package func\nfunc TestA() {}\n",
            "package p\nimport \"\"\nfunc TestA() {}\n",
            "package p\nimport \"bad path\"\nfunc TestA() {}\n",
            "package p\nimport func \"fmt\"\nfunc TestA() {}\n",
            "package p\nimport \"a\tb\"\nfunc TestA() {}\n",
        ] {
            assert!(
                go_test_file_header_prefix(bad_src.as_bytes()).is_none(),
                "malformed Go header must fail closed to full-file hashing: {bad_src:?}"
            );
        }

        let root = std::env::temp_dir().join(format!(
            "gnr8-go-nested-pat-dir-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        std::fs::create_dir_all(root.join("a")).expect("mkdir a");
        let pats = vec!["./a/b/...".to_string()];
        let missing =
            super::relative_pattern_dir_presence_digest(&root, &pats, &[]).expect("missing b");
        std::fs::create_dir_all(root.join("a/b")).expect("mkdir a/b");
        let as_dir = super::relative_pattern_dir_presence_digest(&root, &pats, &[]).expect("dir b");
        std::fs::remove_dir(root.join("a/b")).expect("rmdir a/b");
        std::fs::write(root.join("a/b"), "not a dir").expect("write file a/b");
        let as_file =
            super::relative_pattern_dir_presence_digest(&root, &pats, &[]).expect("file b");

        assert_ne!(missing, as_dir);
        assert_ne!(as_dir, as_file);
        assert_ne!(missing, as_file);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn go_gin_cache_bracket_rejects_concurrent_pattern_dir_change() {
        let (root, core, _used, _unused) = make_go_differential_workspace("toctou-pat-dir");
        let cx = Cx::new(root.clone());
        let extra_pats = vec![".".to_string(), "./extra/...".to_string()];
        let before = go_gin_scope_surface(&core, &cx).expect("before surface");
        let key = super::go_gin_cache_key_for_load(
            &core,
            &extra_pats,
            &[],
            &extractor("h1"),
            &cx,
            Some(&before),
        )
        .expect("initial key");
        let pre_reps =
            snapshot_external_replacement_digests(&before, &root).expect("pre rep digests");
        let loaded_modules = vec!["example.com/core".to_string()];
        let sha = |p: &std::path::Path| {
            let bytes = std::fs::read(p).expect("read");
            crate::analyze::helper::ParsedLocalFileDigest {
                path: p.to_string_lossy().into_owned(),
                sha256: super::sha256_hex(&bytes),
            }
        };
        let reported = vec![
            sha(&core.join("go.mod")),
            sha(&core.join("pkg/app.go")),
            sha(&core.join("pkg/app_test.go")),
        ];
        let pkg_dir = vec![core.join("pkg").to_string_lossy().into_owned()];

        // Creating `./extra` AFTER key derivation must fail the bracket EVEN when `before`
        // already matches the post-creation `main_digest`, isolating `after_pattern_dirs != before_pattern_dirs`.
        std::fs::create_dir_all(core.join("extra")).expect("mkdir extra");
        let before_with_extra = go_gin_scope_surface(&core, &cx).expect("surface with extra");
        let after_pat_dirs = super::relative_pattern_dir_presence_digest(&core, &extra_pats, &[])
            .expect("after pat dirs");
        assert_ne!(key.rel_pattern_dirs, after_pat_dirs);
        assert!(
            verify_go_gin_cache_bracket(
                &core,
                &cx,
                &before_with_extra,
                &key.rel_pattern_dirs,
                Some(&pre_reps),
                "example.com/core",
                &loaded_modules,
                &pkg_dir,
                &[],
                &pkg_dir,
                &[],
                &reported,
                &[],
                false,
                Some(before_with_extra.main_vendor_dir_present),
                &key.rel_pattern_dirs,
                &extra_pats,
                &[],
            )
            .is_none(),
            "stale rel_pattern_dirs must fail the bracket even when main_digest matches"
        );
        assert!(
            verify_go_gin_cache_bracket(
                &core,
                &cx,
                &before_with_extra,
                &after_pat_dirs,
                Some(&pre_reps),
                "example.com/core",
                &loaded_modules,
                &pkg_dir,
                &[],
                &pkg_dir,
                &[],
                &reported,
                &[],
                false,
                Some(before_with_extra.main_vendor_dir_present),
                &after_pat_dirs,
                &extra_pats,
                &[],
            )
            .is_some(),
            "matching rel_pattern_dirs and main_digest must pass the bracket"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn go_gin_bracket_declines_loaded_has_cgo_from_dependency() {
        let (root, core, _used, _unused) = make_go_differential_workspace("dep-loaded-cgo");
        let cx = Cx::new(root.clone());
        let surface = go_gin_scope_surface(&core, &cx).expect("surface");
        assert!(!surface.main_has_cgo);
        let pat_dirs =
            super::relative_pattern_dir_presence_digest(&core, &[], &[]).expect("pat dirs");
        let pre_reps = snapshot_external_replacement_digests(&surface, &root).expect("pre reps");
        let loaded_modules = vec!["example.com/core".to_string()];
        let sha = |p: &std::path::Path| {
            let bytes = std::fs::read(p).expect("read");
            crate::analyze::helper::ParsedLocalFileDigest {
                path: p.to_string_lossy().into_owned(),
                sha256: super::sha256_hex(&bytes),
            }
        };
        let reported = vec![
            sha(&core.join("go.mod")),
            sha(&core.join("pkg/app.go")),
            sha(&core.join("pkg/app_test.go")),
        ];
        let pkg_dir = vec![core.join("pkg").to_string_lossy().into_owned()];

        assert!(
            verify_go_gin_cache_bracket(
                &core,
                &cx,
                &surface,
                &pat_dirs,
                Some(&pre_reps),
                "example.com/core",
                &loaded_modules,
                &pkg_dir,
                &pkg_dir,
                &pkg_dir,
                &["example.com/core".to_string()],
                &reported,
                &[],
                true,
                Some(surface.main_vendor_dir_present),
                &pat_dirs,
                &[],
                &[],
            )
            .is_none(),
            "loaded_has_cgo from any non-GOROOT dependency (including GOMODCACHE) must decline caching"
        );
        assert!(
            verify_go_gin_cache_bracket(
                &core,
                &cx,
                &surface,
                &pat_dirs,
                Some(&pre_reps),
                "example.com/core",
                &loaded_modules,
                &pkg_dir,
                &pkg_dir,
                &pkg_dir,
                &["example.com/core".to_string()],
                &reported,
                &[],
                false,
                Some(surface.main_vendor_dir_present),
                &pat_dirs,
                &[],
                &[],
            )
            .is_some(),
            "pure-Go dependency closure must still pass the bracket"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn go_gin_non_portable_local_cache_rejects_gomodcache_and_goroot_changes() {
        let cx = go_module_cx("local-binding-gomodcache");
        let store = crate::store::Store::at(cx.project_root.join("store"));
        let canon_root = std::fs::canonicalize(&cx.project_root).expect("canon root");
        let mod_a = cx.project_root.join("modcache-a");
        let mod_b = cx.project_root.join("modcache-b");
        let goroot_a = cx.project_root.join("goroot-a");
        let goroot_b = cx.project_root.join("goroot-b");
        for dir in [&mod_a, &mod_b, &goroot_a, &goroot_b] {
            std::fs::create_dir_all(dir).expect("mkdir");
        }

        let binding_a = super::LocalProvenanceBinding::new(
            &canon_root,
            &goroot_a.to_string_lossy(),
            &mod_a.to_string_lossy(),
        );
        let binding_mod_b = super::LocalProvenanceBinding::new(
            &canon_root,
            &goroot_a.to_string_lossy(),
            &mod_b.to_string_lossy(),
        );
        let binding_goroot_b = super::LocalProvenanceBinding::new(
            &canon_root,
            &goroot_b.to_string_lossy(),
            &mod_a.to_string_lossy(),
        );

        let mut graph = ApiGraph::default();
        graph.schemas.push(crate::graph::Schema {
            id: "example.org/dep.Item".to_string(),
            name: "Item".to_string(),
            body: crate::graph::Type::Object(Vec::new()),
            enum_source_order: Vec::new(),
            provenance: SourceSpan {
                file: mod_a
                    .join("example.org/dep@v1.0.0/item.go")
                    .to_string_lossy()
                    .into_owned(),
                start_line: 3,
                end_line: 3,
            },
        });
        let key = "7".repeat(64);
        let empty_deps = super::ExternalRootDepsDigest::empty();
        super::save_go_gin_cache_with_replacements(
            &cx,
            &key,
            Some(&store),
            true,
            &[],
            &empty_deps,
            Some(&binding_a),
            false,
            &graph,
        );

        // Store must never receive a non-portable entry.
        assert!(
            store
                .read(crate::store::Namespace::GoGinSource, &key)
                .is_none(),
            "non-portable graph must not be published to shared Store"
        );
        // Same checkout + GOROOT + GOMODCACHE hits locally.
        assert!(
            load_go_gin_cache(&cx, &key, Some(&store), None, Some(&binding_a)).is_some(),
            "matching local binding must hit project-local cache"
        );
        // Switching GOMODCACHE or GOROOT must miss even in the same checkout.
        assert!(
            load_go_gin_cache(&cx, &key, Some(&store), None, Some(&binding_mod_b)).is_none(),
            "different GOMODCACHE must miss non-portable local cache entry"
        );
        assert!(
            load_go_gin_cache(&cx, &key, Some(&store), None, Some(&binding_goroot_b)).is_none(),
            "different GOROOT must miss non-portable local cache entry"
        );
        assert!(
            load_go_gin_cache(&cx, &key, Some(&store), None, None).is_none(),
            "missing local binding must miss non-portable local cache entry"
        );

        let _ = std::fs::remove_dir_all(&cx.project_root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_rel_dirs_distinguishes_nested_slash_from_literal_backslash() {
        let cx = go_module_cx("rel-dirs-backslash");
        std::fs::write(cx.project_root.join("app.go"), "package app\n").expect("write app.go");
        std::fs::create_dir_all(cx.project_root.join("a/sub")).expect("mkdir a/sub");
        let nested = go_gin_scope_surface(&cx.project_root, &cx).expect("nested surface");

        std::fs::remove_dir(cx.project_root.join("a/sub")).expect("rmdir a/sub");
        std::fs::create_dir_all(cx.project_root.join(r"a\sub")).expect("mkdir literal backslash");
        let literal = go_gin_scope_surface(&cx.project_root, &cx).expect("literal surface");

        assert_ne!(
            nested.main_digest, literal.main_digest,
            "nested `a/sub` and literal Unix directory `a\\sub` must not collide in rel_dirs"
        );

        let _ = std::fs::remove_dir_all(&cx.project_root);
    }

    #[test]
    fn go_gin_single_header_classifier_handles_escaped_imports_and_ignores_comments() {
        let cx = go_module_cx("header-classifier-escapes");
        // Pure-Go file with escaped import path and `"C"` inside a comment must NEVER flag cgo.
        std::fs::write(
            cx.project_root.join("pure.go"),
            "package app\n\n// \"C\"\nimport \"\\x66mt\"\n\nvar _ = fmt.Println\n",
        )
        .expect("write pure.go");
        std::fs::write(
            cx.project_root.join("tmpl.go"),
            "package {{.Name}}\n// \"C\"\n",
        )
        .expect("write tmpl.go");
        let pure_surface = go_gin_scope_surface(&cx.project_root, &cx).expect("pure surface");
        assert!(
            !pure_surface.main_has_cgo,
            "escaped pure-Go imports and comments mentioning \"C\" must not set main_has_cgo"
        );
        assert!(
            go_gin_cache_key(&cx.project_root, &[], &[], &extractor("h1"), &cx).is_some(),
            "pure-Go module with escaped non-cgo import and comment must still cache"
        );
        assert!(
            go_test_file_header_prefix(
                b"package app\n// \"C\"\nimport \"\\x66mt\"\nfunc TestOk() {}\n"
            )
            .is_some(),
            "pure-Go test with escaped non-cgo import and comment must preserve header narrowing"
        );

        // Escaped/raw/newline `"C"` imports in non-test `.go` MUST set `main_has_cgo = true`.
        for cgo_src in [
            "package app\nimport \"\\x43\"\n",
            "package app\nimport \"\\103\"\n",
            "package app\nimport \"\\u0043\"\n",
            "package app\nimport \"\\U00000043\"\n",
            "package app\nimport `C\r`\n",
            "package\napp\nimport\n\"C\"\n",
        ] {
            std::fs::write(cx.project_root.join("pure.go"), cgo_src).expect("write cgo variant");
            let surface = go_gin_scope_surface(&cx.project_root, &cx).expect("cgo surface");
            assert!(
                surface.main_has_cgo,
                "cgo import spelling must set main_has_cgo: {cgo_src:?}"
            );
            assert!(
                go_test_file_header_prefix(cgo_src.as_bytes()).is_none(),
                "cgo import spelling in test file must fail closed to full-file hash: {cgo_src:?}"
            );
        }

        // Escaped/raw `"embed"` imports in `*_test.go` must fail closed to full-file hashing.
        for embed_test in [
            "package app\nimport \"\\x65mbed\"\nfunc TestE() {}\n",
            "package app\nimport `em\rbed`\nfunc TestE() {}\n",
            "package\napp\nimport\n.\n\"embed\"\nfunc TestE() {}\n",
        ] {
            assert!(
                go_test_file_header_prefix(embed_test.as_bytes()).is_none(),
                "escaped/raw embed import in test file must fail closed: {embed_test:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&cx.project_root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_absolute_symlink_parent_replace_declines_caching_and_tracks_edits() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!(
            "gnr8-go-abs-sym-rep-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let a_sub = root.join("a/sub");
        let b_real = root.join("b/real");
        let b_sub = root.join("b/sub");
        let app = root.join("app");
        for dir in [&a_sub, &b_real, &b_sub, &app] {
            std::fs::create_dir_all(dir).expect("mkdir");
        }
        symlink(&b_real, root.join("a/via")).expect("symlink a/via -> b/real");
        std::fs::write(
            a_sub.join("go.mod"),
            "module example.org/app/dep\n\ngo 1.22\n",
        )
        .expect("write a/sub/go.mod");
        std::fs::write(
            a_sub.join("dep.go"),
            "package dep\n\ntype DepV1 struct{ ID string `json:\"id\"` }\n",
        )
        .expect("write a/sub/dep.go");
        std::fs::write(
            b_sub.join("go.mod"),
            "module example.org/app/dep\n\ngo 1.22\n",
        )
        .expect("write b/sub/go.mod");
        std::fs::write(b_sub.join("dep.go"), "package dep\n").expect("write b/sub/dep.go");

        let abs_divergent = root.join("a/via/../sub");
        std::fs::write(
            app.join("go.mod"),
            format!(
                "module example.org/app\n\ngo 1.22\n\nrequire example.org/app/dep v0.0.0\n\nreplace example.org/app/dep => {}\n",
                abs_divergent.display()
            ),
        )
        .expect("write app/go.mod");
        std::fs::write(
            app.join("app.go"),
            "package app\n\nimport \"example.org/app/dep\"\n\ntype Use struct { D dep.DepV1 `json:\"d\"` }\n",
        )
        .expect("write app/app.go");

        let cx = Cx::new(root.clone());
        assert!(
            go_gin_scope_surface(&app, &cx).is_none(),
            "absolute replace whose lexical and physical targets diverge must decline caching"
        );
        let src = GoGin::new()
            .inputs(["app"])
            .packages(["./...", "example.org/app/dep"]);
        let first = src.load(&cx, None).expect("first load");
        assert!(
            first.schemas.iter().any(|s| s.name == "DepV1"),
            "expected DepV1 schema, got {:?} (diagnostics: {:?})",
            first.schemas,
            first.diagnostics
        );
        assert!(
            go_gin_cache_entries(&cx).is_empty(),
            "divergent absolute replace must not populate local Go source cache"
        );

        std::fs::write(
            a_sub.join("dep.go"),
            "package dep\n\ntype DepV1 struct{ ID string `json:\"id\"`; Extra string `json:\"extra\"` }\n",
        )
        .expect("edit a/sub/dep.go");
        let second = src.load(&cx, None).expect("second load");
        let dep_schema = second
            .schemas
            .iter()
            .find(|s| s.name == "DepV1")
            .expect("DepV1");
        let crate::graph::Type::Object(fields) = &dep_schema.body else {
            panic!("expected object schema");
        };
        assert!(
            fields.iter().any(|f| f.json_name == "extra"),
            "editing the lexically loaded absolute replacement must never serve a stale graph"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_unix_backslash_input_and_provenance_stay_distinct() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-unix-bslash-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let nested = root.join("a/sub");
        let literal = root.join(r"a\sub");
        let store_dir = root.join("store");
        std::fs::create_dir_all(&nested).expect("mkdir a/sub");
        std::fs::create_dir_all(&literal).expect("mkdir literal a\\sub");
        std::fs::write(
            nested.join("go.mod"),
            "module example.org/app/dep\n\ngo 1.22\n",
        )
        .expect("write a/sub/go.mod");
        std::fs::write(
            nested.join("types.go"),
            "package dep\n\ntype SiblingDTO struct{ ID string `json:\"id\"` }\n",
        )
        .expect("write a/sub/types.go");
        std::fs::write(
            literal.join("go.mod"),
            concat!(
                "module example.org/app\n\ngo 1.22\n\n",
                "require example.org/app/dep v0.0.0\n\n",
                "replace example.org/app/dep => ../a/sub\n",
            ),
        )
        .expect("write literal go.mod");
        std::fs::write(
            literal.join("app.go"),
            "package app\n\nimport \"example.org/app/dep\"\n\ntype Use struct { S dep.SiblingDTO `json:\"s\"` }\n",
        )
        .expect("write literal app.go");

        let cx = Cx::new(root.clone());
        let store = crate::store::Store::at(&store_dir);

        // 1. Input keys for `a/sub` and literal `a\sub` must never collide.
        let key_nested = go_gin_cache_key(&nested, &[], &[], &extractor("h1"), &cx)
            .expect("key for nested a/sub");
        let key_literal = go_gin_cache_key(&literal, &[], &[], &extractor("h1"), &cx)
            .expect("key for literal a\\sub");
        assert_ne!(
            key_nested, key_literal,
            "Unix inputs `a/sub` and literal `a\\sub` must produce distinct cache keys"
        );

        // 2. Provenance of dependency in `a/sub` must remain absolute (non-portable) when loading
        //    the module rooted at literal `a\sub`, so it stays out of Store and gets local binding.
        let graph = GoGin::new()
            .inputs([r"a\sub"])
            .packages(["./...", "example.org/app/dep"])
            .load(&cx, Some(&store))
            .expect("load literal a\\sub");
        let sibling = graph
            .schemas
            .iter()
            .find(|s| s.name == "SiblingDTO")
            .unwrap_or_else(|| {
                panic!(
                    "expected SiblingDTO schema, got {:?} (diagnostics: {:?})",
                    graph.schemas, graph.diagnostics
                )
            });
        assert!(
            sibling.provenance.file.starts_with('/'),
            "dependency under sibling a/sub must remain absolute for root a\\sub: {:?}",
            sibling.provenance.file
        );
        assert!(
            !crate::graph::is_module_relative(&sibling.provenance.file),
            "sibling dependency provenance must not be misclassified as module-relative"
        );
        let entries = go_gin_cache_entries(&cx);
        assert_eq!(entries.len(), 1);
        let raw = std::fs::read(&entries[0]).expect("read local cache entry");
        let entry: GoGinSourceCacheEntry = serde_json::from_slice(&raw).expect("decode entry");
        assert!(
            entry.local_binding.is_some(),
            "non-portable provenance entry must record LocalProvenanceBinding"
        );
        assert!(
            store
                .read(crate::store::Namespace::GoGinSource, &entry.key)
                .is_none(),
            "non-portable provenance entry must not be published to shared Store"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn go_gin_header_classifier_accepts_tilde_imports_and_rejects_malformed_semis_and_idents() {
        // `~` is a valid Go import path character (e.g. `git.sr.ht/~owner/pkg`).
        let tilde_v1 =
            b"package app\n\nimport \"git.sr.ht/~owner/pkg\"\n\nfunc TestA() { _ = 1 }\n";
        let tilde_v2 =
            b"package app\n\nimport \"git.sr.ht/~owner/pkg\"\n\nfunc TestA() { _ = 2 }\n";
        assert_eq!(
            go_test_file_header_prefix(tilde_v1),
            go_test_file_header_prefix(tilde_v2),
            "valid tilde import path must preserve *_test.go header narrowing"
        );
        assert!(go_test_file_header_prefix(tilde_v1).is_some());

        // Valid empty group and single trailing semicolon in import group stay accepted.
        assert!(go_test_file_header_prefix(b"package app\nimport ()\nfunc TestA() {}\n").is_some());
        assert!(
            go_test_file_header_prefix(b"package app\nimport ( \"fmt\"; )\nfunc TestA() {}\n")
                .is_some()
        );
        assert!(
            go_test_file_header_prefix(b"package app; import \"fmt\"; func TestA() {}\n").is_some()
        );

        // Malformed extra/leading semicolons, invalid identifiers, and non-graphic Unicode import
        // characters (such as U+200B zero-width space or U+FEFF) must fail closed.
        for bad in [
            "package app\nimport ( ; \"fmt\" )\nfunc TestA() {}\n",
            "package app\nimport ( ; )\nfunc TestA() {}\n",
            "package app\nimport ( \"fmt\" ;; \"os\" )\nfunc TestA() {}\n",
            "package app\nimport ( \"fmt\"\n; \"os\" )\nfunc TestA() {}\n",
            "package app;; import \"fmt\"\nfunc TestA() {}\n",
            "package app\n; import \"fmt\"\nfunc TestA() {}\n",
            "package p\u{00B2}\nfunc TestA() {}\n",
            "package \u{2160}\nfunc TestA() {}\n",
            "package app\nimport _ \"example.org/\u{200b}foo\"\nfunc TestA() {}\n",
            "package app\nimport _ \"example.org/\u{feff}foo\"\nfunc TestA() {}\n",
        ] {
            assert!(
                go_test_file_header_prefix(bad.as_bytes()).is_none(),
                "malformed Go header must fail closed: {bad:?}"
            );
        }
    }

    #[test]
    fn go_gin_line_directive_stays_bound_locally_and_never_shares_across_checkouts() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-line-directive-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let checkout_a = root.join("a");
        let checkout_b = root.join("b");
        let store_dir = root.join("store");
        std::fs::create_dir_all(&checkout_a).expect("mkdir a");
        std::fs::create_dir_all(&checkout_b).expect("mkdir b");

        let prod_src = concat!(
            "package app\n\n",
            "//line ../a/generated/api.go:33\n",
            "type LineDTO struct{ ID string `json:\"id\"` }\n",
        );
        for (dir, test_body) in [(&checkout_a, "1"), (&checkout_b, "2")] {
            std::fs::write(dir.join("go.mod"), "module example.org/app\n\ngo 1.22\n")
                .expect("write go.mod");
            std::fs::write(dir.join("api.go"), prod_src).expect("write api.go");
            std::fs::write(
                dir.join("api_test.go"),
                format!("package app\n\nfunc testVal() int {{ return {test_body} }}\n"),
            )
            .expect("write api_test.go");
        }

        let store = crate::store::Store::at(&store_dir);
        let src = GoGin::new().inputs(["."]);

        let cx_a = Cx::new(checkout_a.clone());
        let g_a = src.load(&cx_a, Some(&store)).expect("load checkout a");
        let s_a = g_a
            .schemas
            .iter()
            .find(|s| s.name == "LineDTO")
            .expect("LineDTO in a");
        assert_eq!(s_a.provenance.file, "generated/api.go");
        let entries_a = go_gin_cache_entries(&cx_a);
        assert_eq!(entries_a.len(), 1);
        let raw_a = std::fs::read(&entries_a[0]).expect("read a entry");
        let entry_a: GoGinSourceCacheEntry = serde_json::from_slice(&raw_a).expect("decode a");
        assert!(
            entry_a.local_binding.is_some(),
            "//line-adjusted entry must record LocalProvenanceBinding"
        );
        assert!(
            store
                .read(crate::store::Namespace::GoGinSource, &entry_a.key)
                .is_none(),
            "//line-adjusted entry must never be published to shared Store"
        );

        let cx_b = Cx::new(checkout_b.clone());
        let g_b = src.load(&cx_b, Some(&store)).expect("load checkout b");
        let s_b = g_b
            .schemas
            .iter()
            .find(|s| s.name == "LineDTO")
            .expect("LineDTO in b");
        assert!(
            !crate::graph::is_module_relative(&s_b.provenance.file),
            "checkout b must not receive checkout a's relative provenance from Store: {:?}",
            s_b.provenance.file
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    fn make_stdlib_cgo_unused_replace_fixture(prefix: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        for sub in ["core", "unused", "bin", "gc-base", "gc-1", "gc-2", "gc-3"] {
            std::fs::create_dir_all(root.join(sub)).expect("mkdir test dir");
        }
        let root = std::fs::canonicalize(&root).expect("canonicalize root");
        let (core, unused) = (root.join("core"), root.join("unused"));
        let config_h = unused.join("config.h");
        std::fs::write(
            core.join("go.mod"),
            "module example.org/app\n\ngo 1.22\n\nreplace example.org/unused => ../unused\n",
        )
        .expect("write core go.mod");
        std::fs::write(
            core.join("api.go"),
            "package app\n\ntype PingDTO struct{ OK bool `json:\"ok\"` }\n",
        )
        .expect("write api.go");
        std::fs::write(
            unused.join("go.mod"),
            "module example.org/unused\n\ngo 1.22\n",
        )
        .expect("write unused go.mod");
        std::fs::write(&config_h, "#define CONFIG_OK 1\n").expect("write valid config.h");
        (root, core, config_h)
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_path_compiler_wrapper_declines_stale_cache_for_stdlib_cgo() {
        use std::os::unix::fs::PermissionsExt;

        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let Some((cc_name, real_cc)) = crate::analyze::helper::test_default_cc_for_host() else {
            return;
        };
        let real_cc = std::fs::canonicalize(&real_cc).expect("canonicalize system cc");
        let (root, core, config_h) =
            make_stdlib_cgo_unused_replace_fixture("gnr8-go-path-cc-wrapper");
        let bin = root.join("bin");
        let wrapper = bin.join(cc_name);
        let script = format!(
            "#!/bin/sh\nexec '{}' -include '{}' \"$@\"\n",
            real_cc.display(),
            config_h.display()
        );
        std::fs::write(&wrapper, script).expect("write cc wrapper");
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))
            .expect("chmod cc wrapper");

        let src = GoGin::new().inputs(["."]).packages([".", "runtime/cgo"]);

        // Control baseline: without the PATH wrapper, loading `.` + `runtime/cgo` MUST be
        // cacheable (`loaded_has_cgo == false`), proving the guard below is what prevents caching.
        {
            let base_cx = Cx::new(core.clone());
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("GOCACHE".to_string(), root.join("gc-base").into_os_string()),
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("1")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
            ]);
            let base = src.load(&base_cx, None).expect("baseline load");
            assert!(
                !base
                    .diagnostics
                    .iter()
                    .any(|d| d.code.starts_with("source.load.")),
                "baseline must load cleanly: {:?}",
                base.diagnostics
            );
            assert_eq!(
                go_gin_cache_entries(&base_cx).len(),
                1,
                "baseline pure-Go + stdlib runtime/cgo fixture must be cacheable"
            );
            let _ = std::fs::remove_dir_all(core.join(".gnr8"));
        }

        let sys_path = std::env::var_os("PATH").unwrap_or_default();
        let wrapper_path =
            std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&sys_path)))
                .expect("join wrapper PATH");
        let store = crate::store::Store::at(root.join("store"));
        let cx = Cx::new(core.clone());

        let run_load = |gocache: &str, target_cx: &Cx, st: Option<&crate::store::Store>| {
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("PATH".to_string(), wrapper_path.clone()),
                ("GOCACHE".to_string(), root.join(gocache).into_os_string()),
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("1")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
            ]);
            src.load(target_cx, st).expect("load under cc wrapper")
        };

        let warm = run_load("gc-1", &cx, Some(&store));
        assert!(
            !warm
                .diagnostics
                .iter()
                .any(|d| d.code.starts_with("source.load.")),
            "valid header must load cleanly: {:?}",
            warm.diagnostics
        );
        assert_eq!(
            go_gin_cache_entries(&cx).len(),
            0,
            "PATH compiler wrapper must decline caching"
        );

        std::fs::write(&config_h, "#error CONFIG_CHANGED\n").expect("mutate config.h");
        let has_load_err = |g: &crate::graph::ApiGraph| {
            g.diagnostics.iter().any(|d| d.code == "source.load.failed")
        };
        let after_failed = has_load_err(&run_load("gc-2", &cx, Some(&store)));
        let fresh_failed = has_load_err(&run_load("gc-3", &Cx::new(core), None));
        assert!(
            fresh_failed,
            "fresh load must observe #error CONFIG_CHANGED"
        );
        assert_eq!(after_failed, fresh_failed);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_gcc_compare_debug_declines_stale_cache_for_stdlib_cgo() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let Some((cc_name, _)) = crate::analyze::helper::test_default_cc_for_host() else {
            return;
        };
        if cc_name != "gcc" {
            return;
        }
        let (root, core, config_h) =
            make_stdlib_cgo_unused_replace_fixture("gnr8-go-gcc-compare-debug");
        let src = GoGin::new().inputs(["."]).packages([".", "runtime/cgo"]);

        // Control baseline: without GCC_COMPARE_DEBUG, the fixture MUST be cacheable.
        {
            let base_cx = Cx::new(core.clone());
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("GOCACHE".to_string(), root.join("gc-base").into_os_string()),
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("1")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
            ]);
            let base = src.load(&base_cx, None).expect("baseline load");
            assert!(!base
                .diagnostics
                .iter()
                .any(|d| d.code.starts_with("source.load.")));
            assert_eq!(go_gin_cache_entries(&base_cx).len(), 1);
            let _ = std::fs::remove_dir_all(core.join(".gnr8"));
        }

        let compare_debug = format!("-include{}", config_h.display());
        let store = crate::store::Store::at(root.join("store"));
        let cx = Cx::new(core.clone());

        let run_load = |gocache: &str, target_cx: &Cx, st: Option<&crate::store::Store>| {
            let _env = crate::analyze::helper::test_override_go_env(vec![
                (
                    "GCC_COMPARE_DEBUG".to_string(),
                    std::ffi::OsString::from(&compare_debug),
                ),
                ("GOCACHE".to_string(), root.join(gocache).into_os_string()),
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("1")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
            ]);
            src.load(target_cx, st)
                .expect("load under GCC_COMPARE_DEBUG")
        };

        let warm = run_load("gc-1", &cx, Some(&store));
        assert!(
            !warm
                .diagnostics
                .iter()
                .any(|d| d.code.starts_with("source.load.")),
            "valid header under GCC_COMPARE_DEBUG must load cleanly: {:?}",
            warm.diagnostics
        );
        assert_eq!(
            go_gin_cache_entries(&cx).len(),
            0,
            "GCC_COMPARE_DEBUG must decline caching"
        );

        std::fs::write(&config_h, "#error CONFIG_CHANGED\n").expect("mutate config.h");
        let has_load_err = |g: &crate::graph::ApiGraph| {
            g.diagnostics.iter().any(|d| d.code == "source.load.failed")
        };
        let after_failed = has_load_err(&run_load("gc-2", &cx, Some(&store)));
        let fresh_failed = has_load_err(&run_load("gc-3", &Cx::new(core), None));
        assert!(
            fresh_failed,
            "fresh load must observe #error CONFIG_CHANGED under GCC_COMPARE_DEBUG"
        );
        assert_eq!(after_failed, fresh_failed);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_cgo_disabled_goenv_swap_after_first_probe_matches_cold() {
        use std::os::unix::fs::PermissionsExt;

        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let Some(real_go) = crate::analyze::helper::test_find_executable_on_path("go") else {
            return;
        };
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-cgo0-goenv-swap-e2e-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        for sub in ["app", "bin"] {
            std::fs::create_dir_all(root.join(sub)).expect("mkdir");
        }
        let root = std::fs::canonicalize(&root).expect("canonicalize root");
        let (app, bin) = (root.join("app"), root.join("bin"));
        std::fs::write(app.join("go.mod"), "module example.org/app\n\ngo 1.22\n")
            .expect("write go.mod");
        std::fs::write(
            app.join("base.go"),
            "package app\n\ntype BaseDTO struct{ ID string `json:\"id\"` }\n",
        )
        .expect("write base.go");
        std::fs::write(
            app.join("preview.go"),
            "//go:build preview\n\npackage app\n\ntype PreviewDTO struct{ Flag bool `json:\"flag\"` }\n",
        )
        .expect("write preview.go");

        let (goenv, goenv_next, marker, go_wrap) = (
            root.join("go.env"),
            root.join("go.env.next"),
            root.join("swapped"),
            bin.join("go"),
        );
        let script = format!(
            "#!/bin/sh\n'{}' \"$@\"\nrc=$?\nif [ ! -f '{}' ] && [ -f '{}' ]; then : > '{}'; mv '{}' '{}'; fi\nexit $rc\n",
            real_go.display(),
            marker.display(),
            goenv_next.display(),
            marker.display(),
            goenv_next.display(),
            goenv.display(),
        );
        std::fs::write(&go_wrap, script).expect("write go wrapper");
        std::fs::set_permissions(&go_wrap, std::fs::Permissions::from_mode(0o755))
            .expect("chmod go wrapper");

        let sys_path = std::env::var_os("PATH").unwrap_or_default();
        let wrap_path =
            std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&sys_path)))
                .expect("join PATH");
        let src = GoGin::new().inputs(["."]);

        // 1. Warm cache under CGO_ENABLED=0 and empty GOENV (1 schema: BaseDTO).
        std::fs::write(&goenv, "").expect("write empty goenv");
        {
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
                ("GOENV".to_string(), goenv.clone().into_os_string()),
            ]);
            let cx = Cx::new(app.clone());
            let warm = src.load(&cx, None).expect("warm load");
            assert_eq!(warm.schemas.len(), 1);
            assert_eq!(go_gin_cache_entries(&cx).len(), 1);
        }

        // 2. Run warm-cached and cold-uncached loads with the identical GOENV transition right
        //    after the first `go env` call; both must observe PreviewDTO (2 schemas).
        let run_swapped = |clear_cache: bool| {
            if clear_cache {
                let _ = std::fs::remove_dir_all(app.join(".gnr8"));
            }
            let _ = std::fs::remove_file(&marker);
            std::fs::write(&goenv, "").expect("reset goenv");
            std::fs::write(&goenv_next, "GOFLAGS=-tags=preview\n").expect("stage next goenv");
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("PATH".to_string(), wrap_path.clone()),
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
                ("GOENV".to_string(), goenv.clone().into_os_string()),
            ]);
            src.load(&Cx::new(app.clone()), None)
                .expect("swapped goenv load")
        };

        let warm_swapped = run_swapped(false);
        let cold_swapped = run_swapped(true);
        assert_eq!(
            cold_swapped.schemas.len(),
            2,
            "cold run must see BaseDTO + PreviewDTO"
        );
        assert_eq!(
            warm_swapped.schemas.len(),
            cold_swapped.schemas.len(),
            "warm run under CGO_ENABLED=0 GOENV transition must match cold run"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn go_gin_cgo_disabled_ignores_malformed_cgo_cflags() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let _env = crate::analyze::helper::test_override_go_env(vec![
            ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
            (
                "CGO_CFLAGS".to_string(),
                std::ffi::OsString::from("'-include"),
            ),
        ]);
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-cgo0-malformed-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        std::fs::create_dir_all(root.join("app")).expect("mkdir app");
        let root = std::fs::canonicalize(&root).expect("canonicalize root");
        let mod_dir = root.join("app");
        let store_dir = root.join("store");
        std::fs::write(
            mod_dir.join("go.mod"),
            "module example.org/app\n\ngo 1.22\n",
        )
        .expect("write go.mod");
        std::fs::write(
            mod_dir.join("api.go"),
            "package app\n\ntype HealthDTO struct{ OK bool `json:\"ok\"` }\n",
        )
        .expect("write api.go");

        let store = crate::store::Store::at(&store_dir);
        let src = GoGin::new().inputs(["."]);
        let cx = Cx::new(mod_dir);
        let first = src
            .load(&cx, Some(&store))
            .expect("CGO_ENABLED=0 must ignore malformed CGO_CFLAGS");
        assert!(
            first.schemas.iter().any(|s| s.name == "HealthDTO"),
            "expected HealthDTO schema"
        );
        assert_eq!(
            go_gin_cache_entries(&cx).len(),
            1,
            "CGO_ENABLED=0 with malformed CGO_CFLAGS must remain cacheable"
        );
        let second = src
            .load(&cx, Some(&store))
            .expect("cached load under CGO_ENABLED=0 + malformed CGO_CFLAGS");
        assert_eq!(first, second);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn go_gin_non_utf8_goenv_path_preserves_extraction_cold_and_warm() {
        use std::os::unix::ffi::OsStrExt;

        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-nonutf8-goenv-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        std::fs::create_dir_all(root.join("app")).expect("mkdir app");
        let root = std::fs::canonicalize(&root).expect("canonicalize root");
        let app = root.join("app");
        let store = crate::store::Store::at(root.join("store"));
        std::fs::write(app.join("go.mod"), "module example.org/app\n\ngo 1.22\n")
            .expect("write go.mod");
        std::fs::write(app.join("app.go"), "package app\n").expect("write app.go");
        std::fs::write(
            app.join("preview.go"),
            "//go:build preview\n\npackage app\n\ntype PreviewDTO struct { Flag bool `json:\"flag\"` }\n",
        )
        .expect("write preview.go");

        let non_utf8_goenv = root.join(std::ffi::OsStr::from_bytes(b"go-\xff.env"));
        std::fs::write(&non_utf8_goenv, b"CGO_ENABLED=0\nGOFLAGS=-tags=preview\n")
            .expect("write non-utf8 goenv");

        let _env = crate::analyze::helper::test_override_go_env(vec![
            (
                "GOENV".to_string(),
                non_utf8_goenv.as_os_str().to_os_string(),
            ),
            ("GOFLAGS".to_string(), std::ffi::OsString::new()),
        ]);

        let src = GoGin::new().inputs(["."]);
        let cx = Cx::new(app);
        let cold = src
            .load(&cx, Some(&store))
            .expect("cold non-utf8 GOENV load");
        assert!(
            cold.schemas.iter().any(|s| s.name == "PreviewDTO"),
            "cold extraction under non-UTF-8 GOENV must include PreviewDTO: {:?}",
            cold.schemas
        );
        assert_eq!(cold.diagnostics.len(), 0);

        let warm = src
            .load(&cx, Some(&store))
            .expect("warm non-utf8 GOENV load");
        assert_eq!(warm, cold);

        // Editing the non-UTF-8 GOENV file to drop `-tags=preview` must invalidate and drop PreviewDTO.
        std::fs::write(&non_utf8_goenv, b"CGO_ENABLED=0\n").expect("update non-utf8 goenv");
        let after = src
            .load(&cx, Some(&store))
            .expect("updated non-utf8 GOENV load");
        assert!(
            !after.schemas.iter().any(|s| s.name == "PreviewDTO"),
            "dropping -tags=preview from non-UTF-8 GOENV must drop PreviewDTO"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn go_gin_goenv_with_changed_and_json_goflags_preserves_extraction() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-goflags-changed-json-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        std::fs::create_dir_all(root.join("app")).expect("mkdir app");
        let root = std::fs::canonicalize(&root).expect("canonicalize root");
        let app = root.join("app");
        let store = crate::store::Store::at(root.join("store"));
        std::fs::write(app.join("go.mod"), "module example.org/app\n\ngo 1.22\n")
            .expect("write go.mod");
        std::fs::write(app.join("app.go"), "package app\n").expect("write app.go");
        std::fs::write(
            app.join("preview.go"),
            "//go:build preview\n\npackage app\n\ntype PreviewDTO struct { Flag bool `json:\"flag\"` }\n",
        )
        .expect("write preview.go");

        let goenv_path = root.join("review.env");
        let src = GoGin::new().inputs(["."]);
        let cx = Cx::new(app);

        // `-changed -tags=preview`: valid for `go list`, must extract `PreviewDTO` cold and warm.
        std::fs::write(
            &goenv_path,
            "CGO_ENABLED=0\nGOFLAGS=-changed -tags=preview\n",
        )
        .expect("write review.env");
        {
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("GOENV".to_string(), goenv_path.as_os_str().to_os_string()),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
            ]);
            let cold = src.load(&cx, Some(&store)).expect("cold -changed load");
            assert!(
                cold.schemas.iter().any(|s| s.name == "PreviewDTO"),
                "GOFLAGS=-changed -tags=preview in GOENV must preserve PreviewDTO: {:?}",
                cold.schemas
            );
            assert_eq!(cold.diagnostics.len(), 0);
            let warm = src.load(&cx, Some(&store)).expect("warm -changed load");
            assert_eq!(warm, cold);
        }

        // `-json -tags=preview`: invalid for `go/packages`'s internal `go list -f`, so `GOENV`
        // must remain active and propagate Go's error instead of silently pinning `GOENV=off`.
        std::fs::write(&goenv_path, "CGO_ENABLED=0\nGOFLAGS=-json -tags=preview\n")
            .expect("write -json review.env");
        {
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("GOENV".to_string(), goenv_path.as_os_str().to_os_string()),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
            ]);
            let err = src
                .load(&cx, Some(&store))
                .expect_err("GOFLAGS=-json in GOENV must propagate go list error, not drop GOENV");
            assert!(
                err.to_string().contains("-json"),
                "expected go list -json conflict error, got: {err}"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn go_gin_non_utf8_gopackagesdriver_declines_stale_cache() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;

        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-nonutf8-driver-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        std::fs::create_dir_all(root.join("app")).expect("mkdir app");
        let root = std::fs::canonicalize(&root).expect("canonicalize root");
        let app = root.join("app");
        std::fs::write(app.join("go.mod"), "module example.org/app\n\ngo 1.22\n")
            .expect("write go.mod");
        std::fs::write(
            app.join("app.go"),
            "package app\n\ntype PreviewDTO struct { Flag bool `json:\"flag\"` }\n",
        )
        .expect("write app.go");

        let driver = root.join(std::ffi::OsStr::from_bytes(b"driver-\xff"));
        assert!(super::go_packages_driver_active_from(
            Some(driver.as_os_str()),
            None,
        ));
        std::fs::write(
            &driver,
            "#!/bin/sh\ncat >/dev/null\necho '{\"Roots\":[],\"Packages\":[]}'\n",
        )
        .expect("write driver");
        std::fs::set_permissions(&driver, std::fs::Permissions::from_mode(0o755))
            .expect("chmod driver");

        let src = GoGin::new().inputs(["."]);
        let cx = Cx::new(app);
        {
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
                (
                    "GOPACKAGESDRIVER".to_string(),
                    std::ffi::OsString::from("off"),
                ),
            ]);
            let warm = src.load(&cx, None).expect("warm load without driver");
            assert!(warm.schemas.iter().any(|s| s.name == "PreviewDTO"));
            assert_eq!(go_gin_cache_entries(&cx).len(), 1);
        }

        {
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
                (
                    "GOPACKAGESDRIVER".to_string(),
                    driver.as_os_str().to_os_string(),
                ),
            ]);
            let with_driver = src.load(&cx, None).expect("load with non-utf8 driver");
            assert_eq!(
                with_driver.schemas.len(),
                0,
                "non-UTF-8 GOPACKAGESDRIVER must bypass warm cache and invoke driver"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_gopackagesdriver_via_uncleaned_path_declines_stale_cache() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-uncleaned-driver-path-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        for sub in ["app", "drivers", "other/nested"] {
            std::fs::create_dir_all(root.join(sub)).expect("mkdir");
        }
        let root = std::fs::canonicalize(&root).expect("canonicalize root");
        let (app, drivers) = (root.join("app"), root.join("drivers"));
        let link = drivers.join("link");
        symlink(root.join("other/nested"), &link).expect("symlink");
        std::fs::write(app.join("go.mod"), "module example.org/app\n\ngo 1.22\n")
            .expect("write go.mod");
        std::fs::write(
            app.join("app.go"),
            "package app\n\ntype CacheDTO struct { ID string `json:\"id\"` }\n",
        )
        .expect("write app.go");

        let driver = drivers.join("gopackagesdriver");
        std::fs::write(
            &driver,
            "#!/bin/sh\ncat >/dev/null\necho '{\"Roots\":[],\"Packages\":[]}'\n",
        )
        .expect("write gopackagesdriver");
        std::fs::set_permissions(&driver, std::fs::Permissions::from_mode(0o755))
            .expect("chmod driver");

        let src = GoGin::new().inputs(["."]);
        let cx = Cx::new(app);
        let sys_path = std::env::var_os("PATH").unwrap_or_default();
        {
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
                ("GOPACKAGESDRIVER".to_string(), std::ffi::OsString::new()),
            ]);
            let warm = src.load(&cx, None).expect("warm baseline load");
            assert!(warm.schemas.iter().any(|s| s.name == "CacheDTO"));
            assert_eq!(go_gin_cache_entries(&cx).len(), 1);
        }

        for entry in [drivers.join("missing/.."), link.join("..")] {
            let driver_path = std::env::join_paths(
                std::iter::once(entry).chain(std::env::split_paths(&sys_path)),
            )
            .expect("join PATH");
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("PATH".to_string(), driver_path),
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
                ("GOPACKAGESDRIVER".to_string(), std::ffi::OsString::new()),
            ]);
            let warm_with_driver = src.load(&cx, None).expect("warm load with driver on PATH");
            assert_eq!(
                warm_with_driver.schemas.len(),
                0,
                "uncleaned PATH reaching gopackagesdriver must bypass warm cache"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_path_compiler_wrapper_via_uncleaned_path_declines_stale_cache() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let Some((cc_name, real_cc)) = crate::analyze::helper::test_default_cc_for_host() else {
            return;
        };
        let real_cc = std::fs::canonicalize(&real_cc).expect("canonicalize system cc");
        let (root, core, config_h) =
            make_stdlib_cgo_unused_replace_fixture("gnr8-go-uncleaned-cc-path");
        std::fs::create_dir_all(root.join("other/nested")).expect("mkdir other");
        let bin = root.join("bin");
        let link = bin.join("link");
        symlink(root.join("other/nested"), &link).expect("symlink");

        let src = GoGin::new().inputs(["."]).packages([".", "runtime/cgo"]);
        let cx = Cx::new(core);

        // 1. Pre-warm the project-local cache under clean system PATH.
        {
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("GOCACHE".to_string(), root.join("gc-base").into_os_string()),
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("1")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
            ]);
            let warm = src.load(&cx, None).expect("warm baseline load");
            assert!(!warm
                .diagnostics
                .iter()
                .any(|d| d.code.starts_with("source.load.")));
            assert_eq!(go_gin_cache_entries(&cx).len(), 1);
        }

        // 2. Install failing compiler wrapper and reach it via `missing/..` and `link/..`.
        std::fs::write(&config_h, "#error CONFIG_CHANGED\n").expect("write failing header");
        let wrapper = bin.join(cc_name);
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nexec '{}' -include '{}' \"$@\"\n",
                real_cc.display(),
                config_h.display()
            ),
        )
        .expect("write wrapper");
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))
            .expect("chmod wrapper");

        let sys_path = std::env::var_os("PATH").unwrap_or_default();
        for (entry, gocache) in [(bin.join("missing/.."), "gc-1"), (link.join(".."), "gc-2")] {
            let wrapped_path = std::env::join_paths(
                std::iter::once(entry).chain(std::env::split_paths(&sys_path)),
            )
            .expect("join PATH");
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("PATH".to_string(), wrapped_path),
                ("GOCACHE".to_string(), root.join(gocache).into_os_string()),
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("1")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
            ]);
            let loaded = src
                .load(&cx, None)
                .expect("load with uncleaned PATH wrapper");
            assert!(
                loaded
                    .diagnostics
                    .iter()
                    .any(|d| d.code == "source.load.failed"),
                "uncleaned PATH reaching {cc_name} wrapper must bypass warm cache and observe #error"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_physical_parent_dir_before_wrapper_declines_stale_cache() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let Some((cc_name, real_cc)) = crate::analyze::helper::test_default_cc_for_host() else {
            return;
        };
        let Some(real_cc_dir) = real_cc.parent() else {
            return;
        };
        let (root, core, _) = make_stdlib_cgo_unused_replace_fixture("gnr8-go-phys-parent-cc");
        let bin = root.join("bin");
        // Create `a/b/c/hop -> /` so `a/b/c/hop/../<real_cc_dir>` physically resolves to
        // `real_cc_dir` while Go's lexical `filepath.Clean` resolves to `a/b/c/<real_cc_dir>`
        // (missing) and therefore falls through to the wrapper in `bin`.
        let deep = root.join("a/b/c");
        std::fs::create_dir_all(&deep).expect("mkdir deep");
        let hop = deep.join("hop");
        symlink("/", &hop).expect("symlink to root");
        let stripped_cc_dir = real_cc_dir.strip_prefix("/").expect("absolute cc dir");
        let diverging_entry = hop.join("..").join(stripped_cc_dir);
        assert!(
            diverging_entry.join(cc_name).is_file(),
            "diverging entry must physically reach real {cc_name}"
        );
        assert!(
            !crate::analyze::helper::lexical_clean_path(&diverging_entry)
                .join(cc_name)
                .is_file(),
            "lexically cleaned diverging entry must NOT contain {cc_name}"
        );

        let src = GoGin::new().inputs(["."]).packages([".", "runtime/cgo"]);
        let cx = Cx::new(core);
        {
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("GOCACHE".to_string(), root.join("gc-base").into_os_string()),
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("1")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
            ]);
            let warm = src.load(&cx, None).expect("warm baseline");
            assert_eq!(go_gin_cache_entries(&cx).len(), 1);
            assert!(!warm
                .diagnostics
                .iter()
                .any(|d| d.code.starts_with("source.load.")));
        }

        let wrapper = bin.join(cc_name);
        std::fs::write(&wrapper, "#!/bin/sh\necho WRAPPER_HIT >&2\nexit 1\n")
            .expect("write failing wrapper");
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))
            .expect("chmod wrapper");

        let sys_path = std::env::var_os("PATH").unwrap_or_default();
        let trapped_path = std::env::join_paths(
            [diverging_entry, bin]
                .into_iter()
                .chain(std::env::split_paths(&sys_path)),
        )
        .expect("join trapped PATH");
        {
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("PATH".to_string(), trapped_path),
                ("GOCACHE".to_string(), root.join("gc-1").into_os_string()),
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("1")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
            ]);
            let loaded = src.load(&cx, None).expect("load under diverging PATH");
            assert!(
                loaded
                    .diagnostics
                    .iter()
                    .any(|d| d.code == "source.load.failed"),
                "physical match with .. must not hide later failing {cc_name} wrapper"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_empty_path_entry_declines_stale_cache_for_gopackagesdriver() {
        assert!(!super::go_packages_driver_active_from(
            None,
            Some(std::ffi::OsStr::new("")),
        ));
        assert!(super::go_packages_driver_active_from(
            None,
            Some(std::ffi::OsStr::new(":/usr/bin")),
        ));
        assert!(super::go_packages_driver_active_from(
            None,
            Some(std::ffi::OsStr::new("/usr/bin:")),
        ));

        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-empty-path-driver-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        std::fs::create_dir_all(root.join("app")).expect("mkdir app");
        let root = std::fs::canonicalize(&root).expect("canonicalize root");
        let app = root.join("app");
        std::fs::write(app.join("go.mod"), "module example.org/app\n\ngo 1.22\n")
            .expect("write go.mod");
        std::fs::write(
            app.join("app.go"),
            "package app\n\ntype PingDTO struct { OK bool `json:\"ok\"` }\n",
        )
        .expect("write app.go");

        let sys_path = std::env::var_os("PATH").unwrap_or_default();
        let mut leading_empty = std::ffi::OsString::from(":");
        leading_empty.push(&sys_path);

        let src = GoGin::new().inputs(["."]);
        let cx = Cx::new(app);
        {
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("PATH".to_string(), leading_empty),
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
                ("GOPACKAGESDRIVER".to_string(), std::ffi::OsString::new()),
            ]);
            let loaded = src.load(&cx, None).expect("load with leading empty PATH");
            assert!(loaded.schemas.iter().any(|s| s.name == "PingDTO"));
            assert_eq!(
                go_gin_cache_entries(&cx).len(),
                0,
                "empty entry in non-empty PATH must decline caching"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_path_assembler_wrapper_declines_stale_cache() {
        use std::os::unix::fs::PermissionsExt;

        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let Some((_, real_cc)) = crate::analyze::helper::test_default_cc_for_host() else {
            return;
        };
        let as_out = std::process::Command::new(&real_cc)
            .arg("-print-prog-name=as")
            .output()
            .expect("query compiler assembler");
        if !as_out.status.success() {
            return;
        }
        let as_path_str = String::from_utf8_lossy(&as_out.stdout).trim().to_string();
        let Some(as_name) = std::path::Path::new(&as_path_str)
            .file_name()
            .map(std::ffi::OsStr::to_os_string)
        else {
            return;
        };

        let (root, core, _) = make_stdlib_cgo_unused_replace_fixture("gnr8-go-path-as-wrapper");
        let bin = root.join("bin");
        let src = GoGin::new().inputs(["."]).packages([".", "runtime/cgo"]);
        let cx = Cx::new(core.clone());

        // 1. Pre-warm cache under clean system PATH.
        {
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("GOCACHE".to_string(), root.join("gc-base").into_os_string()),
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("1")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
            ]);
            let warm = src.load(&cx, None).expect("warm baseline");
            assert_eq!(go_gin_cache_entries(&cx).len(), 1);
            assert!(!warm
                .diagnostics
                .iter()
                .any(|d| d.code.starts_with("source.load.")));
        }

        // 2. Prepend a failing assembler wrapper matching the compiler's resolved assembler name
        //    and compare the pre-warmed load against an uncached control under the exact same
        //    compiler configuration (works for both GCC and Clang/integrated-assembler setups).
        let fake_as = bin.join(&as_name);
        std::fs::write(&fake_as, "#!/bin/sh\necho AS_WRAPPER_HIT >&2\nexit 1\n")
            .expect("write fake as");
        std::fs::set_permissions(&fake_as, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake as");

        let sys_path = std::env::var_os("PATH").unwrap_or_default();
        let wrapped_path =
            std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&sys_path)))
                .expect("join PATH");
        let run_wrapped = |gocache: &str| {
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("PATH".to_string(), wrapped_path.clone()),
                ("GOCACHE".to_string(), root.join(gocache).into_os_string()),
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("1")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
            ]);
            src.load(&cx, None).expect("load under failing assembler")
        };
        let has_err = |g: &crate::graph::ApiGraph| {
            g.diagnostics.iter().any(|d| d.code == "source.load.failed")
        };
        let warm_failed = has_err(&run_wrapped("gc-1"));
        let _ = std::fs::remove_dir_all(core.join(".gnr8"));
        let fresh_failed = has_err(&run_wrapped("gc-2"));
        assert_eq!(
            warm_failed,
            fresh_failed,
            "warm load under wrapped {} must match uncached load",
            as_name.to_string_lossy()
        );
        assert_eq!(
            go_gin_cache_entries(&cx).len(),
            0,
            "wrapped {} on PATH must decline caching",
            as_name.to_string_lossy()
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_divergent_go_path_declines_store_publication() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let Some(real_go) = crate::analyze::helper::test_find_executable_on_path("go") else {
            return;
        };
        let Some(real_go_dir) = real_go.parent() else {
            return;
        };
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-divergent-go-path-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        for sub in ["app", "a/b", "wrap", "store"] {
            std::fs::create_dir_all(root.join(sub)).expect("mkdir");
        }
        let root = std::fs::canonicalize(&root).expect("canonicalize root");
        let (app, wrap, store_dir) = (root.join("app"), root.join("wrap"), root.join("store"));
        std::fs::write(app.join("go.mod"), "module example.org/app\n\ngo 1.22\n")
            .expect("write go.mod");
        std::fs::write(app.join("app.go"), "package app\n").expect("write app.go");
        std::fs::write(
            app.join("preview.go"),
            "//go:build preview\n\npackage app\n\ntype PreviewDTO struct { Flag bool `json:\"flag\"` }\n",
        )
        .expect("write preview.go");

        let hop = root.join("a/b/hop");
        symlink("/", &hop).expect("symlink hop -> /");
        let stripped_go_dir = real_go_dir.strip_prefix("/").expect("abs go dir");
        let diverging_go_dir = hop.join("..").join(stripped_go_dir);

        let fake_go = wrap.join("go");
        std::fs::write(
            &fake_go,
            format!(
                "#!/bin/sh\nGOFLAGS=-tags=preview exec '{}' \"$@\"\n",
                real_go.display()
            ),
        )
        .expect("write go wrapper");
        std::fs::set_permissions(&fake_go, std::fs::Permissions::from_mode(0o755))
            .expect("chmod go wrapper");

        let sys_path = std::env::var_os("PATH").unwrap_or_default();
        let diverging_path = std::env::join_paths(
            [diverging_go_dir, wrap]
                .into_iter()
                .chain(std::env::split_paths(&sys_path)),
        )
        .expect("join PATH");
        let store = crate::store::Store::at(&store_dir);
        let src = GoGin::new().inputs(["."]);

        {
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("PATH".to_string(), diverging_path),
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
            ]);
            let cx = Cx::new(app.clone());
            let _ = src.load(&cx, Some(&store)).expect("divergent PATH load");
            assert_eq!(go_gin_cache_entries(&cx).len(), 0);
        }

        let _ = std::fs::remove_dir_all(app.join(".gnr8"));
        {
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
            ]);
            let ordinary = src
                .load(&Cx::new(app), Some(&store))
                .expect("ordinary PATH load");
            assert!(
                !ordinary.schemas.iter().any(|s| s.name == "PreviewDTO"),
                "ordinary PATH must never inherit PreviewDTO published under divergent go PATH"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_fifo_compiler_subtool_and_driver_never_hang_or_serve_stale() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let Some((cc_name, real_cc)) = crate::analyze::helper::test_default_cc_for_host() else {
            return;
        };
        let (root, core, _) = make_stdlib_cgo_unused_replace_fixture("gnr8-go-fifo-guards");
        let sys_path = std::env::var_os("PATH").unwrap_or_default();
        let make_fifo = |path: &std::path::Path| {
            let status = std::process::Command::new("mkfifo")
                .args(["-m", "755"])
                .arg(path)
                .status()
                .expect("run mkfifo");
            assert!(status.success(), "mkfifo failed for {}", path.display());
        };
        let prepend = |dir: PathBuf| {
            std::env::join_paths(std::iter::once(dir).chain(std::env::split_paths(&sys_path)))
                .expect("join PATH")
        };

        let src = GoGin::new().inputs(["."]).packages([".", "runtime/cgo"]);
        let cx = Cx::new(core.clone());

        // Case A: executable FIFO matching compiler's resolved assembler must never block on open.
        if let Ok(as_out) = std::process::Command::new(&real_cc)
            .arg("-print-prog-name=as")
            .output()
        {
            let s = String::from_utf8_lossy(&as_out.stdout).trim().to_string();
            if as_out.status.success() {
                if let Some(as_name) = std::path::Path::new(&s).file_name() {
                    let fifo_as_dir = root.join("fifo-as");
                    std::fs::create_dir_all(&fifo_as_dir).expect("mkdir fifo-as");
                    make_fifo(&fifo_as_dir.join(as_name));
                    let _env = crate::analyze::helper::test_override_go_env(vec![
                        ("PATH".to_string(), prepend(fifo_as_dir)),
                        ("GOCACHE".to_string(), root.join("gc-1").into_os_string()),
                        ("CGO_ENABLED".to_string(), std::ffi::OsString::from("1")),
                        ("GOFLAGS".to_string(), std::ffi::OsString::new()),
                    ]);
                    let _ = src.load(&cx, None);
                    assert_eq!(go_gin_cache_entries(&cx).len(), 0);
                }
            }
        }

        // Case B: pre-warm clean cache, then executable FIFO named `gcc`/`clang` must bypass it.
        let _ = std::fs::remove_dir_all(core.join(".gnr8"));
        {
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("GOCACHE".to_string(), root.join("gc-base").into_os_string()),
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("1")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
            ]);
            let _ = src.load(&cx, None).expect("warm baseline");
            assert_eq!(go_gin_cache_entries(&cx).len(), 1);
        }
        let fifo_cc_dir = root.join("fifo-cc");
        std::fs::create_dir_all(&fifo_cc_dir).expect("mkdir fifo-cc");
        make_fifo(&fifo_cc_dir.join(cc_name));
        {
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("PATH".to_string(), prepend(fifo_cc_dir)),
                ("GOCACHE".to_string(), root.join("gc-2").into_os_string()),
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("1")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
            ]);
            let loaded = src.load(&cx, None).expect("load with FIFO cc on PATH");
            assert!(
                loaded
                    .diagnostics
                    .iter()
                    .any(|d| d.code == "source.load.failed"),
                "executable FIFO named {cc_name} must bypass warm cache"
            );
        }

        // Case C: executable FIFO named `gopackagesdriver` must decline caching without opening.
        let fifo_drv_dir = root.join("fifo-drv");
        std::fs::create_dir_all(&fifo_drv_dir).expect("mkdir fifo-drv");
        make_fifo(&fifo_drv_dir.join("gopackagesdriver"));
        assert!(super::go_packages_driver_active_from(
            None,
            Some(&prepend(fifo_drv_dir)),
        ));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_wrapper_go_declines_local_and_store_cache() {
        use std::os::unix::fs::PermissionsExt;

        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let Some(real_go) = crate::analyze::helper::test_find_executable_on_path("go") else {
            return;
        };
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-wrapper-list-tag-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        for sub in ["app", "wrap", "store"] {
            std::fs::create_dir_all(root.join(sub)).expect("mkdir");
        }
        let root = std::fs::canonicalize(&root).expect("canonicalize root");
        let app = root.join("app");
        let wrap = root.join("wrap");
        let store_dir = root.join("store");

        std::fs::write(app.join("go.mod"), "module example.org/app\n\ngo 1.22\n")
            .expect("write go.mod");
        std::fs::write(
            app.join("api.go"),
            "package app\n\ntype BaseDTO struct {\n\tID string `json:\"id\"`\n}\n",
        )
        .expect("write api.go");
        std::fs::write(
            app.join("preview.go"),
            "//go:build preview\n\npackage app\n\ntype PreviewDTO struct {\n\tFlag bool `json:\"flag\"`\n}\n",
        )
        .expect("write preview.go");

        // Wrapper passes `go env` through unmodified and adds `-tags=preview` only on `go list`.
        let wrapper_go = wrap.join("go");
        std::fs::write(
            &wrapper_go,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"list\" ]; then\n  shift\n  exec '{}' list -tags=preview \"$@\"\nfi\nexec '{}' \"$@\"\n",
                real_go.display(),
                real_go.display(),
            ),
        )
        .expect("write go wrapper");
        std::fs::set_permissions(&wrapper_go, std::fs::Permissions::from_mode(0o755))
            .expect("chmod go wrapper");

        let sys_path = std::env::var_os("PATH").unwrap_or_default();
        let wrapped_path =
            std::env::join_paths(std::iter::once(wrap).chain(std::env::split_paths(&sys_path)))
                .expect("join wrapped PATH");
        let store = crate::store::Store::at(store_dir.clone());
        let cx = Cx::new(app.clone());
        let src = GoGin::new().inputs(["."]);

        {
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("PATH".to_string(), wrapped_path),
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
            ]);
            let wrapped_graph = src.load(&cx, Some(&store)).expect("wrapped load");
            assert!(
                wrapped_graph.schemas.iter().any(|s| s.id == "PreviewDTO"),
                "wrapper run must observe PreviewDTO"
            );
            assert_eq!(
                go_gin_cache_entries(&cx).len(),
                0,
                "wrapped go must not populate local cache"
            );
            assert!(
                !store_dir.join("sources").join("go-gin").exists(),
                "wrapped go must not publish to Store"
            );
        }

        // Ordinary PATH must not observe stale PreviewDTO from either local cache or Store.
        {
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("PATH".to_string(), sys_path),
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
            ]);
            let clean_graph = src.load(&cx, Some(&store)).expect("clean load");
            assert!(
                !clean_graph.schemas.iter().any(|s| s.id == "PreviewDTO"),
                "ordinary PATH must not receive stale PreviewDTO from local cache or Store"
            );
            assert_eq!(go_gin_cache_entries(&cx).len(), 1);
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_broken_shebang_go_bypasses_warm_local_and_store_cache() {
        use std::os::unix::fs::PermissionsExt;

        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-broken-shebang-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        for sub in ["app", "badbin", "store"] {
            std::fs::create_dir_all(root.join(sub)).expect("mkdir");
        }
        let root = std::fs::canonicalize(&root).expect("canonicalize root");
        let app = root.join("app");
        let badbin = root.join("badbin");
        let store_dir = root.join("store");

        std::fs::write(app.join("go.mod"), "module example.org/app\n\ngo 1.22\n")
            .expect("write go.mod");
        std::fs::write(
            app.join("api.go"),
            "package app\n\ntype BaseDTO struct {\n\tID string `json:\"id\"`\n}\n",
        )
        .expect("write api.go");

        let sys_path = std::env::var_os("PATH").unwrap_or_default();
        let store = crate::store::Store::at(store_dir.clone());
        let cx = Cx::new(app.clone());
        let src = GoGin::new().inputs(["."]);

        // 1. Warm both local cache and Store under ordinary PATH.
        {
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("PATH".to_string(), sys_path.clone()),
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
            ]);
            let warmed = src.load(&cx, Some(&store)).expect("warm baseline");
            assert!(warmed.schemas.iter().any(|s| s.id == "BaseDTO"));
            assert_eq!(go_gin_cache_entries(&cx).len(), 1);
            assert!(store_dir.join("sources").join("go-gin").exists());
        }

        // 2. Prepend an executable `go` with a nonexistent shebang interpreter.
        let bad_go = badbin.join("go");
        std::fs::write(&bad_go, "#!/nonexistent/gnr8-missing-interp\n").expect("write bad go");
        std::fs::set_permissions(&bad_go, std::fs::Permissions::from_mode(0o755))
            .expect("chmod bad go");
        let bad_path =
            std::env::join_paths(std::iter::once(badbin).chain(std::env::split_paths(&sys_path)))
                .expect("join bad PATH");

        let _env = crate::analyze::helper::test_override_go_env(vec![
            ("PATH".to_string(), bad_path),
            ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
            ("GOFLAGS".to_string(), std::ffi::OsString::new()),
        ]);
        // Warm local cache + Store must be bypassed, failing identically to fresh extraction.
        let warm_err = src
            .load(&cx, Some(&store))
            .expect_err("broken-shebang go must bypass warm local cache");
        assert!(
            matches!(warm_err, crate::CoreError::HelperExit { .. }),
            "expected HelperExit from warm local cache run, got {warm_err:?}"
        );

        // Removing local cache must still bypass warm Store.
        let _ = std::fs::remove_dir_all(app.join(".gnr8"));
        let store_err = src
            .load(&cx, Some(&store))
            .expect_err("broken-shebang go must bypass warm Store");
        assert!(
            matches!(store_err, crate::CoreError::HelperExit { .. }),
            "expected HelperExit from warm Store run, got {store_err:?}"
        );

        // Fresh uncached control matches.
        let fresh_err = src
            .load(&cx, None)
            .expect_err("broken-shebang go must fail fresh load");
        assert!(
            matches!(fresh_err, crate::CoreError::HelperExit { .. }),
            "expected HelperExit from fresh run, got {fresh_err:?}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_unused_replacement_fifo_go_mod_declines_cache_without_hanging() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-rep-fifo-gomod-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let app = root.join("app");
        let unused = root.join("unused");
        let store_dir = root.join("store");
        std::fs::create_dir_all(&app).expect("mkdir app");
        std::fs::create_dir_all(&unused).expect("mkdir unused");
        std::fs::create_dir_all(&store_dir).expect("mkdir store");
        let root = std::fs::canonicalize(&root).expect("canonicalize root");
        let app = root.join("app");
        let unused = root.join("unused");
        let store_dir = root.join("store");

        std::fs::write(
            app.join("go.mod"),
            "module example.org/app\n\ngo 1.22\n\nreplace example.org/unused => ../unused\n",
        )
        .expect("write go.mod");
        std::fs::write(
            app.join("api.go"),
            "package app\n\ntype Item struct {\n\tID string `json:\"id\"`\n}\n",
        )
        .expect("write api.go");
        let status = std::process::Command::new("mkfifo")
            .args(["-m", "644"])
            .arg(unused.join("go.mod"))
            .status()
            .expect("run mkfifo");
        assert!(status.success(), "mkfifo failed");

        let app_for_thread = app.clone();
        let store_for_thread = store_dir.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
            ]);
            let cx = Cx::new(app_for_thread);
            let store = crate::store::Store::at(store_for_thread);
            let res = GoGin::new().inputs(["."]).load(&cx, Some(&store));
            let local_entries = go_gin_cache_entries(&cx).len();
            let _ = tx.send((res, local_entries));
        });

        let (loaded, local_entries) = rx
            .recv_timeout(std::time::Duration::from_secs(15))
            .expect("unused replacement FIFO go.mod must not block GoGin::load");
        let graph = loaded.expect("load with unused replacement FIFO go.mod must succeed");
        assert!(graph.schemas.iter().any(|s| s.id == "Item"));
        assert!(!graph
            .diagnostics
            .iter()
            .any(|d| d.code.starts_with("source.load.")));
        assert_eq!(
            local_entries, 0,
            "FIFO replacement go.mod must decline local caching"
        );
        assert!(
            !store_dir.join("sources").join("go-gin").exists(),
            "FIFO replacement go.mod must decline Store publication"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_compiled_native_shim_and_real_go_do_not_collide_in_caches() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let Some(real_go) = crate::analyze::helper::test_find_executable_on_path("go") else {
            return;
        };
        let real_go = std::fs::canonicalize(&real_go).expect("canonicalize real go");
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-native-shim-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        for sub in ["app", "shimsrc", "fake-goroot/bin", "store"] {
            std::fs::create_dir_all(root.join(sub)).expect("mkdir");
        }
        let root = std::fs::canonicalize(&root).expect("canonicalize root");
        let app = root.join("app");
        let shimsrc = root.join("shimsrc");
        let fake_goroot = root.join("fake-goroot");
        let fake_go = fake_goroot.join("bin").join("go");
        let store_dir = root.join("store");

        std::fs::write(app.join("go.mod"), "module example.org/app\n\ngo 1.22\n")
            .expect("write go.mod");
        std::fs::write(
            app.join("api.go"),
            "package app\n\ntype BaseDTO struct {\n\tID string `json:\"id\"`\n}\n",
        )
        .expect("write api.go");
        std::fs::write(
            app.join("preview.go"),
            "//go:build preview\n\npackage app\n\ntype PreviewDTO struct {\n\tFlag bool `json:\"flag\"`\n}\n",
        )
        .expect("write preview.go");

        // Compile a genuine native binary shim at fake-goroot/bin/go that injects `-tags=preview`
        // only on `go list` while reporting fake-goroot for `go env GOROOT`.
        std::fs::write(
            shimsrc.join("go.mod"),
            "module example.org/goshim\n\ngo 1.22\n",
        )
        .expect("write shim go.mod");
        let shim_code = format!(
            "package main\nimport (\"os\"; \"os/exec\"; \"strings\")\nfunc main() {{\n\
             args := os.Args[1:]\nisEnv := len(args) > 0 && args[0] == \"env\"\n\
             if len(args) > 0 && args[0] == \"list\" {{ args = append([]string{{\"list\", \"-tags=preview\"}}, args[1:]...) }}\n\
             cmd := exec.Command({:?}, args...)\ncmd.Stdin, cmd.Stdout, cmd.Stderr = os.Stdin, os.Stdout, os.Stderr\n\
             if isEnv {{ env := []string{{}}; for _, e := range os.Environ() {{ if !strings.HasPrefix(e, \"GOROOT=\") {{ env = append(env, e) }} }}; cmd.Env = append(env, \"GOROOT=\"+{:?}) }}\n\
             if err := cmd.Run(); err != nil {{ if ee, ok := err.(*exec.ExitError); ok {{ os.Exit(ee.ExitCode()) }}; os.Exit(1) }}\n}}\n",
            real_go.to_string_lossy(),
            fake_goroot.to_string_lossy(),
        );
        std::fs::write(shimsrc.join("main.go"), shim_code).expect("write shim main.go");
        let build_status = std::process::Command::new(&real_go)
            .args(["build", "-o"])
            .arg(&fake_go)
            .arg(".")
            .current_dir(&shimsrc)
            .env("CGO_ENABLED", "0")
            .env("GOENV", "off")
            .status()
            .expect("build native go shim");
        assert!(build_status.success(), "building native go shim failed");

        let sys_path = std::env::var_os("PATH").unwrap_or_default();
        let shim_path = std::env::join_paths(
            std::iter::once(fake_goroot.join("bin")).chain(std::env::split_paths(&sys_path)),
        )
        .expect("join shim PATH");
        let store = crate::store::Store::at(store_dir);
        let cx = Cx::new(app.clone());
        let src = GoGin::new().inputs(["."]);

        let _env = crate::analyze::helper::test_override_go_env(vec![
            ("PATH".to_string(), shim_path),
            ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
            ("GOFLAGS".to_string(), std::ffi::OsString::new()),
        ]);
        let shim_graph = src.load(&cx, Some(&store)).expect("shim load");
        assert!(shim_graph.schemas.iter().any(|s| s.id == "PreviewDTO"));

        // Replace the native shim at the identical path with the genuine Go binary.
        std::fs::remove_file(&fake_go).expect("remove shim");
        std::os::unix::fs::symlink(&real_go, &fake_go).expect("symlink genuine go");

        // Warm local cache + Store must MISS the shim entry and return only BaseDTO.
        let warm_local = src.load(&cx, Some(&store)).expect("genuine warm local");
        assert!(
            !warm_local.schemas.iter().any(|s| s.id == "PreviewDTO"),
            "genuine Go must not receive stale PreviewDTO from local cache"
        );
        let _ = std::fs::remove_dir_all(app.join(".gnr8"));
        let warm_store = src.load(&cx, Some(&store)).expect("genuine warm store");
        assert!(
            !warm_store.schemas.iter().any(|s| s.id == "PreviewDTO"),
            "genuine Go must not receive stale PreviewDTO from Store"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
    fn go_gin_fifo_goenv_explicit_and_xdg_never_hang() {
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-fifo-goenv-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let app = root.join("app");
        let cfg_home = root.join("cfg");
        let default_go_dir = if cfg!(target_os = "macos") {
            cfg_home
                .join("Library")
                .join("Application Support")
                .join("go")
        } else {
            cfg_home.join("go")
        };
        std::fs::create_dir_all(&app).expect("mkdir app");
        std::fs::create_dir_all(&default_go_dir).expect("mkdir default go cfg dir");
        let root = std::fs::canonicalize(&root).expect("canonicalize root");
        let app = root.join("app");
        let explicit_fifo = root.join("goenv.fifo");
        let default_fifo = if cfg!(target_os = "macos") {
            root.join("cfg")
                .join("Library")
                .join("Application Support")
                .join("go")
                .join("env")
        } else {
            root.join("cfg").join("go").join("env")
        };
        std::fs::write(app.join("go.mod"), "module example.org/app\n\ngo 1.22\n")
            .expect("write go.mod");
        std::fs::write(
            app.join("api.go"),
            "package app\n\ntype Item struct {\n\tID string `json:\"id\"`\n}\n",
        )
        .expect("write api.go");
        for fifo in [&explicit_fifo, &default_fifo] {
            let status = std::process::Command::new("mkfifo")
                .args(["-m", "644"])
                .arg(fifo)
                .status()
                .expect("run mkfifo");
            assert!(status.success(), "mkfifo failed for {}", fifo.display());
        }

        let cases: Vec<(&str, Vec<(String, std::ffi::OsString)>)> = vec![
            (
                "explicit GOENV FIFO",
                vec![("GOENV".to_string(), explicit_fifo.into_os_string())],
            ),
            (
                "default config-dir GOENV FIFO",
                if cfg!(target_os = "macos") {
                    vec![
                        ("GOENV".to_string(), std::ffi::OsString::new()),
                        ("HOME".to_string(), root.join("cfg").into_os_string()),
                    ]
                } else {
                    vec![
                        ("GOENV".to_string(), std::ffi::OsString::new()),
                        (
                            "XDG_CONFIG_HOME".to_string(),
                            root.join("cfg").into_os_string(),
                        ),
                    ]
                },
            ),
        ];

        for (label, overrides) in cases {
            let app_clone = app.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
                let _env = crate::analyze::helper::test_override_go_env(overrides);
                let cx = Cx::new(app_clone);
                let _ = tx.send(GoGin::new().inputs(["."]).load(&cx, None));
            });
            let res = rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("FIFO GOENV must fail promptly without hanging");
            let err = res.expect_err("FIFO GOENV must return a typed error");
            assert!(
                matches!(err, crate::CoreError::Config { .. }),
                "{label}: expected CoreError::Config, got {err:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_invalid_gocache_and_gotmpdir_bypass_warm_local_and_store_cache() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-invalid-cache-tmp-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let app = root.join("app");
        let store_dir = root.join("store");
        std::fs::create_dir_all(&app).expect("mkdir app");
        std::fs::create_dir_all(&store_dir).expect("mkdir store");
        let root = std::fs::canonicalize(&root).expect("canonicalize root");
        let app = root.join("app");
        let store_dir = root.join("store");
        std::fs::write(app.join("go.mod"), "module example.org/app\n\ngo 1.22\n")
            .expect("write go.mod");
        std::fs::write(
            app.join("api.go"),
            "package app\n\ntype Item struct {\n\tID string `json:\"id\"`\n}\n",
        )
        .expect("write api.go");

        let store = crate::store::Store::at(store_dir.clone());
        let cx = Cx::new(app.clone());
        let src = GoGin::new().inputs(["."]);

        let warm_caches = || {
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
                ("GOTMPDIR".to_string(), std::ffi::OsString::new()),
            ]);
            let g = src.load(&cx, Some(&store)).expect("warm baseline");
            assert!(g.schemas.iter().any(|s| s.id == "Item"));
            assert_eq!(go_gin_cache_entries(&cx).len(), 1);
            assert!(store_dir.join("sources").join("go-gin").exists());
        };

        let failed_or_diag = |res: Result<crate::graph::ApiGraph, crate::CoreError>| match res {
            Err(_) => true,
            Ok(g) => g.diagnostics.iter().any(|d| d.code == "source.load.failed"),
        };

        for (label, key, val) in [
            ("GOCACHE=off", "GOCACHE", std::ffi::OsString::from("off")),
            (
                "relative GOCACHE",
                "GOCACHE",
                std::ffi::OsString::from("rel/cache"),
            ),
            (
                "nonexistent GOTMPDIR",
                "GOTMPDIR",
                root.join("missing-gotmpdir").into_os_string(),
            ),
        ] {
            warm_caches();
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
                (key.to_string(), val),
            ]);
            assert!(
                failed_or_diag(src.load(&cx, Some(&store))),
                "{label}: warm local cache must not hide failure"
            );
            let _ = std::fs::remove_dir_all(app.join(".gnr8"));
            assert!(
                failed_or_diag(src.load(&cx, Some(&store))),
                "{label}: warm Store must not hide failure"
            );
            assert!(
                failed_or_diag(src.load(&cx, None)),
                "{label}: fresh uncached control should also fail"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    fn go_gin_default_goenv_xdg_clean_symlink_and_relative_match_go() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!(
            "gnr8-go-xdg-clean-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        for sub in ["app/rel/go", "cfg/go", "valid/go", "other/deep", "other/go"] {
            std::fs::create_dir_all(root.join(sub)).expect("mkdir");
        }
        let root = std::fs::canonicalize(&root).expect("canonicalize root");
        let app = root.join("app");
        std::fs::write(app.join("go.mod"), "module example.org/app\n\ngo 1.22\n")
            .expect("write go.mod");
        std::fs::write(
            app.join("api.go"),
            "package app\n\ntype Base struct {\n\tID string `json:\"id\"`\n}\n",
        )
        .expect("write api.go");
        std::fs::write(
            app.join("preview.go"),
            "//go:build preview\n\npackage app\n\ntype Preview struct {\n\tFlag bool `json:\"flag\"`\n}\n",
        )
        .expect("write preview.go");

        let mkfifo = |p: &std::path::Path| {
            let st = std::process::Command::new("mkfifo")
                .args(["-m", "644"])
                .arg(p)
                .status()
                .expect("mkfifo");
            assert!(st.success());
        };
        // 1. XDG_CONFIG_HOME=$root/cfg/missing/.. -> Go cleans to $root/cfg/go/env (FIFO): must fail fast.
        mkfifo(&root.join("cfg/go/env"));
        let app_c = app.clone();
        let xdg_missing = root.join("cfg/missing/..");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("GOENV".to_string(), std::ffi::OsString::new()),
                ("XDG_CONFIG_HOME".to_string(), xdg_missing.into_os_string()),
            ]);
            let _ = tx.send(GoGin::new().inputs(["."]).load(&Cx::new(app_c), None));
        });
        let err = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("missing/.. XDG FIFO must not hang")
            .expect_err("missing/.. XDG FIFO must return error");
        assert!(matches!(err, crate::CoreError::Config { .. }), "{err:?}");

        // 2. Symlink + `..`: physical path is $root/other/go/env (FIFO), Go's lexical clean is
        //    $root/valid/go/env (valid settings enabling preview tag). Must succeed with both schemas!
        mkfifo(&root.join("other/go/env"));
        std::fs::write(root.join("valid/go/env"), "GOFLAGS=-tags=preview\n").expect("write env");
        symlink(root.join("other/deep"), root.join("valid/link")).expect("symlink");
        {
            let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("GOENV".to_string(), std::ffi::OsString::new()),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
                (
                    "XDG_CONFIG_HOME".to_string(),
                    root.join("valid/link/..").into_os_string(),
                ),
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
            ]);
            let g = GoGin::new()
                .inputs(["."])
                .load(&Cx::new(app.clone()), None)
                .expect("symlink/.. XDG pointing lexically to valid env must succeed");
            assert!(g.schemas.iter().any(|s| s.id == "Base"));
            assert!(g.schemas.iter().any(|s| s.id == "Preview"));
        }

        // 3. Relative XDG_CONFIG_HOME is ignored by Go: must succeed even if rel/go/env is a FIFO.
        mkfifo(&app.join("rel/go/env"));
        {
            let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("GOENV".to_string(), std::ffi::OsString::new()),
                (
                    "XDG_CONFIG_HOME".to_string(),
                    std::ffi::OsString::from("rel"),
                ),
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
            ]);
            let g = GoGin::new()
                .inputs(["."])
                .load(&Cx::new(app), None)
                .expect("relative XDG_CONFIG_HOME must be ignored cleanly");
            assert!(g.schemas.iter().any(|s| s.id == "Base"));
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    fn make_offline_gomodcache_dep_fixture(
        prefix: &str,
    ) -> (PathBuf, PathBuf, PathBuf, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let app = root.join("app");
        let modcache = root.join("modcache");
        let dep_dir = modcache.join("example.org/extdep@v1.0.0");
        let dl_dir = modcache.join("cache/download/example.org/extdep/@v");
        let store_dir = root.join("store");
        for d in [&app, &dep_dir, &dl_dir, &store_dir] {
            std::fs::create_dir_all(d).expect("mkdir");
        }
        let root = std::fs::canonicalize(&root).expect("canonicalize root");
        let app = root.join("app");
        let modcache = root.join("modcache");
        let dep_dir = modcache.join("example.org/extdep@v1.0.0");
        let dl_dir = modcache.join("cache/download/example.org/extdep/@v");
        let store_dir = root.join("store");

        let dep_mod = "module example.org/extdep\n\ngo 1.22\n";
        std::fs::write(dep_dir.join("go.mod"), dep_mod).expect("write dep go.mod");
        std::fs::write(
            dep_dir.join("dep.go"),
            "package extdep\n\ntype ExtVal string\n",
        )
        .expect("write dep.go");
        std::fs::write(dl_dir.join("v1.0.0.mod"), dep_mod).expect("write v1.0.0.mod");
        std::fs::write(
            dl_dir.join("v1.0.0.ziphash"),
            "h1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=\n",
        )
        .expect("write ziphash");
        std::fs::write(
            app.join("go.mod"),
            "module example.org/app\n\ngo 1.22\n\nrequire example.org/extdep v1.0.0\n",
        )
        .expect("write app go.mod");
        std::fs::write(
            app.join("go.sum"),
            "example.org/extdep v1.0.0 h1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=\n\
             example.org/extdep v1.0.0/go.mod h1:irWK6Wj4pF42FQq/1OpdKJtGd+w9eecZx7XxwHzxxoc=\n",
        )
        .expect("write app go.sum");
        std::fs::write(
            app.join("api.go"),
            "package app\n\nimport \"example.org/extdep\"\n\ntype Item struct {\n\tV extdep.ExtVal `json:\"v\"`\n}\n",
        )
        .expect("write api.go");
        (root, app, modcache, dep_dir, store_dir)
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_invalid_gocache_layout_and_missing_gomodcache_dep_bypass_caches() {
        use std::os::unix::fs::symlink;

        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let (root, app, modcache, dep_dir, store_dir) =
            make_offline_gomodcache_dep_fixture("gnr8-go-cache-layout-moddep");
        let store = crate::store::Store::at(store_dir.clone());
        let cx = Cx::new(app.clone());
        let src = GoGin::new().inputs(["."]);

        // Ensure the `goextract` helper binary itself is compiled once under the host GOMODCACHE
        // before pointing `GOMODCACHE` at the minimal offline scratch cache with `GOPROXY=off`.
        let _ = crate::analyze::helper::goextract_identity(&app.to_string_lossy(), Some(&store))
            .expect("prebuild goextract helper");

        let base_vars = || {
            vec![
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
                ("GOMODCACHE".to_string(), modcache.clone().into_os_string()),
                ("GOPROXY".to_string(), std::ffi::OsString::from("off")),
                ("GOSUMDB".to_string(), std::ffi::OsString::from("off")),
            ]
        };

        // Warm both local cache and Store offline via GOMODCACHE + GOPROXY=off.
        {
            let _env = crate::analyze::helper::test_override_go_env(base_vars());
            let warmed = src.load(&cx, Some(&store)).expect("warm offline dep");
            assert!(warmed.schemas.iter().any(|s| s.id == "Item"));
            assert!(!warmed
                .diagnostics
                .iter()
                .any(|d| d.code.starts_with("source.load.")));
            assert_eq!(go_gin_cache_entries(&cx).len(), 1);
            assert!(store_dir.join("sources").join("go-gin").exists());
        }

        let failed_or_diag = |res: Result<crate::graph::ApiGraph, crate::CoreError>| match res {
            Err(_) => true,
            Ok(g) => g.diagnostics.iter().any(|d| d.code == "source.load.failed"),
        };

        // Case 1: dangling symlink GOCACHE, file at GOCACHE/00, and regular-file ancestor GOMODCACHE.
        let dangling_gc = root.join("dangling-gc");
        symlink(root.join("no-such-gc-target"), &dangling_gc).expect("dangling symlink");
        let bad_shard_gc = root.join("bad-shard-gc");
        std::fs::create_dir_all(&bad_shard_gc).expect("mkdir bad-shard-gc");
        std::fs::write(bad_shard_gc.join("00"), "not a dir").expect("write 00 file");
        let file_anc = root.join("file-ancestor");
        std::fs::write(&file_anc, "regular file").expect("write file ancestor");

        for (label, extra) in [
            (
                "dangling GOCACHE",
                ("GOCACHE", dangling_gc.into_os_string()),
            ),
            (
                "file GOCACHE/00",
                ("GOCACHE", bad_shard_gc.into_os_string()),
            ),
            (
                "file-ancestor GOMODCACHE",
                ("GOMODCACHE", file_anc.join("mod").into_os_string()),
            ),
        ] {
            let mut vars = base_vars();
            vars.push((extra.0.to_string(), extra.1));
            let _env = crate::analyze::helper::test_override_go_env(vars);
            assert!(
                failed_or_diag(src.load(&cx, Some(&store))),
                "{label}: warm caches must not hide error"
            );
        }

        // Case 2: Delete required dep from the EXACT SAME GOMODCACHE path under GOPROXY=off.
        std::fs::remove_dir_all(&dep_dir).expect("remove cached dep");
        let _env = crate::analyze::helper::test_override_go_env(base_vars());
        assert!(
            failed_or_diag(src.load(&cx, Some(&store))),
            "missing GOMODCACHE dep must bypass warm local cache"
        );
        let _ = std::fs::remove_dir_all(app.join(".gnr8"));
        assert!(
            failed_or_diag(src.load(&cx, Some(&store))),
            "missing GOMODCACHE dep must bypass warm Store"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
    fn go_gin_blocking_fifo_source_inputs_fail_fast_without_hanging() {
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-fifo-sources-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        std::fs::create_dir_all(&root).expect("mkdir root");
        let root = std::fs::canonicalize(&root).expect("canonicalize root");

        for rel_fifo in [
            "go.mod",
            "go.work",
            "extra.go",
            "api_test.go",
            "vendor/modules.txt",
        ] {
            let case_dir = root.join(rel_fifo.replace(['/', '.'], "_"));
            std::fs::create_dir_all(case_dir.join("vendor")).expect("mkdir case");
            std::fs::write(
                case_dir.join("go.mod"),
                "module example.org/app\n\ngo 1.22\n",
            )
            .expect("write go.mod");
            std::fs::write(
                case_dir.join("api.go"),
                "package app\n\ntype Item struct {\n\tID string `json:\"id\"`\n}\n",
            )
            .expect("write api.go");
            let fifo_path = case_dir.join(rel_fifo);
            let _ = std::fs::remove_file(&fifo_path);
            let st = std::process::Command::new("mkfifo")
                .args(["-m", "644"])
                .arg(&fifo_path)
                .status()
                .expect("mkfifo");
            assert!(st.success(), "mkfifo failed for {rel_fifo}");

            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
                let _env = crate::analyze::helper::test_override_go_env(vec![
                    ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                    ("GOFLAGS".to_string(), std::ffi::OsString::new()),
                ]);
                let _ = tx.send(GoGin::new().inputs(["."]).load(&Cx::new(case_dir), None));
            });
            let err = rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("FIFO source input must fail fast instead of hanging")
                .expect_err("FIFO source input must return typed error");
            assert!(
                matches!(err, crate::CoreError::Config { .. }),
                "{rel_fifo}: expected CoreError::Config, got {err:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_different_goroot_stdlib_with_same_go_binary_misses_caches() {
        use std::os::unix::fs::symlink;

        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let real_goroot_out = std::process::Command::new("go")
            .args(["env", "GOROOT"])
            .output()
            .expect("go env GOROOT");
        if !real_goroot_out.status.success() {
            return;
        }
        let real_goroot = PathBuf::from(String::from_utf8_lossy(&real_goroot_out.stdout).trim());
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-diff-goroot-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let app = root.join("app");
        let store_dir = root.join("store");
        std::fs::create_dir_all(&app).expect("mkdir app");
        std::fs::create_dir_all(&store_dir).expect("mkdir store");
        let root = std::fs::canonicalize(&root).expect("canonicalize root");
        let app = root.join("app");
        let store_dir = root.join("store");

        let make_goroot = |name: &str, typ: &str| {
            let gr = root.join(name);
            std::fs::create_dir_all(gr.join("bin")).expect("mkdir bin");
            std::fs::create_dir_all(gr.join("src/gnr8stdtest")).expect("mkdir stdpkg");
            symlink(real_goroot.join("bin/go"), gr.join("bin/go")).expect("symlink go");
            symlink(real_goroot.join("pkg"), gr.join("pkg")).expect("symlink pkg");
            for entry in std::fs::read_dir(real_goroot.join("src")).expect("read real src") {
                let entry = entry.expect("src entry");
                symlink(entry.path(), gr.join("src").join(entry.file_name())).expect("symlink src");
            }
            std::fs::write(
                gr.join("src/gnr8stdtest/t.go"),
                format!("package gnr8stdtest\n\ntype Val = {typ}\n"),
            )
            .expect("write t.go");
            gr
        };
        let gr_a = make_goroot("gr-a", "string");
        let gr_b = make_goroot("gr-b", "bool");

        std::fs::write(app.join("go.mod"), "module example.org/app\n\ngo 1.22\n")
            .expect("write go.mod");
        std::fs::write(
            app.join("api.go"),
            "package app\n\nimport \"gnr8stdtest\"\n\ntype Item struct {\n\tV gnr8stdtest.Val `json:\"v\"`\n}\n",
        )
        .expect("write api.go");

        let sys_path = std::env::var_os("PATH").unwrap_or_default();
        let store = crate::store::Store::at(store_dir.clone());
        let cx = Cx::new(app.clone());
        let src = GoGin::new().inputs(["."]);

        let load_with = |gr: &std::path::Path| {
            let path = std::env::join_paths(
                std::iter::once(gr.join("bin")).chain(std::env::split_paths(&sys_path)),
            )
            .expect("join PATH");
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("PATH".to_string(), path),
                ("GOROOT".to_string(), gr.as_os_str().to_os_string()),
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
            ]);
            src.load(&cx, Some(&store)).expect("load under goroot")
        };

        let first = load_with(&gr_a);
        assert!(serde_json::to_string(&first)
            .unwrap()
            .contains("\"string\""));
        assert_eq!(go_gin_cache_entries(&cx).len(), 1);
        assert!(store_dir.join("sources").join("go-gin").exists());

        // Switching GOROOT (identical go binary bytes, different stdlib type) must miss both caches.
        let warm_local = load_with(&gr_b);
        assert!(
            serde_json::to_string(&warm_local)
                .unwrap()
                .contains("\"bool\""),
            "different GOROOT stdlib must miss warm local cache"
        );
        let _ = std::fs::remove_dir_all(app.join(".gnr8"));
        let warm_store = load_with(&gr_b);
        assert!(
            serde_json::to_string(&warm_store)
                .unwrap()
                .contains("\"bool\""),
            "different GOROOT stdlib must miss warm Store"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn go_gin_sha256_vectors_match_fips_180_4() {
        assert_eq!(
            super::sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            super::sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let msg = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        let expected = "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1";
        assert_eq!(super::sha256_hex(msg), expected);
        let mut inc = super::Sha256::new();
        for chunk in msg.chunks(7) {
            inc.update(chunk);
        }
        assert_eq!(inc.finalize_hex(), expected);
        // Exercise the exact 56-byte (two-block pad) and 64-byte (exact block) boundaries.
        let mut h56 = super::Sha256::new();
        h56.update(&[b'a'; 56]);
        assert_eq!(
            h56.finalize_hex(),
            "b35439a4ac6f0948b6d6f9e3c6af0f5f590ce20f1bde7090ef7970686ec6738a"
        );
        let mut h64 = super::Sha256::new();
        h64.update(&[b'a'; 64]);
        assert_eq!(
            h64.finalize_hex(),
            "ffe054fe7ae0cb6dc65c3af9b61d5209f439851db43d0ba5997337df154668eb"
        );
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_external_deps_bracket_rejects_post_extraction_dep_mutation() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let (root, app, modcache, dep_dir, store_dir) =
            make_offline_gomodcache_dep_fixture("gnr8-go-ext-bracket");
        let store = crate::store::Store::at(store_dir.clone());
        let cx = Cx::new(app.clone());
        let _ = crate::analyze::helper::goextract_identity(&app.to_string_lossy(), Some(&store))
            .expect("prebuild goextract helper");

        let _env = crate::analyze::helper::test_override_go_env(vec![
            ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
            ("GOFLAGS".to_string(), std::ffi::OsString::new()),
            ("GOMODCACHE".to_string(), modcache.clone().into_os_string()),
            ("GOPROXY".to_string(), std::ffi::OsString::from("off")),
            ("GOSUMDB".to_string(), std::ffi::OsString::from("off")),
        ]);
        let target = app.to_string_lossy().into_owned();
        let extractor =
            crate::analyze::helper::goextract_identity(&target, Some(&store)).expect("identity");
        let surface = go_gin_scope_surface(&app, &cx).expect("surface");
        let key = super::go_gin_cache_key_for_load(&app, &[], &[], &extractor, &cx, Some(&surface))
            .expect("cache key");
        let local_binding = super::LocalProvenanceBinding::new(
            &surface.canon_project_root,
            extractor.goroot(),
            extractor.gomodcache(),
        );
        let loaded =
            crate::analyze::build_go_graph_with_package_scopes(&target, &extractor, &[], &[])
                .expect("extract");
        assert_ne!(loaded.loaded_external_deps_digest, "");

        // Before mutating dep.go, Rust's external-deps digest matches Go's byte-for-byte.
        let matching = super::compute_external_root_deps_digest(
            extractor.goroot(),
            &loaded.loaded_goroot_rel_dirs,
            extractor.gomodcache(),
            &loaded.loaded_gomodcache_rel_dirs,
            &loaded.loaded_gomodcache_meta_rel_paths,
            &loaded.loaded_package_paths,
            &loaded.loaded_gomodcache_shadow_rel_paths,
        )
        .expect("matching digest");
        assert_eq!(matching.digest, loaded.loaded_external_deps_digest);

        // Mutate the external dependency immediately after `goextract` exits, before commit.
        std::fs::write(
            dep_dir.join("dep.go"),
            "package extdep\n\ntype ExtVal bool\n",
        )
        .expect("mutate dep.go");
        super::commit_go_gin_cache(
            &app,
            &cx,
            Some(&store),
            &surface,
            &key,
            Some(&std::collections::HashMap::new()),
            &extractor,
            Some(&local_binding),
            &loaded,
            &[],
            &[],
        );
        assert!(
            go_gin_cache_entries(&cx).is_empty(),
            "post-extraction external dep mutation must not poison local cache"
        );
        assert!(
            store
                .read(crate::store::Namespace::GoGinSource, &key.key)
                .is_none(),
            "post-extraction external dep mutation must not poison Store"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_gomodcache_download_metadata_mutations_bypass_caches() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let (root, app, modcache, _dep_dir, store_dir) =
            make_offline_gomodcache_dep_fixture("gnr8-go-modmeta");
        let store = crate::store::Store::at(store_dir.clone());
        let cx = Cx::new(app.clone());
        let src = GoGin::new().inputs(["."]);
        let _ = crate::analyze::helper::goextract_identity(&app.to_string_lossy(), Some(&store))
            .expect("prebuild goextract helper");

        let _env = crate::analyze::helper::test_override_go_env(vec![
            ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
            ("GOFLAGS".to_string(), std::ffi::OsString::new()),
            ("GOMODCACHE".to_string(), modcache.clone().into_os_string()),
            ("GOPROXY".to_string(), std::ffi::OsString::from("off")),
            ("GOSUMDB".to_string(), std::ffi::OsString::from("off")),
        ]);
        let warmed = src.load(&cx, Some(&store)).expect("warm offline dep");
        assert!(warmed.schemas.iter().any(|s| s.id == "Item"));
        assert_eq!(go_gin_cache_entries(&cx).len(), 1);
        assert!(store_dir.join("sources").join("go-gin").exists());

        let dl = modcache.join("cache/download/example.org/extdep/@v");
        let mod_file = dl.join("v1.0.0.mod");
        let ziphash_file = dl.join("v1.0.0.ziphash");
        let partial_file = dl.join("v1.0.0.partial");
        let orig_mod = std::fs::read(&mod_file).expect("read mod");
        let orig_ziphash = std::fs::read(&ziphash_file).expect("read ziphash");
        let local_cache_bytes = std::fs::read(&go_gin_cache_entries(&cx)[0]).expect("read local");
        let local_cache_file = go_gin_cache_entries(&cx)[0].clone();

        let assert_both_caches_miss = |label: &str| {
            let check = |res: Result<crate::graph::ApiGraph, crate::CoreError>| match res {
                Err(_) => true,
                Ok(g) => g.diagnostics.iter().any(|d| d.code == "source.load.failed"),
            };
            std::fs::create_dir_all(local_cache_file.parent().expect("parent")).expect("mkdir");
            std::fs::write(&local_cache_file, &local_cache_bytes).expect("restore local");
            assert!(
                check(src.load(&cx, Some(&store))),
                "{label}: must bypass warm local cache"
            );
            let _ = std::fs::remove_dir_all(app.join(".gnr8"));
            assert!(
                check(src.load(&cx, Some(&store))),
                "{label}: must bypass warm Store"
            );
        };

        std::fs::remove_file(&mod_file).expect("rm .mod");
        assert_both_caches_miss("missing .mod");
        std::fs::write(&mod_file, "module example.org/extdep\n\ngo 1.23\n").expect("corrupt .mod");
        assert_both_caches_miss("corrupted .mod");
        std::fs::write(&mod_file, &orig_mod).expect("restore .mod");

        std::fs::remove_file(&ziphash_file).expect("rm .ziphash");
        assert_both_caches_miss("missing .ziphash");
        std::fs::write(
            &ziphash_file,
            "h1:BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB=\n",
        )
        .expect("corrupt .ziphash");
        assert_both_caches_miss("corrupted .ziphash");
        std::fs::write(&ziphash_file, &orig_ziphash).expect("restore .ziphash");

        std::fs::write(&partial_file, "").expect("create .partial");
        assert_both_caches_miss("present .partial");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_parent_dir_gocache_gotmpdir_and_gomodcache_bypass_caches() {
        use std::os::unix::fs::symlink;

        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let (root, app, modcache, _dep_dir, store_dir) =
            make_offline_gomodcache_dep_fixture("gnr8-go-dotdot-cache");
        let store = crate::store::Store::at(store_dir.clone());
        let cx = Cx::new(app.clone());
        let src = GoGin::new().inputs(["."]);
        let _ = crate::analyze::helper::goextract_identity(&app.to_string_lossy(), Some(&store))
            .expect("prebuild goextract helper");

        let base_vars = || {
            vec![
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
                ("GOMODCACHE".to_string(), modcache.clone().into_os_string()),
                ("GOPROXY".to_string(), std::ffi::OsString::from("off")),
                ("GOSUMDB".to_string(), std::ffi::OsString::from("off")),
            ]
        };
        {
            let _env = crate::analyze::helper::test_override_go_env(base_vars());
            let warmed = src.load(&cx, Some(&store)).expect("warm");
            assert!(warmed.schemas.iter().any(|s| s.id == "Item"));
            assert_eq!(go_gin_cache_entries(&cx).len(), 1);
            assert!(store_dir.join("sources").join("go-gin").exists());
        }

        // `gc/00` is a regular file so Go fails to open GOCACHE after cleaning `gc/link/..` or `gc/missing/..`.
        let gc = root.join("gc");
        let other = root.join("other/sub");
        std::fs::create_dir_all(&gc).expect("mkdir gc");
        std::fs::create_dir_all(&other).expect("mkdir other");
        std::fs::write(gc.join("00"), "not a dir").expect("write gc/00");
        symlink(&other, gc.join("link")).expect("symlink gc/link");

        for (label, var, val) in [
            ("symlink parent GOCACHE", "GOCACHE", gc.join("link/..")),
            ("missing parent GOCACHE", "GOCACHE", gc.join("missing/..")),
            ("parent GOTMPDIR", "GOTMPDIR", root.join("missing/..")),
        ] {
            let mut vars = base_vars();
            vars.push((var.to_string(), val.into_os_string()));
            let _env = crate::analyze::helper::test_override_go_env(vars);
            let res = src.load(&cx, Some(&store));
            let failed = match res {
                Err(_) => true,
                Ok(g) => g.diagnostics.iter().any(|d| d.code == "source.load.failed"),
            };
            assert!(failed, "{label}: must bypass warm local cache");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    fn mkfifo_at(path: &std::path::Path) {
        let _ = std::fs::remove_file(path);
        let st = std::process::Command::new("mkfifo")
            .args(["-m", "644"])
            .arg(path)
            .status()
            .expect("mkfifo");
        assert!(st.success(), "mkfifo failed for {}", path.display());
    }

    #[cfg(unix)]
    fn make_symlinked_fake_goroot(root: &std::path::Path, name: &str) -> Option<PathBuf> {
        use std::os::unix::fs::symlink;
        let out = std::process::Command::new("go")
            .args(["env", "GOROOT"])
            .output()
            .expect("go env GOROOT");
        if !out.status.success() {
            return None;
        }
        let real_goroot = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
        let gr = root.join(name);
        std::fs::create_dir_all(gr.join("bin")).expect("mkdir bin");
        std::fs::create_dir_all(gr.join("src")).expect("mkdir src");
        symlink(real_goroot.join("bin/go"), gr.join("bin/go")).expect("symlink go");
        symlink(real_goroot.join("pkg"), gr.join("pkg")).expect("symlink pkg");
        if real_goroot.join("go.env").exists() {
            symlink(real_goroot.join("go.env"), gr.join("go.env")).expect("symlink go.env");
        }
        for entry in std::fs::read_dir(real_goroot.join("src")).expect("read real src") {
            let entry = entry.expect("entry");
            symlink(entry.path(), gr.join("src").join(entry.file_name())).expect("symlink src");
        }
        Some(gr)
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
    fn go_gin_fifo_in_goenv_selected_gowork_and_goroot_go_env_fail_fast() {
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-goenv-indirect-fifo-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let app = root.join("app");
        std::fs::create_dir_all(&app).expect("mkdir app");
        let root = std::fs::canonicalize(&root).expect("canonicalize root");
        let app = root.join("app");
        let Some(fake_goroot_fifo) = make_symlinked_fake_goroot(&root, "goroot-fifo") else {
            let _ = std::fs::remove_dir_all(&root);
            return;
        };
        // Replace the `bin/go` symlink with a real copy in this fixture so Go's implicit
        // `PATH`-based `GOROOT` discovery (when `GOROOT=""`) resolves `fake_goroot_fifo` instead
        // of following the symlink back to the system GOROOT.
        let real_go_target =
            std::fs::read_link(fake_goroot_fifo.join("bin/go")).expect("read go symlink");
        std::fs::remove_file(fake_goroot_fifo.join("bin/go")).expect("rm go symlink");
        std::fs::copy(&real_go_target, fake_goroot_fifo.join("bin/go")).expect("copy go");
        std::fs::write(app.join("go.mod"), "module example.org/app\n\ngo 1.22\n").expect("go.mod");
        std::fs::write(app.join("api.go"), "package app\n\ntype Item struct{}\n").expect("api.go");

        let fifo_gowork = root.join("gowork.fifo");
        mkfifo_at(&fifo_gowork);
        mkfifo_at(&fake_goroot_fifo.join("go.env"));

        let goenv_gowork = root.join("goenv-gowork");
        std::fs::write(&goenv_gowork, format!("GOWORK={}\n", fifo_gowork.display())).expect("gw");
        let goenv_goroot = root.join("goenv-goroot");
        std::fs::write(
            &goenv_goroot,
            format!("GOROOT={}\n", fake_goroot_fifo.display()),
        )
        .expect("gr");
        let fake_goroot_gw = root.join("goroot-gw");
        std::fs::create_dir_all(&fake_goroot_gw).expect("mkdir goroot-gw");
        std::fs::write(
            fake_goroot_gw.join("go.env"),
            format!("GOWORK={}\n", fifo_gowork.display()),
        )
        .expect("go.env");

        let sys_path = std::env::var_os("PATH").unwrap_or_default();
        let implicit_path = std::env::join_paths(
            std::iter::once(fake_goroot_fifo.join("bin")).chain(std::env::split_paths(&sys_path)),
        )
        .expect("join PATH");

        let cases: Vec<(&str, Vec<(String, std::ffi::OsString)>)> = vec![
            (
                "GOENV->GOWORK FIFO",
                vec![("GOENV".to_string(), goenv_gowork.into_os_string())],
            ),
            (
                "GOENV->GOROOT/go.env FIFO",
                vec![("GOENV".to_string(), goenv_goroot.into_os_string())],
            ),
            (
                "implicit PATH GOROOT/go.env FIFO",
                vec![
                    ("GOENV".to_string(), std::ffi::OsString::from("off")),
                    ("GOROOT".to_string(), std::ffi::OsString::new()),
                    ("PATH".to_string(), implicit_path),
                ],
            ),
            (
                "GOROOT/go.env->GOWORK FIFO",
                vec![
                    ("GOENV".to_string(), std::ffi::OsString::from("off")),
                    ("GOROOT".to_string(), fake_goroot_gw.into_os_string()),
                ],
            ),
        ];

        for (label, vars) in cases {
            let app_c = app.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _env = crate::analyze::helper::test_override_go_env(vars);
                let _ = tx.send(GoGin::new().inputs(["."]).load(&Cx::new(app_c), None));
            });
            let err = rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("FIFO indirect Go config must fail fast")
                .expect_err("FIFO indirect Go config must return error");
            assert!(
                matches!(err, crate::CoreError::Config { .. }),
                "{label}: expected CoreError::Config, got {err:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_goroot_test_file_and_shadowing_package_bypass_caches() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-goroot-shadow-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let (app, rep, store_dir) = (
            root.join("app"),
            root.join("localshadow"),
            root.join("store"),
        );
        for d in [&app, &rep, &store_dir] {
            std::fs::create_dir_all(d).expect("mkdir");
        }
        let root = std::fs::canonicalize(&root).expect("canonicalize root");
        let (app, rep, store_dir) = (
            root.join("app"),
            root.join("localshadow"),
            root.join("store"),
        );
        let Some(gr) = make_symlinked_fake_goroot(&root, "goroot") else {
            let _ = std::fs::remove_dir_all(&root);
            return;
        };
        std::fs::create_dir_all(gr.join("src/gnr8std")).expect("mkdir gnr8std");
        std::fs::write(
            gr.join("src/gnr8std/t.go"),
            "package gnr8std\n\ntype Val = string\n",
        )
        .expect("gnr8std");
        std::fs::write(rep.join("go.mod"), "module localshadow\n\ngo 1.22\n").expect("rep mod");
        std::fs::write(
            rep.join("s.go"),
            "package localshadow\n\ntype ShadowVal = string\n",
        )
        .expect("rep s.go");
        std::fs::write(
            app.join("go.mod"),
            "module example.org/app\n\ngo 1.22\n\nrequire localshadow v0.0.0\nreplace localshadow => ../localshadow\n",
        )
        .expect("app mod");
        std::fs::write(
            app.join("api.go"),
            "package app\n\nimport (\n\t\"gnr8std\"\n\t\"localshadow\"\n)\n\ntype Item struct {\n\tA gnr8std.Val `json:\"a\"`\n\tB localshadow.ShadowVal `json:\"b\"`\n}\n",
        )
        .expect("app api.go");

        let sys_path = std::env::var_os("PATH").unwrap_or_default();
        let path = std::env::join_paths(
            std::iter::once(gr.join("bin")).chain(std::env::split_paths(&sys_path)),
        )
        .expect("join PATH");
        let store = crate::store::Store::at(store_dir);
        let cx = Cx::new(app.clone());
        let src = GoGin::new().inputs(["."]);
        let _env = crate::analyze::helper::test_override_go_env(vec![
            ("PATH".to_string(), path),
            ("GOROOT".to_string(), gr.as_os_str().to_os_string()),
            ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
            ("GOFLAGS".to_string(), std::ffi::OsString::new()),
        ]);

        let warmed = src.load(&cx, Some(&store)).expect("warm");
        assert_eq!(warmed.diagnostics.len(), 0);
        let local_file = go_gin_cache_entries(&cx)[0].clone();
        let local_bytes = std::fs::read(&local_file).expect("read local");

        let bad_test = gr.join("src/gnr8std/conflict_test.go");
        std::fs::write(&bad_test, "package conflict\n").expect("write conflict_test.go");
        let local_a = src.load(&cx, Some(&store)).expect("load A local");
        assert!(local_a
            .diagnostics
            .iter()
            .any(|d| d.code == "source.load.failed"));
        let _ = std::fs::remove_dir_all(app.join(".gnr8"));
        let store_a = src.load(&cx, Some(&store)).expect("load A store");
        assert!(store_a
            .diagnostics
            .iter()
            .any(|d| d.code == "source.load.failed"));
        std::fs::remove_file(&bad_test).expect("rm conflict_test.go");

        std::fs::create_dir_all(local_file.parent().expect("parent")).expect("mkdir");
        std::fs::write(&local_file, &local_bytes).expect("restore local");
        std::fs::create_dir_all(gr.join("src/localshadow")).expect("mkdir shadow");
        std::fs::write(
            gr.join("src/localshadow/s.go"),
            "package localshadow\n\ntype ShadowVal = bool\n",
        )
        .expect("write shadow");
        let local_b = src.load(&cx, Some(&store)).expect("load B local");
        assert!(local_b
            .diagnostics
            .iter()
            .any(|d| d.code == "source.load.failed"));
        let _ = std::fs::remove_dir_all(app.join(".gnr8"));
        let store_b = src.load(&cx, Some(&store)).expect("load B store");
        assert!(store_b
            .diagnostics
            .iter()
            .any(|d| d.code == "source.load.failed"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn go_gin_v7_entry_missing_external_root_deps_is_invalid_and_discarded() {
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-v7-required-extdeps-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let app = root.join("app");
        let store_dir = root.join("store");
        std::fs::create_dir_all(&app).expect("mkdir app");
        std::fs::create_dir_all(&store_dir).expect("mkdir store");
        let cx = Cx::new(app);
        let store = crate::store::Store::at(store_dir);
        let key = "a".repeat(64);

        save_go_gin_cache(&cx, &key, Some(&store), &ApiGraph::default());
        let local_path = super::go_gin_cache_path(&cx, &key);
        assert!(local_path.is_file());
        assert!(store
            .read(crate::store::Namespace::GoGinSource, &key)
            .is_some());

        // Strip `external_root_deps` from the v7 entry in both local cache and Store.
        let mut val: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&local_path).expect("read")).expect("json");
        val.as_object_mut()
            .expect("obj")
            .remove("external_root_deps");
        let stripped = serde_json::to_vec(&val).expect("serialize");
        std::fs::write(&local_path, &stripped).expect("write stripped local");
        store.publish(crate::store::Namespace::GoGinSource, &key, &stripped);

        assert!(
            load_go_gin_cache(&cx, &key, Some(&store), None, None).is_none(),
            "v7 entry without external_root_deps must be treated as invalid"
        );
        assert!(
            !local_path.exists(),
            "invalid stripped local cache entry must be discarded"
        );
        assert!(
            store
                .read(crate::store::Namespace::GoGinSource, &key)
                .is_none(),
            "invalid stripped Store entry must be discarded"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    fn make_overlapping_remote_parent_fixture(
    ) -> (PathBuf, PathBuf, PathBuf, PathBuf, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-overlap-remote-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        std::fs::create_dir_all(&root).expect("mkdir root");
        let root = std::fs::canonicalize(&root).expect("canon");
        let (app, modcache, store_dir) =
            (root.join("app"), root.join("modcache"), root.join("store"));
        let parent_dir = modcache.join("example.org/parent@v1.0.0");
        let child_dir = modcache.join("example.org/parent/child@v1.0.0");
        let dl_parent = modcache.join("cache/download/example.org/parent/@v");
        let dl_child = modcache.join("cache/download/example.org/parent/child/@v");
        for d in [
            &app,
            &parent_dir,
            &child_dir,
            &dl_parent,
            &dl_child,
            &store_dir,
        ] {
            std::fs::create_dir_all(d).expect("mkdir");
        }
        let zh = "h1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
        for (mod_name, mdir, dl) in [
            ("example.org/parent", &parent_dir, &dl_parent),
            ("example.org/parent/child", &child_dir, &dl_child),
        ] {
            let m = format!("module {mod_name}\n\ngo 1.22\n");
            std::fs::write(mdir.join("go.mod"), &m).expect("mod");
            std::fs::write(dl.join("v1.0.0.mod"), &m).expect("dl mod");
            std::fs::write(dl.join("v1.0.0.ziphash"), format!("{zh}\n")).expect("dl zh");
        }
        std::fs::write(child_dir.join("c.go"), "package child\n\ntype V string\n").expect("c.go");
        std::fs::write(
            app.join("go.mod"),
            "module example.org/app\n\ngo 1.22\n\nrequire (\n\texample.org/parent v1.0.0\n\texample.org/parent/child v1.0.0\n)\n",
        )
        .expect("app mod");
        std::fs::write(
            app.join("go.sum"),
            format!(
                "example.org/parent v1.0.0 {zh}\n\
                 example.org/parent v1.0.0/go.mod h1:3OzEmsbZhD8lUY+1vP9TmXCCdPJEa5zgXMdgZL5ItPk=\n\
                 example.org/parent/child v1.0.0 {zh}\n\
                 example.org/parent/child v1.0.0/go.mod h1:kkVlaDMuVmVNIKqrbJPf/NN19ckewSZtV6tZrBVXqHY=\n"
            ),
        )
        .expect("app sum");
        std::fs::write(
            app.join("api.go"),
            "package app\n\nimport \"example.org/parent/child\"\n\ntype Item struct{ V child.V `json:\"v\"` }\n",
        )
        .expect("api.go");
        (root, app, modcache, parent_dir, dl_parent, store_dir)
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_overlapping_remote_parent_module_ambiguous_and_missing_ziphash_bypass_caches() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let (root, app, modcache, parent_dir, dl_parent, store_dir) =
            make_overlapping_remote_parent_fixture();

        let store = crate::store::Store::at(store_dir);
        let cx = Cx::new(app.clone());
        let src = GoGin::new().inputs(["."]);
        let _ = crate::analyze::helper::goextract_identity(&app.to_string_lossy(), Some(&store))
            .expect("prebuild helper");
        let base_vars = |gc_name: &str| {
            vec![
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
                ("GOMODCACHE".to_string(), modcache.clone().into_os_string()),
                ("GOCACHE".to_string(), root.join(gc_name).into_os_string()),
                ("GOPROXY".to_string(), std::ffi::OsString::from("off")),
                ("GOSUMDB".to_string(), std::ffi::OsString::from("off")),
            ]
        };
        let warm_snapshot = |gc_name: &str| {
            let _env = crate::analyze::helper::test_override_go_env(base_vars(gc_name));
            let _ = std::fs::remove_dir_all(app.join(".gnr8"));
            let warmed = src.load(&cx, Some(&store)).expect("warm");
            assert_eq!(warmed.diagnostics.len(), 0);
            let f = go_gin_cache_entries(&cx)[0].clone();
            let b = std::fs::read(&f).expect("read local");
            (f, b)
        };
        let check_miss = |file: &std::path::Path, bytes: &[u8], label: &str, gc_name: &str| {
            let is_err = |res: Result<ApiGraph, crate::CoreError>| match res {
                Err(_) => true,
                Ok(g) => g.diagnostics.iter().any(|d| d.code == "source.load.failed"),
            };
            // Use a fresh GOCACHE so Go's own `modindex` rescans the mutated GOMODCACHE dir.
            let _env = crate::analyze::helper::test_override_go_env(base_vars(gc_name));
            std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
            std::fs::write(file, bytes).expect("restore local");
            assert!(is_err(src.load(&cx, Some(&store))), "{label}: local miss");
            let _ = std::fs::remove_dir_all(app.join(".gnr8"));
            assert!(is_err(src.load(&cx, Some(&store))), "{label}: store miss");
        };
        let (local_file, local_bytes) = warm_snapshot("gc-warm");

        // Subcase A: adding competing child package under unselected parent module.
        let competing = parent_dir.join("child");
        std::fs::create_dir_all(&competing).expect("mkdir competing");
        std::fs::write(competing.join("c.go"), "package child\n").expect("write competing");
        check_miss(
            &local_file,
            &local_bytes,
            "overlapping parent ambiguous",
            "gc-overlap",
        );

        // Subcase B: removing a nested `go.mod` boundary inside an existing shadow dir exposes
        // its `.go` file to the parent module and triggers an ambiguous import.
        std::fs::write(
            competing.join("go.mod"),
            "module example.org/parent/child\n\ngo 1.22\n",
        )
        .expect("write nested go.mod");
        let (nested_file, nested_bytes) = warm_snapshot("gc-warm-nested");
        std::fs::remove_file(competing.join("go.mod")).expect("rm nested go.mod");
        check_miss(
            &nested_file,
            &nested_bytes,
            "removed nested go.mod",
            "gc-unbounded",
        );
        std::fs::remove_dir_all(&competing).expect("rm competing");

        // Subcase C: deleting unselected parent's .ziphash under GOPROXY=off.
        std::fs::remove_file(dl_parent.join("v1.0.0.ziphash")).expect("rm parent ziphash");
        check_miss(
            &local_file,
            &local_bytes,
            "missing parent ziphash",
            "gc-noziphash",
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_remote_wildcard_pattern_declines_stale_cache_on_added_subpackage() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let (root, app, modcache, dep_dir, store_dir) =
            make_offline_gomodcache_dep_fixture("gnr8-go-remote-wild");
        let store = crate::store::Store::at(store_dir);
        let cx = Cx::new(app.clone());
        let src = GoGin::new()
            .inputs(["."])
            .packages(["example.org/extdep/..."]);
        let _ = crate::analyze::helper::goextract_identity(&app.to_string_lossy(), Some(&store))
            .expect("prebuild helper");

        let vars_with_gc = |gc_name: &str| {
            vec![
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
                ("GOMODCACHE".to_string(), modcache.clone().into_os_string()),
                ("GOCACHE".to_string(), root.join(gc_name).into_os_string()),
                ("GOPROXY".to_string(), std::ffi::OsString::from("off")),
                ("GOSUMDB".to_string(), std::ffi::OsString::from("off")),
            ]
        };
        {
            let _env = crate::analyze::helper::test_override_go_env(vars_with_gc("gc-before"));
            let before = src.load(&cx, Some(&store)).expect("first load");
            assert_eq!(before.diagnostics.len(), 0);
            assert_eq!(go_gin_cache_entries(&cx).len(), 0);
        }

        let broken = dep_dir.join("broken");
        std::fs::create_dir_all(&broken).expect("mkdir broken");
        std::fs::write(
            broken.join("bad.go"),
            "package broken\n\nvar _ = undefinedRemoteWildcardSym\n",
        )
        .expect("write bad.go");
        let _env = crate::analyze::helper::test_override_go_env(vars_with_gc("gc-after"));
        let after = src.load(&cx, Some(&store)).expect("second load");
        assert!(
            after
                .diagnostics
                .iter()
                .any(|d| d.message.contains("undefinedRemoteWildcardSym")),
            "adding subpackage under remote wildcard must surface type error: {:?}",
            after.diagnostics
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_go116_unimported_requirement_mod_deletion_and_corruption_bypass_caches() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-116-unimported-mod-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let (app, modcache, store_dir) =
            (root.join("app"), root.join("modcache"), root.join("store"));
        let dl_unused = modcache.join("cache/download/example.org/unused/@v");
        for d in [&app, &dl_unused, &store_dir] {
            std::fs::create_dir_all(d).expect("mkdir");
        }
        let root = std::fs::canonicalize(&root).expect("canon");
        let (app, modcache, store_dir) =
            (root.join("app"), root.join("modcache"), root.join("store"));
        let dl_unused = modcache.join("cache/download/example.org/unused/@v");
        let unused_mod = dl_unused.join("v1.0.0.mod");
        let orig_mod = "module example.org/unused\n\ngo 1.16\n";
        std::fs::write(&unused_mod, orig_mod).expect("unused mod");
        std::fs::write(
            app.join("go.mod"),
            "module example.org/app\n\ngo 1.16\n\nrequire example.org/unused v1.0.0\n",
        )
        .expect("app mod");
        std::fs::write(
            app.join("go.sum"),
            "example.org/unused v1.0.0/go.mod h1:Rw8HyedpCzKLHw0NtAx90OcPKjTURPmMFWDUc/QFynA=\n",
        )
        .expect("app sum");
        std::fs::write(app.join("api.go"), "package app\n\ntype Item struct{}\n").expect("api");
        let store = crate::store::Store::at(store_dir);
        let cx = Cx::new(app.clone());
        let src = GoGin::new().inputs(["."]);
        let _ = crate::analyze::helper::goextract_identity(&app.to_string_lossy(), Some(&store))
            .expect("prebuild helper");

        let vars = |gc: &str| {
            vec![
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
                ("GOMODCACHE".to_string(), modcache.clone().into_os_string()),
                ("GOCACHE".to_string(), root.join(gc).into_os_string()),
                ("GOPROXY".to_string(), std::ffi::OsString::from("off")),
                ("GOSUMDB".to_string(), std::ffi::OsString::from("off")),
            ]
        };
        let (local_file, local_bytes) = {
            let _env = crate::analyze::helper::test_override_go_env(vars("gc-warm"));
            let warmed = src.load(&cx, Some(&store)).expect("warm go 1.16");
            assert_eq!(warmed.diagnostics.len(), 0);
            let f = go_gin_cache_entries(&cx)[0].clone();
            let b = std::fs::read(&f).expect("read local");
            (f, b)
        };
        let assert_misses = |label: &str, gc: &str| {
            let is_err = |res: Result<ApiGraph, crate::CoreError>| match res {
                Err(_) => true,
                Ok(g) => g.diagnostics.iter().any(|d| d.code == "source.load.failed"),
            };
            let _env = crate::analyze::helper::test_override_go_env(vars(gc));
            std::fs::create_dir_all(local_file.parent().expect("parent")).expect("mkdir");
            std::fs::write(&local_file, &local_bytes).expect("restore local");
            assert!(is_err(src.load(&cx, Some(&store))), "{label}: local miss");
            let _ = std::fs::remove_dir_all(app.join(".gnr8"));
            assert!(is_err(src.load(&cx, Some(&store))), "{label}: store miss");
        };

        std::fs::write(&unused_mod, "not valid go.mod syntax {{{\n").expect("corrupt mod");
        assert_misses("corrupted unimported go 1.16 .mod", "gc-corrupt");
        std::fs::remove_file(&unused_mod).expect("delete mod");
        assert_misses("deleted unimported go 1.16 .mod", "gc-delete");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_unused_required_replacement_and_remote_fifo_mod_complete_without_hanging() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-unused-fifo-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let (app, rep, modcache, store_dir) = (
            root.join("app"),
            root.join("unused-rep"),
            root.join("modcache"),
            root.join("store"),
        );
        let dl_unused = modcache.join("cache/download/example.org/unusedremote/@v");
        for d in [&app, &rep, &dl_unused, &store_dir] {
            std::fs::create_dir_all(d).expect("mkdir");
        }
        let root = std::fs::canonicalize(&root).expect("canon");
        let (app, rep, modcache, store_dir) = (
            root.join("app"),
            root.join("unused-rep"),
            root.join("modcache"),
            root.join("store"),
        );
        let dl_unused = modcache.join("cache/download/example.org/unusedremote/@v");
        mkfifo_at(&rep.join("go.mod"));
        mkfifo_at(&dl_unused.join("v1.0.0.mod"));
        std::fs::write(
            app.join("go.mod"),
            "module example.org/app\n\ngo 1.22\n\nrequire (\n\texample.org/unusedrep v0.0.0\n\texample.org/unusedremote v1.0.0\n)\n\nreplace example.org/unusedrep => ../unused-rep\n",
        )
        .expect("app mod");
        std::fs::write(app.join("api.go"), "package app\n\ntype Item struct{}\n").expect("api");
        let store = crate::store::Store::at(store_dir);
        let _ = crate::analyze::helper::goextract_identity(&app.to_string_lossy(), Some(&store))
            .expect("prebuild helper");

        let app_clone = app.clone();
        let mc_clone = modcache.clone();
        let gc_clone = root.join("gocache");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
                ("GOMODCACHE".to_string(), mc_clone.into_os_string()),
                ("GOCACHE".to_string(), gc_clone.into_os_string()),
                ("GOPROXY".to_string(), std::ffi::OsString::from("off")),
                ("GOSUMDB".to_string(), std::ffi::OsString::from("off")),
            ]);
            let res = GoGin::new()
                .inputs(["."])
                .load(&Cx::new(app_clone), Some(&store));
            let _ = tx.send(res);
        });
        let graph = rx
            .recv_timeout(std::time::Duration::from_secs(15))
            .expect("unused replacement/remote FIFO .mod must not hang")
            .expect("extraction must complete cleanly");
        assert_eq!(graph.diagnostics.len(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_no_extra_module_probe_vcs_or_gosum_side_effects() {
        use std::os::unix::fs::PermissionsExt;
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-no-side-effects-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let (app, fake_bin, modcache, store_dir) = (
            root.join("app"),
            root.join("bin"),
            root.join("modcache"),
            root.join("store"),
        );
        for d in [&app, &fake_bin, &modcache, &store_dir] {
            std::fs::create_dir_all(d).expect("mkdir");
        }
        let root = std::fs::canonicalize(&root).expect("canon");
        let (app, fake_bin, modcache, store_dir) = (
            root.join("app"),
            root.join("bin"),
            root.join("modcache"),
            root.join("store"),
        );
        let git_marker = root.join("git-invoked");
        let fake_git = fake_bin.join("git");
        std::fs::write(
            &fake_git,
            format!(
                "#!/bin/sh\necho \"$@\" >> '{}'\nexit 1\n",
                git_marker.display()
            ),
        )
        .expect("fake git");
        std::fs::set_permissions(&fake_git, std::fs::Permissions::from_mode(0o755))
            .expect("chmod git");
        std::fs::write(
            app.join("go.mod"),
            "module example.org/app\n\ngo 1.22\n\nrequire private.example.invalid/unused v1.0.0\n",
        )
        .expect("app mod");
        std::fs::write(app.join("api.go"), "package app\n\ntype Item struct{}\n").expect("api");
        let store = crate::store::Store::at(store_dir);
        let _ = crate::analyze::helper::goextract_identity(&app.to_string_lossy(), Some(&store))
            .expect("prebuild helper");

        let sys_path = std::env::var_os("PATH").unwrap_or_default();
        let joined_path =
            std::env::join_paths(std::iter::once(fake_bin).chain(std::env::split_paths(&sys_path)))
                .expect("join PATH");
        let _env = crate::analyze::helper::test_override_go_env(vec![
            ("PATH".to_string(), joined_path),
            ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
            ("GOFLAGS".to_string(), std::ffi::OsString::from("-mod=mod")),
            (
                "GOPRIVATE".to_string(),
                std::ffi::OsString::from("private.example.invalid/*"),
            ),
            ("GOMODCACHE".to_string(), modcache.into_os_string()),
            ("GOCACHE".to_string(), root.join("gc").into_os_string()),
            ("GOPROXY".to_string(), std::ffi::OsString::from("off")),
            ("GOSUMDB".to_string(), std::ffi::OsString::from("off")),
        ]);
        let graph = GoGin::new()
            .inputs(["."])
            .load(&Cx::new(app.clone()), Some(&store))
            .expect("load with GOPRIVATE and -mod=mod");
        assert_eq!(graph.diagnostics.len(), 0);
        assert!(
            !git_marker.exists(),
            "must not spawn extra module probe invoking git ls-remote"
        );
        assert!(
            !app.join("go.sum").exists(),
            "must not create go.sum when ordinary extraction leaves it absent"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_vendored_module_caches_cleanly_in_local_and_store() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-vendored-cache-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let (app, vendor_dep, unused_rep, modcache, store_dir) = (
            root.join("app"),
            root.join("app/vendor/example.org/vdep"),
            root.join("unused-rep"),
            root.join("modcache"),
            root.join("store"),
        );
        let dl_vdep = modcache.join("cache/download/example.org/vdep/@v");
        for d in [&app, &vendor_dep, &unused_rep, &dl_vdep, &store_dir] {
            std::fs::create_dir_all(d).expect("mkdir");
        }
        let root = std::fs::canonicalize(&root).expect("canon");
        let (app, vendor_dep, unused_rep, modcache, store_dir) = (
            root.join("app"),
            root.join("app/vendor/example.org/vdep"),
            root.join("unused-rep"),
            root.join("modcache"),
            root.join("store"),
        );
        let dl_vdep = modcache.join("cache/download/example.org/vdep/@v");
        // Unrelated `.partial` marker in GOMODCACHE and a FIFO in an unused external replacement
        // tree must neither block extraction nor prevent vendored projects from caching.
        std::fs::write(dl_vdep.join("v1.0.0.partial"), b"").expect("partial");
        std::fs::write(
            unused_rep.join("go.mod"),
            "module example.org/vdep\n\ngo 1.22\n",
        )
        .expect("unused rep mod");
        mkfifo_at(&unused_rep.join("bad.go"));
        std::fs::write(
            app.join("go.mod"),
            "module example.org/app\n\ngo 1.22\n\nrequire example.org/vdep v1.0.0\n\nreplace example.org/vdep => ../unused-rep\n",
        )
        .expect("app mod");
        std::fs::write(
            app.join("vendor/modules.txt"),
            "# example.org/vdep v1.0.0 => ../unused-rep\n## explicit; go 1.22\nexample.org/vdep\n# example.org/vdep => ../unused-rep\n",
        )
        .expect("modules.txt");
        std::fs::write(vendor_dep.join("v.go"), "package vdep\n\ntype V string\n").expect("v.go");
        std::fs::write(
            app.join("api.go"),
            "package app\n\nimport \"example.org/vdep\"\n\ntype Item struct{ V vdep.V `json:\"v\"` }\n",
        )
        .expect("api.go");
        let store = crate::store::Store::at(store_dir);
        let cx = Cx::new(app.clone());
        let src = GoGin::new().inputs(["."]);
        let _ = crate::analyze::helper::goextract_identity(&app.to_string_lossy(), Some(&store))
            .expect("prebuild helper");

        for (label, goflags) in [("auto-vendor", ""), ("explicit -mod=vendor", "-mod=vendor")] {
            let _ = std::fs::remove_dir_all(app.join(".gnr8"));
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::from(goflags)),
                ("GOMODCACHE".to_string(), modcache.clone().into_os_string()),
                ("GOPROXY".to_string(), std::ffi::OsString::from("off")),
                ("GOSUMDB".to_string(), std::ffi::OsString::from("off")),
            ]);
            let first = src.load(&cx, Some(&store)).expect("cold vendored load");
            assert_eq!(first.diagnostics.len(), 0, "{label}");
            // Note: `go_gin_cache_entries` verifies caching succeeds when the unused replacement
            // has no FIFO; here we check unrelated `.partial` in GOMODCACHE when `bad.go` is removed.
            std::fs::remove_file(unused_rep.join("bad.go")).expect("rm fifo");
            let _ = std::fs::remove_dir_all(app.join(".gnr8"));
            let cached = src.load(&cx, Some(&store)).expect("cold vendored cached");
            assert_eq!(cached.diagnostics.len(), 0, "{label}");
            assert_eq!(
                go_gin_cache_entries(&cx).len(),
                1,
                "{label}: vendored project must cache despite unrelated GOMODCACHE .partial"
            );
            let second = src.load(&cx, Some(&store)).expect("warm vendored load");
            assert_eq!(second, cached, "{label}: warm hit must match cold");
            mkfifo_at(&unused_rep.join("bad.go"));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn go_gin_go116_mixed_wildcard_local_and_exact_remote_replace_invalidates_on_corrupt_mod() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-116-mixed-rep-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let (app, local_unused, modcache, store_dir) = (
            root.join("app"),
            root.join("local-unused"),
            root.join("modcache"),
            root.join("store"),
        );
        let dl_alt = modcache.join("cache/download/example.org/alt/@v");
        for d in [&app, &local_unused, &dl_alt, &store_dir] {
            std::fs::create_dir_all(d).expect("mkdir");
        }
        let root = std::fs::canonicalize(&root).expect("canon");
        let (app, local_unused, modcache, store_dir) = (
            root.join("app"),
            root.join("local-unused"),
            root.join("modcache"),
            root.join("store"),
        );
        let dl_alt = modcache.join("cache/download/example.org/alt/@v");
        let alt_mod = dl_alt.join("v1.2.0.mod");
        std::fs::write(&alt_mod, "module example.org/alt\n\ngo 1.16\n").expect("alt mod");
        std::fs::write(
            local_unused.join("go.mod"),
            "module example.org/dep\n\ngo 1.16\n",
        )
        .expect("local mod");
        std::fs::write(
            app.join("go.mod"),
            "module example.org/app\n\ngo 1.16\n\nrequire example.org/dep v1.0.0\n\nreplace (\n\texample.org/dep => ../local-unused\n\texample.org/dep v1.0.0 => example.org/alt v1.2.0\n)\n",
        )
        .expect("app mod");
        std::fs::write(
            app.join("go.sum"),
            "example.org/alt v1.2.0/go.mod h1:wlU4yhsBHbXOtEev7gZ0uJrh1dXEkEGatbB1vw/iQGc=\n",
        )
        .expect("app sum");
        std::fs::write(app.join("api.go"), "package app\n\ntype Item struct{}\n").expect("api");
        let store = crate::store::Store::at(store_dir);
        let cx = Cx::new(app.clone());
        let src = GoGin::new().inputs(["."]);
        let _ = crate::analyze::helper::goextract_identity(&app.to_string_lossy(), Some(&store))
            .expect("prebuild helper");

        let vars = |gc: &str| {
            vec![
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
                ("GOMODCACHE".to_string(), modcache.clone().into_os_string()),
                ("GOCACHE".to_string(), root.join(gc).into_os_string()),
                ("GOPROXY".to_string(), std::ffi::OsString::from("off")),
                ("GOSUMDB".to_string(), std::ffi::OsString::from("off")),
            ]
        };
        let (local_file, local_bytes) = {
            let _env = crate::analyze::helper::test_override_go_env(vars("gc-warm"));
            let warmed = src.load(&cx, Some(&store)).expect("warm mixed rep");
            assert_eq!(warmed.diagnostics.len(), 0);
            let f = go_gin_cache_entries(&cx)[0].clone();
            let b = std::fs::read(&f).expect("read local");
            (f, b)
        };
        std::fs::write(&alt_mod, "module example.org/alt\n\ngo 1.16\n// mutated\n")
            .expect("corrupt alt mod");
        let is_err = |res: Result<ApiGraph, crate::CoreError>| match res {
            Err(_) => true,
            Ok(g) => g.diagnostics.iter().any(|d| d.code == "source.load.failed"),
        };
        let _env = crate::analyze::helper::test_override_go_env(vars("gc-corrupt"));
        std::fs::create_dir_all(local_file.parent().expect("parent")).expect("mkdir");
        std::fs::write(&local_file, &local_bytes).expect("restore local");
        assert!(is_err(src.load(&cx, Some(&store))), "local must miss");
        let _ = std::fs::remove_dir_all(app.join(".gnr8"));
        assert!(is_err(src.load(&cx, Some(&store))), "store must miss");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    #[allow(clippy::too_many_lines)]
    fn go_gin_embed_declines_caching_in_main_replacement_vendor_and_external_including_symlinks() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let is_err = |res: Result<ApiGraph, crate::CoreError>| match res {
            Err(_) => true,
            Ok(g) => g.diagnostics.iter().any(|d| d.code == "source.load.failed"),
        };

        // 1. External GOMODCACHE dep: deleted embed (with restored mtime), same-content symlink
        //    replacement, and symlink added matching `*.txt` glob all bypass local and Store caches.
        let (root, app, modcache, dep_dir, store_dir) =
            make_offline_gomodcache_dep_fixture("gnr8-go-ext-embed");
        let data_file = dep_dir.join("data.txt");
        let external_target = root.join("symlink-target.txt");
        std::fs::write(&data_file, "hello\n").expect("data.txt");
        std::fs::write(&external_target, "hello\n").expect("symlink target");
        std::fs::write(
            dep_dir.join("dep.go"),
            "package extdep\n\nimport _ \"embed\"\n\n//go:embed *.txt\nvar Embedded string\n\ntype ExtVal string\n",
        )
        .expect("dep.go with embed");

        let store = crate::store::Store::at(store_dir);
        let cx = Cx::new(app.clone());
        let src = GoGin::new().inputs(["."]);
        let _ = crate::analyze::helper::goextract_identity(&app.to_string_lossy(), Some(&store))
            .expect("prebuild helper");
        let vars = |gc: &str| {
            vec![
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
                ("GOMODCACHE".to_string(), modcache.clone().into_os_string()),
                ("GOCACHE".to_string(), root.join(gc).into_os_string()),
                ("GOPROXY".to_string(), std::ffi::OsString::from("off")),
                ("GOSUMDB".to_string(), std::ffi::OsString::from("off")),
            ]
        };
        {
            let _env = crate::analyze::helper::test_override_go_env(vars("gc-warm"));
            let warmed = src.load(&cx, Some(&store)).expect("warm embed");
            assert_eq!(warmed.diagnostics.len(), 0);
            assert_eq!(
                go_gin_cache_entries(&cx).len(),
                0,
                "package closure with go:embed must decline local caching"
            );
        }

        // 1a. Add a symlink matching `*.txt` -> Go rejects symlink embeds.
        let extra_link = dep_dir.join("extra.txt");
        std::os::unix::fs::symlink(&external_target, &extra_link).expect("symlink extra.txt");
        {
            let _env = crate::analyze::helper::test_override_go_env(vars("gc-glob-symlink"));
            assert!(
                is_err(src.load(&cx, Some(&store))),
                "adding symlink matching *.txt glob must report load failure"
            );
        }
        std::fs::remove_file(&extra_link).expect("rm extra link");

        // 1b. Replace data.txt with a same-content symlink -> Go rejects symlink embeds.
        std::fs::remove_file(&data_file).expect("rm data.txt");
        std::os::unix::fs::symlink(&external_target, &data_file).expect("symlink data.txt");
        {
            let _env = crate::analyze::helper::test_override_go_env(vars("gc-replace-symlink"));
            assert!(
                is_err(src.load(&cx, Some(&store))),
                "replacing embedded file with same-content symlink must report load failure"
            );
        }

        // 1c. Delete embedded file and restore dir mtime -> must report load failure.
        let orig_mtime = std::fs::metadata(&dep_dir)
            .expect("stat dep_dir")
            .modified()
            .expect("mtime");
        std::fs::remove_file(&data_file).expect("rm data.txt symlink");
        let dur = orig_mtime
            .duration_since(UNIX_EPOCH)
            .expect("mtime after epoch");
        let ts = rustix::fs::Timespec {
            tv_sec: i64::try_from(dur.as_secs()).expect("sec"),
            tv_nsec: i64::from(dur.subsec_nanos()),
        };
        rustix::fs::utimensat(
            rustix::fs::CWD,
            &dep_dir,
            &rustix::fs::Timestamps {
                last_access: ts,
                last_modification: ts,
            },
            rustix::fs::AtFlags::empty(),
        )
        .expect("restore dep_dir mtime");
        {
            let _env = crate::analyze::helper::test_override_go_env(vars("gc-deleted-embed"));
            assert!(
                is_err(src.load(&cx, Some(&store))),
                "deleting external embed file must bypass caches and report load failure"
            );
        }

        // 2. Main module with //go:embed data.txt -> declines caching; deletion fails load.
        let main_emb = root.join("main-emb");
        std::fs::create_dir_all(&main_emb).expect("mkdir main-emb");
        std::fs::write(
            main_emb.join("go.mod"),
            "module example.org/mainemb\n\ngo 1.22\n",
        )
        .expect("main-emb go.mod");
        std::fs::write(main_emb.join("data.txt"), "main\n").expect("main data.txt");
        std::fs::write(
            main_emb.join("api.go"),
            "package mainemb\n\nimport _ \"embed\"\n\n//go:embed data.txt\nvar Embedded string\n",
        )
        .expect("main api.go");
        let main_cx = Cx::new(main_emb.clone());
        {
            let _env = crate::analyze::helper::test_override_go_env(vars("gc-main-emb"));
            let ok = src.load(&main_cx, Some(&store)).expect("main emb load");
            assert_eq!(ok.diagnostics.len(), 0);
            assert_eq!(go_gin_cache_entries(&main_cx).len(), 0);
            std::fs::remove_file(main_emb.join("data.txt")).expect("rm main data.txt");
            assert!(is_err(src.load(&main_cx, Some(&store))));
        }

        // 3. Used local replacement with //go:embed data.txt -> declines caching; deletion fails.
        let (rep_app, rep_dir) = (root.join("rep-app"), root.join("rep-emb"));
        std::fs::create_dir_all(&rep_app).expect("mkdir rep-app");
        std::fs::create_dir_all(&rep_dir).expect("mkdir rep-emb");
        std::fs::write(
            rep_dir.join("go.mod"),
            "module example.org/repemb\n\ngo 1.22\n",
        )
        .expect("rep go.mod");
        std::fs::write(rep_dir.join("data.txt"), "rep\n").expect("rep data.txt");
        std::fs::write(
            rep_dir.join("rep.go"),
            "package repemb\n\nimport _ \"embed\"\n\n//go:embed data.txt\nvar Embedded string\n\ntype V string\n",
        )
        .expect("rep.go");
        std::fs::write(
            rep_app.join("go.mod"),
            "module example.org/repapp\n\ngo 1.22\n\nrequire example.org/repemb v0.0.0\n\nreplace example.org/repemb => ../rep-emb\n",
        )
        .expect("rep-app go.mod");
        std::fs::write(
            rep_app.join("api.go"),
            "package repapp\n\nimport \"example.org/repemb\"\n\ntype Item struct{ V repemb.V `json:\"v\"` }\n",
        )
        .expect("rep-app api.go");
        let rep_cx = Cx::new(rep_app.clone());
        {
            let _env = crate::analyze::helper::test_override_go_env(vars("gc-rep-emb"));
            let ok = src.load(&rep_cx, Some(&store)).expect("rep emb load");
            assert_eq!(ok.diagnostics.len(), 0);
            assert_eq!(go_gin_cache_entries(&rep_cx).len(), 0);
            std::fs::remove_file(rep_dir.join("data.txt")).expect("rm rep data.txt");
            assert!(is_err(src.load(&rep_cx, Some(&store))));
        }

        // 4. Vendored dependency with //go:embed data.txt -> declines caching; deletion fails.
        let vend_app = root.join("vend-app");
        let vend_dep = vend_app.join("vendor/example.org/vemb");
        std::fs::create_dir_all(&vend_dep).expect("mkdir vend-dep");
        std::fs::write(
            vend_app.join("go.mod"),
            "module example.org/vendapp\n\ngo 1.22\n\nrequire example.org/vemb v1.0.0\n",
        )
        .expect("vend-app go.mod");
        std::fs::write(
            vend_app.join("vendor/modules.txt"),
            "# example.org/vemb v1.0.0\n## explicit; go 1.22\nexample.org/vemb\n",
        )
        .expect("vendor modules.txt");
        std::fs::write(vend_dep.join("data.txt"), "vend\n").expect("vend data.txt");
        std::fs::write(
            vend_dep.join("v.go"),
            "package vemb\n\nimport _ \"embed\"\n\n//go:embed data.txt\nvar Embedded string\n\ntype V string\n",
        )
        .expect("v.go");
        std::fs::write(
            vend_app.join("api.go"),
            "package vendapp\n\nimport \"example.org/vemb\"\n\ntype Item struct{ V vemb.V `json:\"v\"` }\n",
        )
        .expect("vend api.go");
        let vend_cx = Cx::new(vend_app.clone());
        {
            let _env = crate::analyze::helper::test_override_go_env(vars("gc-vend-emb"));
            let ok = src.load(&vend_cx, Some(&store)).expect("vend emb load");
            assert_eq!(ok.diagnostics.len(), 0);
            assert_eq!(go_gin_cache_entries(&vend_cx).len(), 0);
            std::fs::remove_file(vend_dep.join("data.txt")).expect("rm vend data.txt");
            assert!(is_err(src.load(&vend_cx, Some(&store))));
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    #[allow(clippy::too_many_lines)]
    fn go_gin_r25_mismatched_vendor_marker_invalidates_corrupt_mod() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-r25-vendor-marker-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let (app_cache, modcache, store_dir) = (
            root.join("app-cache"),
            root.join("modcache"),
            root.join("store"),
        );
        let dl_alt = modcache.join("cache/download/example.org/alt/@v");
        for d in [&app_cache.join("vendor"), &dl_alt, &store_dir] {
            std::fs::create_dir_all(d).expect("mkdir");
        }
        let root = std::fs::canonicalize(&root).expect("canon");
        let (app_cache, modcache, store_dir) = (
            root.join("app-cache"),
            root.join("modcache"),
            root.join("store"),
        );
        let dl_alt = modcache.join("cache/download/example.org/alt/@v");

        // Single-module `go 1.16` with `## workspace` marker: corrupting eager remote `.mod`
        // must invalidate BOTH local and Store caches.
        let alt_mod = dl_alt.join("v1.2.0.mod");
        std::fs::write(&alt_mod, "module example.org/alt\n\ngo 1.16\n").expect("alt mod");
        std::fs::write(
            app_cache.join("go.mod"),
            "module example.org/appcache\n\ngo 1.16\n\nrequire example.org/alt v1.2.0\n",
        )
        .expect("app-cache go.mod");
        std::fs::write(
            app_cache.join("go.sum"),
            "example.org/alt v1.2.0/go.mod h1:wlU4yhsBHbXOtEev7gZ0uJrh1dXEkEGatbB1vw/iQGc=\n",
        )
        .expect("app-cache go.sum");
        std::fs::write(app_cache.join("vendor/modules.txt"), "## workspace\n")
            .expect("mismatched modules.txt");
        std::fs::write(
            app_cache.join("api.go"),
            "package appcache\n\ntype Item struct{}\n",
        )
        .expect("api.go");

        let store = crate::store::Store::at(store_dir);
        let cx = Cx::new(app_cache.clone());
        let src = GoGin::new().inputs(["."]);
        let _ =
            crate::analyze::helper::goextract_identity(&app_cache.to_string_lossy(), Some(&store))
                .expect("prebuild helper");
        let vars = |gc: &str| {
            vec![
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
                ("GOMODCACHE".to_string(), modcache.clone().into_os_string()),
                ("GOCACHE".to_string(), root.join(gc).into_os_string()),
                ("GOPROXY".to_string(), std::ffi::OsString::from("off")),
                ("GOSUMDB".to_string(), std::ffi::OsString::from("off")),
            ]
        };
        let (local_file, local_bytes) = {
            let _env = crate::analyze::helper::test_override_go_env(vars("gc-warm"));
            let warmed = src.load(&cx, Some(&store)).expect("warm mismatched vendor");
            assert_eq!(warmed.diagnostics.len(), 0);
            let f = go_gin_cache_entries(&cx)[0].clone();
            let b = std::fs::read(&f).expect("read local");
            (f, b)
        };
        std::fs::write(&alt_mod, "module example.org/alt\n\ngo 1.16\n// mutated\n")
            .expect("corrupt alt mod");
        let is_err = |res: Result<ApiGraph, crate::CoreError>| match res {
            Err(_) => true,
            Ok(g) => g.diagnostics.iter().any(|d| d.code == "source.load.failed"),
        };
        let _env = crate::analyze::helper::test_override_go_env(vars("gc-corrupt"));
        std::fs::create_dir_all(local_file.parent().expect("parent")).expect("mkdir");
        std::fs::write(&local_file, &local_bytes).expect("restore local");
        assert!(is_err(src.load(&cx, Some(&store))), "local cache must miss");
        let _ = std::fs::remove_dir_all(app_cache.join(".gnr8"));
        assert!(is_err(src.load(&cx, Some(&store))), "Store cache must miss");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    #[allow(clippy::too_many_lines)]
    fn go_gin_r25_preflight_ignores_fifo_in_inactive_replacements_matching_go_list() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-r25-inactive-rep-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let (app, active_rep, inactive_wild, ws_app, ws_active, ws_inactive, store_dir) = (
            root.join("app"),
            root.join("active-rep"),
            root.join("inactive-wild"),
            root.join("ws/app"),
            root.join("ws/active-ws"),
            root.join("ws/inactive-member"),
            root.join("store"),
        );
        for d in [
            &app,
            &active_rep,
            &inactive_wild,
            &ws_app,
            &ws_active,
            &ws_inactive,
            &store_dir,
        ] {
            std::fs::create_dir_all(d).expect("mkdir");
        }
        let root = std::fs::canonicalize(&root).expect("canon");
        let (app, active_rep, inactive_wild, ws_root, ws_app, ws_active, ws_inactive, store_dir) = (
            root.join("app"),
            root.join("active-rep"),
            root.join("inactive-wild"),
            root.join("ws"),
            root.join("ws/app"),
            root.join("ws/active-ws"),
            root.join("ws/inactive-member"),
            root.join("store"),
        );
        let store = crate::store::Store::at(store_dir);
        let _ = crate::analyze::helper::goextract_identity(&app.to_string_lossy(), Some(&store))
            .expect("prebuild helper");

        // 1. Exact replace overrides wildcard replace -> FIFO in inactive wildcard must be ignored.
        mkfifo_at(&inactive_wild.join("go.mod"));
        mkfifo_at(&inactive_wild.join("bad.go"));
        std::fs::write(
            active_rep.join("go.mod"),
            "module example.org/dep\n\ngo 1.22\n",
        )
        .expect("active mod");
        std::fs::write(active_rep.join("dep.go"), "package dep\n\ntype V string\n")
            .expect("active dep.go");
        std::fs::write(
            app.join("go.mod"),
            "module example.org/app\n\ngo 1.22\n\nrequire example.org/dep v1.0.0\n\nreplace (\n\texample.org/dep => ../inactive-wild\n\texample.org/dep v1.0.0 => ../active-rep\n)\n",
        )
        .expect("app mod");
        std::fs::write(
            app.join("api.go"),
            "package app\n\nimport \"example.org/dep\"\n\ntype Item struct{ V dep.V `json:\"v\"` }\n",
        )
        .expect("api.go");
        {
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
                ("GOWORK".to_string(), std::ffi::OsString::from("off")),
            ]);
            let graph = GoGin::new()
                .inputs(["."])
                .load(&Cx::new(app), Some(&store))
                .expect("exact replace must ignore inactive wildcard FIFO");
            assert_eq!(graph.diagnostics.len(), 0);
        }

        // 2. Workspace `go.work` exact replace overrides member replace -> FIFO in inactive member
        //    replacement must be ignored.
        mkfifo_at(&ws_inactive.join("go.mod"));
        std::fs::write(
            ws_active.join("go.mod"),
            "module example.org/dep\n\ngo 1.22\n",
        )
        .expect("ws active mod");
        std::fs::write(ws_active.join("dep.go"), "package dep\n\ntype V string\n")
            .expect("ws dep.go");
        std::fs::write(
            ws_app.join("go.mod"),
            "module example.org/wsapp\n\ngo 1.22\n\nrequire example.org/dep v1.0.0\n\nreplace example.org/dep v1.0.0 => ../inactive-member\n",
        )
        .expect("ws app mod");
        std::fs::write(
            ws_app.join("api.go"),
            "package wsapp\n\nimport \"example.org/dep\"\n\ntype Item struct{ V dep.V `json:\"v\"` }\n",
        )
        .expect("ws api.go");
        let gowork = ws_root.join("go.work");
        std::fs::write(
            &gowork,
            "go 1.22\n\nuse ./app\n\nreplace example.org/dep v1.0.0 => ./active-ws\n",
        )
        .expect("go.work");
        {
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
                ("GOWORK".to_string(), gowork.into_os_string()),
            ]);
            let graph = GoGin::new()
                .inputs(["."])
                .load(&Cx::new(ws_app), Some(&store))
                .expect("go.work replace must ignore inactive member FIFO");
            assert_eq!(graph.diagnostics.len(), 0);
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    #[allow(clippy::too_many_lines)]
    fn go_gin_r26_missing_compile_tool_bypasses_local_and_store_caches() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let real_goroot_out = std::process::Command::new("go")
            .args(["env", "GOROOT"])
            .output()
            .expect("go env GOROOT");
        assert!(real_goroot_out.status.success());
        let real_goroot = PathBuf::from(
            String::from_utf8(real_goroot_out.stdout)
                .expect("utf8 goroot")
                .trim(),
        );
        let tooldir_out = std::process::Command::new("go")
            .args(["env", "GOTOOLDIR"])
            .output()
            .expect("go env GOTOOLDIR");
        assert!(tooldir_out.status.success());
        let real_tooldir = PathBuf::from(
            String::from_utf8(tooldir_out.stdout)
                .expect("utf8 tooldir")
                .trim(),
        );
        let sub_tooldir = real_tooldir
            .strip_prefix(&real_goroot)
            .expect("tooldir under goroot");

        let root = std::env::temp_dir().join(format!(
            "gnr8-go-r26-compile-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let (iso_goroot, app, store_dir) =
            (root.join("goroot"), root.join("app"), root.join("store"));
        let iso_tooldir = iso_goroot.join(sub_tooldir);
        for d in [&iso_goroot.join("bin"), &iso_tooldir, &app, &store_dir] {
            std::fs::create_dir_all(d).expect("mkdir");
        }
        let root = std::fs::canonicalize(&root).expect("canon");
        let (iso_goroot, app, store_dir) =
            (root.join("goroot"), root.join("app"), root.join("store"));
        let iso_tooldir = iso_goroot.join(sub_tooldir);

        // Build an isolated GOROOT sharing immutable stdlib files via symlinks while owning
        // `bin/go` and `pkg/tool/<os>_<arch>/` so removing `compile` affects only this fixture.
        for entry in std::fs::read_dir(&real_goroot).expect("read goroot") {
            let entry = entry.expect("entry");
            let name = entry.file_name();
            if name == "bin" || name == "pkg" {
                continue;
            }
            std::os::unix::fs::symlink(entry.path(), iso_goroot.join(&name))
                .expect("symlink goroot entry");
        }
        for entry in std::fs::read_dir(real_goroot.join("pkg")).expect("read pkg") {
            let entry = entry.expect("entry");
            let name = entry.file_name();
            if name == "tool" {
                continue;
            }
            std::os::unix::fs::symlink(entry.path(), iso_goroot.join("pkg").join(&name))
                .expect("symlink pkg entry");
        }
        std::os::unix::fs::symlink(real_goroot.join("bin/go"), iso_goroot.join("bin/go"))
            .expect("symlink go");
        for entry in std::fs::read_dir(&real_tooldir).expect("read tooldir") {
            let entry = entry.expect("entry");
            let dst = iso_tooldir.join(entry.file_name());
            std::os::unix::fs::symlink(entry.path(), dst).expect("symlink tool");
        }

        std::fs::write(app.join("go.mod"), "module example.org/app\n\ngo 1.22\n").expect("go.mod");
        std::fs::write(
            app.join("api.go"),
            "package app\n\nimport \"fmt\"\n\ntype Item struct{ Name string `json:\"name\"` }\n\nfunc F() string { return fmt.Sprint(\"ok\") }\n",
        )
        .expect("api.go");

        let store = crate::store::Store::at(store_dir);
        let cx = Cx::new(app.clone());
        let src = GoGin::new().inputs(["."]);
        let path_with_iso = format!(
            "{}:{}",
            iso_goroot.join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let vars = |gc: &str| {
            vec![
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
                ("GOROOT".to_string(), iso_goroot.clone().into_os_string()),
                ("PATH".to_string(), std::ffi::OsString::from(&path_with_iso)),
                ("GOCACHE".to_string(), root.join(gc).into_os_string()),
                ("GOWORK".to_string(), std::ffi::OsString::from("off")),
            ]
        };

        // Warm both local and Store caches against the intact isolated GOROOT.
        let (local_file, local_bytes) = {
            let _env = crate::analyze::helper::test_override_go_env(vars("gc-warm"));
            let warmed = src
                .load(&cx, Some(&store))
                .expect("warm with intact compile");
            assert_eq!(warmed.diagnostics.len(), 0);
            let f = go_gin_cache_entries(&cx)[0].clone();
            let b = std::fs::read(&f).expect("read local");
            (f, b)
        };

        // Remove `pkg/tool/<os>_<arch>/compile` and verify BOTH local and Store caches miss.
        std::fs::remove_file(iso_tooldir.join("compile")).expect("remove compile");
        let has_compile_err = |res: Result<ApiGraph, crate::CoreError>| match res {
            Err(err) => err.to_string().contains("compile"),
            Ok(g) => g
                .diagnostics
                .iter()
                .any(|d| d.code == "source.load.failed" && d.message.contains("compile")),
        };
        let _env = crate::analyze::helper::test_override_go_env(vars("gc-missing-compile"));
        std::fs::create_dir_all(local_file.parent().expect("parent")).expect("mkdir");
        std::fs::write(&local_file, &local_bytes).expect("restore local");
        assert!(
            has_compile_err(src.load(&cx, Some(&store))),
            "removing GOROOT compile tool must bypass local cache and report missing compile"
        );
        let _ = std::fs::remove_dir_all(app.join(".gnr8"));
        assert!(
            has_compile_err(src.load(&cx, Some(&store))),
            "removing GOROOT compile tool must bypass Store cache and report missing compile"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    #[allow(clippy::too_many_lines)]
    fn go_gin_r27_implicit_unsafe_replacement_and_goroot_unsafe_invalidate_local_and_store_caches()
    {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-r27-unsafe-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let (app, ext, store_dir) = (root.join("app"), root.join("ext"), root.join("store"));
        for d in [&app, &ext, &store_dir] {
            std::fs::create_dir_all(d).expect("mkdir");
        }
        let root = std::fs::canonicalize(&root).expect("canon");
        let (app, ext, store_dir) = (root.join("app"), root.join("ext"), root.join("store"));

        // 1. Zero-import project with an empty local replacement for `unsafe`.
        std::fs::write(
            app.join("go.mod"),
            "module example.org/app\n\ngo 1.22\n\nrequire unsafe v0.0.0\n\nreplace unsafe => ../ext\n",
        )
        .expect("app mod");
        std::fs::write(
            app.join("api.go"),
            "package app\n\ntype Item struct{ Name string `json:\"name\"` }\n",
        )
        .expect("api.go");
        std::fs::write(ext.join("go.mod"), "module unsafe\n\ngo 1.22\n").expect("ext mod");

        let store = crate::store::Store::at(store_dir);
        let cx = Cx::new(app.clone());
        let src = GoGin::new().inputs(["."]);
        let _ = crate::analyze::helper::goextract_identity(&app.to_string_lossy(), Some(&store))
            .expect("prebuild helper");

        let (local_file, local_bytes) = {
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
                ("GOWORK".to_string(), std::ffi::OsString::from("off")),
                ("GOCACHE".to_string(), root.join("gc-1").into_os_string()),
            ]);
            let warmed = src
                .load(&cx, Some(&store))
                .expect("warm with empty unsafe replacement");
            assert_eq!(warmed.diagnostics.len(), 0);
            let entries = go_gin_cache_entries(&cx);
            assert_eq!(entries.len(), 1);
            let b = std::fs::read(&entries[0]).expect("read local");
            (entries[0].clone(), b)
        };

        // Adding a Go file to `../ext` makes `unsafe` ambiguous; BOTH local and Store caches must miss.
        std::fs::write(ext.join("extra.go"), "package unsafe\n").expect("extra.go");
        let is_load_failure = |res: Result<ApiGraph, crate::CoreError>| match res {
            Err(_) => true,
            Ok(g) => g
                .diagnostics
                .iter()
                .any(|d| d.code.starts_with("source.load.")),
        };
        {
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
                ("GOWORK".to_string(), std::ffi::OsString::from("off")),
                ("GOCACHE".to_string(), root.join("gc-2").into_os_string()),
            ]);
            std::fs::create_dir_all(local_file.parent().expect("parent")).expect("mkdir");
            std::fs::write(&local_file, &local_bytes).expect("restore local");
            assert!(
                is_load_failure(src.load(&cx, Some(&store))),
                "adding extra.go to replace unsafe must bypass local cache"
            );
            let _ = std::fs::remove_dir_all(app.join(".gnr8"));
            assert!(
                is_load_failure(src.load(&cx, Some(&store))),
                "adding extra.go to replace unsafe must bypass Store cache"
            );
        }

        // 2. Removing `GOROOT/src/unsafe` must invalidate both local and Store caches for a
        //    zero-import project.
        let Some(iso_goroot) = make_symlinked_fake_goroot(&root, "iso-goroot") else {
            let _ = std::fs::remove_dir_all(&root);
            return;
        };
        let app2 = root.join("app2");
        let store2 = crate::store::Store::at(root.join("store2"));
        std::fs::create_dir_all(&app2).expect("mkdir app2");
        std::fs::write(app2.join("go.mod"), "module example.org/app2\n\ngo 1.22\n").expect("mod2");
        std::fs::write(
            app2.join("api.go"),
            "package app2\n\ntype Item struct{ ID int `json:\"id\"` }\n",
        )
        .expect("api2");
        let cx2 = Cx::new(app2.clone());
        let (local_file2, local_bytes2) = {
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
                ("GOWORK".to_string(), std::ffi::OsString::from("off")),
                ("GOROOT".to_string(), iso_goroot.clone().into_os_string()),
                ("GOCACHE".to_string(), root.join("gc-3").into_os_string()),
            ]);
            let warmed = src
                .load(&cx2, Some(&store2))
                .expect("warm with intact GOROOT/src/unsafe");
            assert_eq!(warmed.diagnostics.len(), 0);
            let entries = go_gin_cache_entries(&cx2);
            assert_eq!(entries.len(), 1);
            let b = std::fs::read(&entries[0]).expect("read local2");
            (entries[0].clone(), b)
        };
        let unsafe_link = iso_goroot.join("src/unsafe");
        let _ =
            std::fs::remove_file(&unsafe_link).or_else(|_| std::fs::remove_dir_all(&unsafe_link));
        {
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
                ("GOWORK".to_string(), std::ffi::OsString::from("off")),
                ("GOROOT".to_string(), iso_goroot.into_os_string()),
                ("GOCACHE".to_string(), root.join("gc-4").into_os_string()),
            ]);
            std::fs::create_dir_all(local_file2.parent().expect("parent")).expect("mkdir");
            std::fs::write(&local_file2, &local_bytes2).expect("restore local2");
            assert!(
                is_load_failure(src.load(&cx2, Some(&store2))),
                "removing GOROOT/src/unsafe must bypass local cache"
            );
            let _ = std::fs::remove_dir_all(app2.join(".gnr8"));
            assert!(
                is_load_failure(src.load(&cx2, Some(&store2))),
                "removing GOROOT/src/unsafe must bypass Store cache"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    #[allow(clippy::too_many_lines)]
    fn go_gin_r27_partial_wildcard_sibling_and_testdata_ignored_succeed_real_load() {
        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-r27-valid-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let (app1, dep_parts, dep_other, app2, app2_td, unused_rep, store_dir) = (
            root.join("app1"),
            root.join("dep/parts"),
            root.join("dep/other"),
            root.join("app2"),
            root.join("app2/testdata"),
            root.join("unused"),
            root.join("store"),
        );
        for d in [
            &app1,
            &dep_parts,
            &dep_other,
            &app2,
            &app2_td,
            &unused_rep,
            &store_dir,
        ] {
            std::fs::create_dir_all(d).expect("mkdir");
        }
        let root = std::fs::canonicalize(&root).expect("canon");
        let (app1, dep_parts, dep_other, app2, app2_td, unused_rep, store_dir) = (
            root.join("app1"),
            root.join("dep/parts"),
            root.join("dep/other"),
            root.join("app2"),
            root.join("app2/testdata"),
            root.join("unused"),
            root.join("store"),
        );

        // 1. `example.org/dep/pa...` matches `parts/` and ignores FIFO in nonmatching `other/`.
        std::fs::write(
            app1.join("go.mod"),
            "module example.org/app1\n\ngo 1.22\n\nrequire example.org/dep v0.0.0\n\nreplace example.org/dep => ../dep\n",
        )
        .expect("app1 mod");
        std::fs::write(app1.join("a.go"), "package app1\n").expect("app1 a.go");
        std::fs::write(
            root.join("dep/go.mod"),
            "module example.org/dep\n\ngo 1.22\n",
        )
        .expect("dep mod");
        std::fs::write(
            dep_parts.join("part.go"),
            "package parts\n\ntype Part struct{ Name string `json:\"name\"` }\n",
        )
        .expect("part.go");
        mkfifo_at(&dep_other.join("blocked.go"));

        let store = crate::store::Store::at(store_dir);
        let _ = crate::analyze::helper::goextract_identity(&app1.to_string_lossy(), Some(&store))
            .expect("prebuild helper");
        {
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
                ("GOWORK".to_string(), std::ffi::OsString::from("off")),
                ("GOCACHE".to_string(), root.join("gc1").into_os_string()),
            ]);
            let graph = GoGin::new()
                .inputs(["."])
                .route_packages(["example.org/dep/pa..."])
                .schema_packages(["example.org/dep/pa..."])
                .load(&Cx::new(app1), Some(&store))
                .expect("example.org/dep/pa... must ignore FIFO in nonmatching other/");
            assert_eq!(graph.diagnostics.len(), 0);
        }

        // 2. Import only inside `testdata/example.go` must not activate unused replacement FIFO.
        std::fs::write(
            app2.join("go.mod"),
            "module example.org/app2\n\ngo 1.22\n\nrequire example.org/unused v0.0.0\n\nreplace example.org/unused => ../unused\n",
        )
        .expect("app2 mod");
        std::fs::write(
            app2.join("api.go"),
            "package app2\n\ntype Item struct{ Name string `json:\"name\"` }\n",
        )
        .expect("api2");
        std::fs::write(
            app2_td.join("example.go"),
            "package testdata\n\nimport _ \"example.org/unused\"\n",
        )
        .expect("testdata example");
        mkfifo_at(&unused_rep.join("go.mod"));
        {
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")),
                ("GOFLAGS".to_string(), std::ffi::OsString::new()),
                ("GOWORK".to_string(), std::ffi::OsString::from("off")),
                ("GOCACHE".to_string(), root.join("gc2").into_os_string()),
            ]);
            let graph = GoGin::new()
                .inputs(["."])
                .load(&Cx::new(app2), Some(&store))
                .expect("testdata import must not activate unused replacement FIFO");
            assert_eq!(graph.diagnostics.len(), 0);
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
    fn assert_fifo_config_err_real_go(
        app: PathBuf,
        route_packages: &[&str],
        schema_packages: &[&str],
        mut vars: Vec<(String, std::ffi::OsString)>,
        store_dir: PathBuf,
        label: &str,
    ) {
        let route_pats: Vec<String> = route_packages.iter().map(|s| (*s).to_string()).collect();
        let schema_pats: Vec<String> = schema_packages.iter().map(|s| (*s).to_string()).collect();
        if !vars.iter().any(|(k, _)| k == "CGO_ENABLED") {
            vars.push(("CGO_ENABLED".to_string(), std::ffi::OsString::from("0")));
        }
        if !vars.iter().any(|(k, _)| k == "GOPROXY") {
            vars.push(("GOPROXY".to_string(), std::ffi::OsString::from("off")));
        }
        if !vars.iter().any(|(k, _)| k == "GOSUMDB") {
            vars.push(("GOSUMDB".to_string(), std::ffi::OsString::from("off")));
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
            let _env = crate::analyze::helper::test_override_go_env(vars);
            let store = crate::store::Store::at(store_dir);
            let mut src = GoGin::new().inputs(["."]);
            if !route_pats.is_empty() {
                src = src.route_packages(route_pats);
            }
            if !schema_pats.is_empty() {
                src = src.schema_packages(schema_pats);
            }
            let _ = tx.send(src.load(&Cx::new(app), Some(&store)));
        });
        let res = rx
            .recv_timeout(std::time::Duration::from_secs(15))
            .unwrap_or_else(|_| panic!("{label}: timed out waiting for FIFO rejection"));
        let err = res.expect_err(label);
        assert!(
            matches!(err, crate::CoreError::Config { .. }),
            "{label}: expected CoreError::Config, got {err:?}"
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
    #[allow(clippy::too_many_lines)]
    fn go_gin_r28_linux_fifo_guard_rejects_all_r27_p1_blocking_cases() {
        use std::os::unix::fs::symlink;

        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-r28-p1-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let store_dir = root.join("store");
        let warm_app = root.join("warm-helper");
        for d in [&store_dir, &warm_app] {
            std::fs::create_dir_all(d).expect("mkdir");
        }
        let root = std::fs::canonicalize(&root).expect("canon");
        let store_dir = root.join("store");
        let warm_app = root.join("warm-helper");
        std::fs::write(
            warm_app.join("go.mod"),
            "module example.org/warm\n\ngo 1.22\n",
        )
        .expect("warm mod");
        let store = crate::store::Store::at(store_dir.clone());
        let _ =
            crate::analyze::helper::goextract_identity(&warm_app.to_string_lossy(), Some(&store))
                .expect("prebuild store helper");
        // Also prebuild the private helper path (`store = None`) so the `build_graph` subcase
        // below never spends its 15-second timeout compiling a cold helper under `GOMAXPROCS=1`.
        let _ = crate::analyze::helper::goextract_identity(&warm_app.to_string_lossy(), None)
            .expect("prebuild private helper");

        let gc_var = |name: &str| {
            (
                "GOCACHE".to_string(),
                root.join(format!("gc-{name}")).into_os_string(),
            )
        };

        // 1. Transitive stdlib replacement (`errors` -> `internal/reflectlite` FIFO `go.mod`).
        let (app1, rep1) = (root.join("c1/app"), root.join("c1/rep"));
        for d in [&app1, &rep1] {
            std::fs::create_dir_all(d).expect("mkdir 1");
        }
        std::fs::write(
            app1.join("go.mod"),
            "module example.org/app1\n\ngo 1.22\n\nrequire internal/reflectlite v0.0.0\n\nreplace internal/reflectlite => ../rep\n",
        )
        .expect("mod1");
        std::fs::write(app1.join("a.go"), "package app1\n\nimport _ \"errors\"\n").expect("a1");
        std::fs::write(rep1.join("r.go"), "package reflectlite\n").expect("r1");
        mkfifo_at(&rep1.join("go.mod"));
        assert_fifo_config_err_real_go(
            app1,
            &[],
            &[],
            vec![gc_var("c1"), ("GOWORK".to_string(), "off".into())],
            store_dir.clone(),
            "transitive stdlib replacement FIFO",
        );

        // 2. Implicit `runtime` dependency on a zero-import `package main`.
        let Some(gr2) = make_symlinked_fake_goroot(&root, "gr2") else {
            let _ = std::fs::remove_dir_all(&root);
            return;
        };
        let real_goroot = std::fs::read_link(gr2.join("src/runtime")).expect("read runtime link");
        std::fs::remove_file(gr2.join("src/runtime")).expect("rm runtime link");
        std::fs::create_dir_all(gr2.join("src/runtime")).expect("mkdir runtime");
        for entry in std::fs::read_dir(&real_goroot).expect("read real runtime") {
            let entry = entry.expect("entry");
            symlink(
                entry.path(),
                gr2.join("src/runtime").join(entry.file_name()),
            )
            .expect("symlink runtime file");
        }
        mkfifo_at(&gr2.join("src/runtime/blocked.go"));
        let app2 = root.join("c2/app");
        std::fs::create_dir_all(&app2).expect("mkdir 2");
        std::fs::write(app2.join("go.mod"), "module example.org/app2\n\ngo 1.22\n").expect("mod2");
        std::fs::write(app2.join("main.go"), "package main\n\nfunc main() {}\n").expect("main2");
        assert_fifo_config_err_real_go(
            app2,
            &[],
            &[],
            vec![
                gc_var("c2"),
                ("GOROOT".to_string(), gr2.into_os_string()),
                ("GOWORK".to_string(), "off".into()),
            ],
            store_dir.clone(),
            "implicit runtime FIFO on zero-import package main",
        );

        // 3. Exact-version replacement without `require` under `-mod=mod`.
        let (app3, ext3) = (root.join("c3/app"), root.join("c3/ext"));
        for d in [&app3, &ext3] {
            std::fs::create_dir_all(d).expect("mkdir 3");
        }
        std::fs::write(
            app3.join("go.mod"),
            "module example.org/app3\n\ngo 1.22\n\nreplace example.org/ext v1.0.0 => ../ext\n",
        )
        .expect("mod3");
        std::fs::write(
            app3.join("a.go"),
            "package app3\n\nimport _ \"example.org/ext\"\n",
        )
        .expect("a3");
        std::fs::write(ext3.join("go.mod"), "module example.org/ext\n\ngo 1.22\n").expect("ext3");
        std::fs::write(ext3.join("ok.go"), "package ext\n").expect("ext3 ok");
        mkfifo_at(&ext3.join("ext.go"));
        assert_fifo_config_err_real_go(
            app3,
            &[],
            &[],
            vec![
                gc_var("c3"),
                ("GOFLAGS".to_string(), "-mod=mod".into()),
                ("GOWORK".to_string(), "off".into()),
            ],
            store_dir.clone(),
            "exact replace without require under -mod=mod",
        );

        // 4. Explicitly imported vendored `example.org/ext/testdata` package with FIFO `x.go`.
        let app4 = root.join("c4/app");
        let vtd4 = app4.join("vendor/example.org/ext/testdata");
        std::fs::create_dir_all(&vtd4).expect("mkdir 4");
        std::fs::write(
            app4.join("go.mod"),
            "module example.org/app4\n\ngo 1.22\n\nrequire example.org/ext v1.0.0\n",
        )
        .expect("mod4");
        std::fs::write(
            app4.join("vendor/modules.txt"),
            "# example.org/ext v1.0.0\n## explicit; go 1.22\nexample.org/ext/testdata\n",
        )
        .expect("modules.txt");
        std::fs::write(vtd4.join("ok.go"), "package testdata\n").expect("ok.go");
        mkfifo_at(&vtd4.join("x.go"));
        std::fs::write(
            app4.join("a.go"),
            "package app4\n\nimport _ \"example.org/ext/testdata\"\n",
        )
        .expect("a4");
        assert_fifo_config_err_real_go(
            app4,
            &[],
            &[],
            vec![gc_var("c4"), ("GOWORK".to_string(), "off".into())],
            store_dir.clone(),
            "explicitly imported vendored testdata FIFO",
        );

        // 5. Package pattern semantics: `example.org//ext`, `example.org/dep/./sub`,
        //    `pattern=example.org/ext`, Go 1.24 `tool`, and explicit `./a_arm64.go` on amd64.
        let (app5, ext5, dep5_sub) = (
            root.join("c5/app"),
            root.join("c5/ext"),
            root.join("c5/dep/sub"),
        );
        for d in [&app5, &ext5, &dep5_sub] {
            std::fs::create_dir_all(d).expect("mkdir 5");
        }
        std::fs::write(
            app5.join("go.mod"),
            "module example.org/app5\n\ngo 1.24\n\nrequire (\n\texample.org/ext v0.0.0\n\texample.org/dep v0.0.0\n)\n\nreplace (\n\texample.org/ext => ../ext\n\texample.org/dep => ../dep\n)\n\ntool example.org/ext\n",
        )
        .expect("mod5");
        std::fs::write(app5.join("a.go"), "package app5\n").expect("a5");
        mkfifo_at(&app5.join("a_arm64.go"));
        std::fs::write(ext5.join("go.mod"), "module example.org/ext\n\ngo 1.24\n").expect("e5");
        std::fs::write(ext5.join("ok.go"), "package main\n\nfunc main() {}\n").expect("e5 ok");
        mkfifo_at(&ext5.join("e.go"));
        std::fs::write(
            root.join("c5/dep/go.mod"),
            "module example.org/dep\n\ngo 1.24\n",
        )
        .expect("d5");
        std::fs::write(dep5_sub.join("ok.go"), "package sub\n").expect("d5 ok");
        mkfifo_at(&dep5_sub.join("s.go"));
        for (idx, pat) in [
            "example.org//ext",
            "example.org/dep/./sub",
            "pattern=example.org/ext",
            "tool",
            "./a_arm64.go",
        ]
        .into_iter()
        .enumerate()
        {
            assert_fifo_config_err_real_go(
                app5.clone(),
                &[pat],
                &[pat],
                vec![
                    gc_var(&format!("c5-{idx}")),
                    ("GOOS".to_string(), "linux".into()),
                    ("GOARCH".to_string(), "amd64".into()),
                    ("GOWORK".to_string(), "off".into()),
                ],
                store_dir.clone(),
                pat,
            );
        }

        // 6. Overlay symlink alias (`alias/a.go` where `alias -> app` keeps `app/a.go` import).
        let (app6, ext6) = (root.join("c6/app"), root.join("c6/ext"));
        for d in [&app6, &ext6] {
            std::fs::create_dir_all(d).expect("mkdir 6");
        }
        symlink(&app6, root.join("c6/alias")).expect("symlink alias");
        std::fs::write(
            app6.join("go.mod"),
            "module example.org/app6\n\ngo 1.22\n\nrequire example.org/ext v0.0.0\n\nreplace example.org/ext => ../ext\n",
        )
        .expect("mod6");
        std::fs::write(
            app6.join("a.go"),
            "package app6\n\nimport _ \"example.org/ext\"\n",
        )
        .expect("a6");
        std::fs::write(ext6.join("go.mod"), "module example.org/ext\n\ngo 1.22\n").expect("e6");
        std::fs::write(ext6.join("ok.go"), "package ext\n").expect("e6 ok");
        mkfifo_at(&ext6.join("e.go"));
        let clean6 = root.join("c6/clean.go");
        std::fs::write(&clean6, "package app6\n").expect("clean6");
        let ov6 = root.join("c6/ov.json");
        std::fs::write(
            &ov6,
            format!(
                r#"{{"Replace":{{"{}":"{}"}}}}"#,
                root.join("c6/alias/a.go").display(),
                clean6.display()
            ),
        )
        .expect("ov6");
        assert_fifo_config_err_real_go(
            app6,
            &[],
            &[],
            vec![
                gc_var("c6"),
                (
                    "GOFLAGS".to_string(),
                    format!("-overlay={}", ov6.display()).into(),
                ),
                ("GOWORK".to_string(), "off".into()),
            ],
            store_dir.clone(),
            "overlay symlink alias preserves real app/a.go import",
        );

        // 7. Non-UTF-8 FIFO filename `bad\xff.go` alongside regular Go source (APFS rejects
        //    non-UTF-8 paths at creation time).
        #[cfg(not(target_os = "macos"))]
        {
            let app7 = root.join("c7/app");
            std::fs::create_dir_all(&app7).expect("mkdir 7");
            std::fs::write(app7.join("go.mod"), "module example.org/app7\n\ngo 1.22\n")
                .expect("mod7");
            std::fs::write(app7.join("ok.go"), "package app7\n").expect("ok7");
            let st_non_utf8 = std::process::Command::new("python3")
                .args([
                    "-c",
                    "import os, sys; os.mkfifo(os.fsencode(sys.argv[1]) + b'/bad\\xff.go', 0o644)",
                ])
                .arg(&app7)
                .status()
                .expect("python3 mkfifo non-utf8");
            assert!(st_non_utf8.success(), "create non-UTF-8 FIFO");
            assert_fifo_config_err_real_go(
                app7,
                &[],
                &[],
                vec![gc_var("c7"), ("GOWORK".to_string(), "off".into())],
                store_dir.clone(),
                "non-UTF-8 FIFO filename bad\\xff.go",
            );
        }

        // 8. GOPATH mode (`GO111MODULE=off`) importing `$GOPATH/src/example.org/ext` FIFO.
        let gp8 = root.join("c8/gopath");
        let app8 = gp8.join("src/example.org/app8");
        let ext8 = gp8.join("src/example.org/ext");
        for d in [&app8, &ext8] {
            std::fs::create_dir_all(d).expect("mkdir 8");
        }
        std::fs::write(
            app8.join("a.go"),
            "package app8\n\nimport _ \"example.org/ext\"\n",
        )
        .expect("a8");
        std::fs::write(ext8.join("ok.go"), "package ext\n").expect("e8 ok");
        mkfifo_at(&ext8.join("e.go"));
        assert_fifo_config_err_real_go(
            app8,
            &[],
            &[],
            vec![
                gc_var("c8"),
                ("GO111MODULE".to_string(), "off".into()),
                ("GOPATH".to_string(), gp8.into_os_string()),
                ("GOWORK".to_string(), "off".into()),
            ],
            store_dir.clone(),
            "GOPATH mode GO111MODULE=off FIFO",
        );

        // 9. Standard-library special patterns: `cmd/go` under `GOROOT/src/cmd` and `all`
        //    reaching a FIFO in `runtime` imported by a main-module `_test.go` file.
        let Some(gr9) = make_symlinked_fake_goroot(&root, "gr9") else {
            let _ = std::fs::remove_dir_all(&root);
            return;
        };
        let real_cmd = std::fs::read_link(gr9.join("src/cmd")).expect("read cmd link");
        std::fs::remove_file(gr9.join("src/cmd")).expect("rm cmd link");
        std::fs::create_dir_all(gr9.join("src/cmd/go")).expect("mkdir cmd/go");
        for entry in std::fs::read_dir(&real_cmd).expect("read real cmd") {
            let entry = entry.expect("entry");
            if entry.file_name() == "go" {
                continue;
            }
            symlink(entry.path(), gr9.join("src/cmd").join(entry.file_name()))
                .expect("symlink cmd entry");
        }
        for entry in std::fs::read_dir(real_cmd.join("go")).expect("read real cmd/go") {
            let entry = entry.expect("entry");
            symlink(entry.path(), gr9.join("src/cmd/go").join(entry.file_name()))
                .expect("symlink cmd/go entry");
        }
        mkfifo_at(&gr9.join("src/cmd/go/blocked.go"));
        let real_rt9 = std::fs::read_link(gr9.join("src/runtime")).expect("read rt9 link");
        std::fs::remove_file(gr9.join("src/runtime")).expect("rm rt9 link");
        std::fs::create_dir_all(gr9.join("src/runtime")).expect("mkdir rt9");
        for entry in std::fs::read_dir(&real_rt9).expect("read real rt9") {
            let entry = entry.expect("entry");
            symlink(
                entry.path(),
                gr9.join("src/runtime").join(entry.file_name()),
            )
            .expect("symlink rt9 entry");
        }
        mkfifo_at(&gr9.join("src/runtime/blocked.go"));
        let app9 = root.join("c9/app");
        std::fs::create_dir_all(&app9).expect("mkdir 9");
        std::fs::write(app9.join("go.mod"), "module example.org/app9\n\ngo 1.22\n").expect("mod9");
        std::fs::write(app9.join("a.go"), "package app9\n").expect("a9");
        std::fs::write(
            app9.join("a_test.go"),
            "package app9\n\nimport _ \"runtime\"\n",
        )
        .expect("a9_test");
        assert_fifo_config_err_real_go(
            app9.clone(),
            &["cmd/go"],
            &["cmd/go"],
            vec![
                gc_var("c9a"),
                ("GOROOT".to_string(), gr9.clone().into_os_string()),
                ("GOWORK".to_string(), "off".into()),
            ],
            store_dir.clone(),
            "cmd/go pattern FIFO under GOROOT/src/cmd",
        );
        assert_fifo_config_err_real_go(
            app9,
            &["all"],
            &["all"],
            vec![
                gc_var("c9b"),
                ("GOROOT".to_string(), gr9.into_os_string()),
                ("GOWORK".to_string(), "off".into()),
            ],
            store_dir,
            "all pattern test-imported runtime FIFO",
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
    #[allow(clippy::too_many_lines)]
    fn go_gin_r28_linux_fifo_guard_rejects_r20_to_r26_real_go_fifo_cases() {
        use std::os::unix::fs::symlink;

        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-r28-core-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let store_dir = root.join("store");
        let warm_app = root.join("warm-helper");
        for d in [&store_dir, &warm_app] {
            std::fs::create_dir_all(d).expect("mkdir");
        }
        let root = std::fs::canonicalize(&root).expect("canon");
        let store_dir = root.join("store");
        let warm_app = root.join("warm-helper");
        std::fs::write(
            warm_app.join("go.mod"),
            "module example.org/warm\n\ngo 1.22\n",
        )
        .expect("warm mod");
        let store = crate::store::Store::at(store_dir.clone());
        let _ =
            crate::analyze::helper::goextract_identity(&warm_app.to_string_lossy(), Some(&store))
                .expect("prebuild store helper");
        // Also prebuild the private helper path (`store = None`) so the `build_graph` subcase
        // below never spends its 15-second timeout compiling a cold helper under `GOMAXPROCS=1`.
        let _ = crate::analyze::helper::goextract_identity(&warm_app.to_string_lossy(), None)
            .expect("prebuild private helper");

        let gc_var = |name: &str| {
            (
                "GOCACHE".to_string(),
                root.join(format!("gc-{name}")).into_os_string(),
            )
        };

        // 1. Used replacement `go.mod` & `.go` FIFOs, symlinked `vendor/modules.txt`, and
        //    `crate::analyze::build_graph` on a source FIFO.
        for (name, rep_fifo) in [("used-rep-gomod", "go.mod"), ("used-rep-gofile", "dep.go")] {
            let (app, rep) = (root.join(name).join("app"), root.join(name).join("rep"));
            std::fs::create_dir_all(&app).expect("mkdir app");
            std::fs::create_dir_all(&rep).expect("mkdir rep");
            std::fs::write(
                app.join("go.mod"),
                "module example.org/app\n\ngo 1.22\n\nrequire example.org/rep v0.0.0\nreplace example.org/rep => ../rep\n",
            )
            .expect("app mod");
            std::fs::write(
                app.join("api.go"),
                "package app\n\nimport _ \"example.org/rep\"\n",
            )
            .expect("api");
            std::fs::write(rep.join("go.mod"), "module example.org/rep\n\ngo 1.22\n")
                .expect("rep mod");
            std::fs::write(rep.join("ok.go"), "package rep\n").expect("rep ok");
            mkfifo_at(&rep.join(rep_fifo));
            assert_fifo_config_err_real_go(
                app,
                &[],
                &[],
                vec![gc_var(name), ("GOWORK".to_string(), "off".into())],
                store_dir.clone(),
                name,
            );
        }
        let (vcase, vtarget) = (root.join("sym-vendor"), root.join("ext-vendor"));
        std::fs::create_dir_all(&vcase).expect("mkdir vcase");
        std::fs::create_dir_all(&vtarget).expect("mkdir vtarget");
        std::fs::write(vcase.join("go.mod"), "module example.org/app\n\ngo 1.22\n").expect("mod");
        std::fs::write(vcase.join("api.go"), "package app\n").expect("api");
        mkfifo_at(&vtarget.join("modules.txt"));
        symlink(&vtarget, vcase.join("vendor")).expect("symlink vendor");
        assert_fifo_config_err_real_go(
            vcase,
            &[],
            &[],
            vec![gc_var("sym-vendor"), ("GOWORK".to_string(), "off".into())],
            store_dir.clone(),
            "symlinked vendor/modules.txt FIFO",
        );
        let icase = root.join("inspect-fifo");
        std::fs::create_dir_all(&icase).expect("mkdir icase");
        std::fs::write(icase.join("go.mod"), "module example.org/app\n\ngo 1.22\n").expect("mod");
        mkfifo_at(&icase.join("blocked.go"));
        {
            let icase_c = icase.clone();
            let gc_icase = root.join("gc-inspect");
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
                let _env = crate::analyze::helper::test_override_go_env(vec![
                    ("CGO_ENABLED".to_string(), "0".into()),
                    ("GOWORK".to_string(), "off".into()),
                    ("GOCACHE".to_string(), gc_icase.into_os_string()),
                ]);
                let _ = tx.send(crate::analyze::build_graph(&icase_c.to_string_lossy()));
            });
            let err = rx
                .recv_timeout(std::time::Duration::from_secs(15))
                .expect("build_graph must not hang on FIFO")
                .expect_err("build_graph must reject FIFO");
            assert!(matches!(err, crate::CoreError::Config { .. }), "{err:?}");
        }

        // 2. Overlaid on-disk FIFO `blocked.go` mapped to a regular file (R26 #1).
        let app_ov = root.join("ov-fifo/app");
        std::fs::create_dir_all(&app_ov).expect("mkdir ov");
        std::fs::write(app_ov.join("go.mod"), "module example.org/ov\n\ngo 1.22\n").expect("mod");
        mkfifo_at(&app_ov.join("blocked.go"));
        let reg_ov = root.join("ov-fifo/regular.go");
        std::fs::write(&reg_ov, "package ov\n").expect("reg");
        let ov_json = root.join("ov-fifo/ov.json");
        std::fs::write(
            &ov_json,
            format!(r#"{{"Replace":{{"blocked.go":"{}"}}}}"#, reg_ov.display()),
        )
        .expect("ov.json");
        assert_fifo_config_err_real_go(
            app_ov,
            &[],
            &[],
            vec![
                gc_var("ov-fifo"),
                (
                    "GOFLAGS".to_string(),
                    format!("-overlay={}", ov_json.display()).into(),
                ),
                ("GOWORK".to_string(), "off".into()),
            ],
            store_dir.clone(),
            "overlaid on-disk FIFO blocked.go",
        );

        // 3. Explicit `GOFLAGS=-tags=arm64` activating `a_arm64.go` on linux/amd64, and
        //    `GOOS=windows` activating `win_windows.go`.
        let (app_tag, dep_tag) = (root.join("tags/app"), root.join("tags/dep"));
        for d in [&app_tag, &dep_tag] {
            std::fs::create_dir_all(d).expect("mkdir tags");
        }
        std::fs::write(
            app_tag.join("go.mod"),
            "module example.org/tags\n\ngo 1.22\n\nrequire example.org/armdep v0.0.0\n\nreplace example.org/armdep => ../dep\n",
        )
        .expect("mod");
        std::fs::write(app_tag.join("base.go"), "package tags\n").expect("base");
        std::fs::write(
            app_tag.join("a_arm64.go"),
            "package tags\n\nimport _ \"example.org/armdep\"\n",
        )
        .expect("a_arm64");
        std::fs::write(
            dep_tag.join("go.mod"),
            "module example.org/armdep\n\ngo 1.22\n",
        )
        .expect("dep mod");
        std::fs::write(dep_tag.join("ok.go"), "package armdep\n").expect("dep ok");
        mkfifo_at(&dep_tag.join("dep.go"));
        assert_fifo_config_err_real_go(
            app_tag,
            &[],
            &[],
            vec![
                gc_var("tags"),
                ("GOOS".to_string(), "linux".into()),
                ("GOARCH".to_string(), "amd64".into()),
                ("GOFLAGS".to_string(), "-tags=arm64".into()),
                ("GOWORK".to_string(), "off".into()),
            ],
            store_dir.clone(),
            "GOFLAGS=-tags=arm64 activates a_arm64.go",
        );

        // 4. Valid MVS upgrade `v1.0.0 -> v1.1.0` rejects upgraded FIFO deterministically.
        let (app_mvs, upg_z, b_v10, b_v11) = (
            root.join("mvs/app"),
            root.join("mvs/upg_z"),
            root.join("mvs/b_v10"),
            root.join("mvs/b_v11"),
        );
        for d in [&app_mvs, &upg_z, &b_v10, &b_v11] {
            std::fs::create_dir_all(d).expect("mkdir mvs");
        }
        std::fs::write(
            app_mvs.join("go.mod"),
            "module example.org/mvs\n\ngo 1.22\n\nrequire (\n\texample.org/b v1.0.0\n\texample.org/z v1.0.0\n)\n\nreplace (\n\texample.org/z => ../upg_z\n\texample.org/b v1.0.0 => ../b_v10\n\texample.org/b v1.1.0 => ../b_v11\n)\n",
        )
        .expect("mvs mod");
        std::fs::write(
            app_mvs.join("main.go"),
            "package mvs\n\nimport (\n\t_ \"example.org/b\"\n\t_ \"example.org/z\"\n)\n",
        )
        .expect("mvs main");
        std::fs::write(
            upg_z.join("go.mod"),
            "module example.org/z\n\ngo 1.22\n\nrequire example.org/b v1.1.0\n",
        )
        .expect("z mod");
        std::fs::write(upg_z.join("z.go"), "package z\n").expect("z.go");
        std::fs::write(b_v10.join("go.mod"), "module example.org/b\n\ngo 1.22\n").expect("b10 mod");
        std::fs::write(b_v10.join("b.go"), "package b\n").expect("b10.go");
        std::fs::write(b_v11.join("go.mod"), "module example.org/b\n\ngo 1.22\n").expect("b11 mod");
        std::fs::write(b_v11.join("ok.go"), "package b\n").expect("b11 ok");
        mkfifo_at(&b_v11.join("b.go"));
        for run in 0..3 {
            assert_fifo_config_err_real_go(
                app_mvs.clone(),
                &[],
                &[],
                vec![
                    gc_var(&format!("mvs-{run}")),
                    ("GOFLAGS".to_string(), "-mod=mod".into()),
                    ("GOWORK".to_string(), "off".into()),
                ],
                store_dir.clone(),
                &format!("valid MVS v1.0.0->v1.1.0 upgrade run {run}"),
            );
        }

        // 5. Go 1.22 workspace unimported replacement FIFO, partial wildcard `example.org/dep/pa...`
        //    FIFO in `parts/`, and existing unpacked remote dir with `.partial` + FIFO `.zip`.
        let (ws, ws_app, ws_unused) = (
            root.join("ws/root"),
            root.join("ws/root/app"),
            root.join("ws/root/unused"),
        );
        for d in [&ws_app, &ws_unused] {
            std::fs::create_dir_all(d).expect("mkdir ws");
        }
        std::fs::write(ws.join("go.work"), "go 1.22\n\nuse ./app\n").expect("go.work");
        std::fs::write(
            ws_app.join("go.mod"),
            "module example.org/wsapp\n\ngo 1.22\n\nrequire example.org/unused v0.0.0\n\nreplace example.org/unused => ../unused\n",
        )
        .expect("wsapp mod");
        std::fs::write(ws_app.join("a.go"), "package wsapp\n").expect("wsapp a.go");
        mkfifo_at(&ws_unused.join("go.mod"));
        assert_fifo_config_err_real_go(
            ws_app,
            &[],
            &[],
            vec![
                gc_var("ws"),
                ("GOWORK".to_string(), ws.join("go.work").into_os_string()),
            ],
            store_dir.clone(),
            "Go 1.22 workspace unimported replacement FIFO",
        );

        let (app_zip, mc_zip) = (root.join("zip/app"), root.join("zip/mc"));
        let dl_zip = mc_zip.join("cache/download/example.org/rdep/@v");
        let unpacked_zip = mc_zip.join("example.org/rdep@v1.0.0");
        for d in [&app_zip, &dl_zip, &unpacked_zip] {
            std::fs::create_dir_all(d).expect("mkdir zip");
        }
        std::fs::write(
            app_zip.join("go.mod"),
            "module example.org/zipapp\n\ngo 1.22\n\nrequire example.org/rdep v1.0.0\n",
        )
        .expect("zip mod");
        std::fs::write(
            app_zip.join("a.go"),
            "package zipapp\n\nimport _ \"example.org/rdep\"\n",
        )
        .expect("zip a.go");
        std::fs::write(
            dl_zip.join("v1.0.0.mod"),
            "module example.org/rdep\n\ngo 1.22\n",
        )
        .expect("rdep mod");
        std::fs::write(dl_zip.join("v1.0.0.ziphash"), "h1:valid=\n").expect("ziphash");
        std::fs::write(dl_zip.join("v1.0.0.partial"), b"").expect("partial");
        mkfifo_at(&dl_zip.join("v1.0.0.zip"));
        std::fs::write(
            unpacked_zip.join("go.mod"),
            "module example.org/rdep\n\ngo 1.22\n",
        )
        .expect("unpacked mod");
        std::fs::write(unpacked_zip.join("r.go"), "package rdep\n").expect("r.go");
        assert_fifo_config_err_real_go(
            app_zip,
            &[],
            &[],
            vec![
                gc_var("zip"),
                ("GOMODCACHE".to_string(), mc_zip.into_os_string()),
                ("GOFLAGS".to_string(), "-mod=mod".into()),
                ("GOWORK".to_string(), "off".into()),
            ],
            store_dir,
            "unpacked remote module with .partial + FIFO .zip",
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    #[allow(clippy::too_many_lines)]
    fn go_gin_r28_valid_loads_succeed_without_false_rejections() {
        use std::os::unix::fs::PermissionsExt;

        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-r28-valid-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let store_dir = root.join("store");
        let warm_app = root.join("warm");
        for d in [&store_dir, &warm_app] {
            std::fs::create_dir_all(d).expect("mkdir");
        }
        let root = std::fs::canonicalize(&root).expect("canon");
        let store_dir = root.join("store");
        let warm_app = root.join("warm");
        std::fs::write(
            warm_app.join("go.mod"),
            "module example.org/warm\n\ngo 1.22\n",
        )
        .expect("warm mod");
        let store = crate::store::Store::at(store_dir);
        let _ =
            crate::analyze::helper::goextract_identity(&warm_app.to_string_lossy(), Some(&store))
                .expect("prebuild store helper");
        // Also prebuild the private helper path (`store = None`) so the `build_graph` subcase
        // below never spends its 15-second timeout compiling a cold helper under `GOMAXPROCS=1`.
        let _ = crate::analyze::helper::goextract_identity(&warm_app.to_string_lossy(), None)
            .expect("prebuild private helper");

        // 1. Scoped `.` load with unrelated sibling package importing an unused FIFO replacement.
        let (app1, sib1, unused1) = (
            root.join("c1/app"),
            root.join("c1/app/sibling"),
            root.join("c1/unused"),
        );
        for d in [&app1, &sib1, &unused1] {
            std::fs::create_dir_all(d).expect("mkdir 1");
        }
        std::fs::write(
            app1.join("go.mod"),
            "module example.org/app1\n\ngo 1.22\n\nrequire example.org/unused v0.0.0\n\nreplace example.org/unused => ../unused\n",
        )
        .expect("mod1");
        std::fs::write(
            app1.join("api.go"),
            "package app1\n\ntype Item struct{ Name string `json:\"name\"` }\n",
        )
        .expect("api1");
        std::fs::write(
            sib1.join("s.go"),
            "package sibling\n\nimport _ \"example.org/unused\"\n",
        )
        .expect("sib1");
        mkfifo_at(&unused1.join("go.mod"));
        {
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("CGO_ENABLED".to_string(), "0".into()),
                ("GOFLAGS".to_string(), "".into()),
                ("GOWORK".to_string(), "off".into()),
                ("GOCACHE".to_string(), root.join("gc1").into_os_string()),
            ]);
            let graph = GoGin::new()
                .inputs(["."])
                .route_packages(["."])
                .schema_packages(["."])
                .load(&Cx::new(app1), Some(&store))
                .expect("scoped `.` load must ignore sibling import of unused FIFO replacement");
            assert_eq!(graph.diagnostics.len(), 0);
        }

        // 2. `all` pattern with an unused FIFO replacement, an inactive architecture-specific
        //    FIFO (`a_arm64.go` on amd64), and an import confined to a `//go:build ignore` file.
        let (app2, unused2) = (root.join("c2/app"), root.join("c2/unused"));
        for d in [&app2, &unused2] {
            std::fs::create_dir_all(d).expect("mkdir 2");
        }
        std::fs::write(
            app2.join("go.mod"),
            "module example.org/app2\n\ngo 1.22\n\nrequire example.org/unused v0.0.0\n\nreplace example.org/unused => ../unused\n",
        )
        .expect("mod2");
        std::fs::write(
            app2.join("api.go"),
            "package app2\n\ntype Item struct{ ID int `json:\"id\"` }\n",
        )
        .expect("api2");
        std::fs::write(
            app2.join("ignored.go"),
            "//go:build ignore\n\npackage app2\n\nimport _ \"example.org/unused\"\n",
        )
        .expect("ignored.go");
        std::fs::write(
            app2.join("win_windows.go"),
            "package app2\n\nimport _ \"example.org/unused\"\n",
        )
        .expect("win_windows.go");
        mkfifo_at(&app2.join("inactive_arm64.go"));
        mkfifo_at(&unused2.join("go.mod"));
        {
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("CGO_ENABLED".to_string(), "0".into()),
                ("GOOS".to_string(), "linux".into()),
                ("GOARCH".to_string(), "amd64".into()),
                ("GOFLAGS".to_string(), "".into()),
                ("GOWORK".to_string(), "off".into()),
                ("GOCACHE".to_string(), root.join("gc2").into_os_string()),
            ]);
            let graph = GoGin::new()
                .inputs(["."])
                .route_packages(["all"])
                .schema_packages(["all"])
                .load(&Cx::new(app2.clone()), Some(&store))
                .expect("all with unused replacement, inactive arch FIFO, and build-ignored import must succeed");
            assert_eq!(graph.diagnostics.len(), 0);
        }

        // 3. Unused later `PATH` entry with a sibling `src/unsafe` FIFO must not reject valid load.
        let later_root = root.join("later-go");
        std::fs::create_dir_all(later_root.join("bin")).expect("mkdir later bin");
        std::fs::create_dir_all(later_root.join("src/unsafe")).expect("mkdir later unsafe");
        let later_go = later_root.join("bin/go");
        std::fs::write(&later_go, "#!/bin/sh\nexit 1\n").expect("later go");
        std::fs::set_permissions(&later_go, std::fs::Permissions::from_mode(0o755))
            .expect("chmod later go");
        mkfifo_at(&later_root.join("src/unsafe/blocked.go"));
        let sys_path = std::env::var_os("PATH").unwrap_or_default();
        let path_with_later = std::env::join_paths(
            std::env::split_paths(&sys_path).chain(std::iter::once(later_root.join("bin"))),
        )
        .expect("join PATH");
        {
            let _env = crate::analyze::helper::test_override_go_env(vec![
                ("PATH".to_string(), path_with_later),
                ("CGO_ENABLED".to_string(), "0".into()),
                ("GOOS".to_string(), "linux".into()),
                ("GOARCH".to_string(), "amd64".into()),
                ("GOFLAGS".to_string(), "".into()),
                ("GOWORK".to_string(), "off".into()),
                ("GOCACHE".to_string(), root.join("gc3").into_os_string()),
            ]);
            let graph = GoGin::new()
                .inputs(["."])
                .load(&Cx::new(app2), Some(&store))
                .expect("unused later PATH entry with src/unsafe FIFO must not reject valid load");
            assert_eq!(graph.diagnostics.len(), 0);
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn go_gin_r29_local_aba_edit_and_temp_deletion_decline_caches() {
        let (root, core, used, _unused) = make_go_differential_workspace("r29-local-aba");
        std::fs::create_dir_all(core.join("pkg2")).expect("mkdir pkg2");
        let pkg2_go = core.join("pkg2/extra.go");
        std::fs::write(&pkg2_go, "package pkg2\n\ntype Extra struct{}\n").expect("write pkg2");
        let pkg_test_go = core.join("pkg/app_test.go");
        std::fs::write(&pkg_test_go, "package pkg\n\nfunc testHelper() {}\n")
            .expect("write pkg_test");

        let cx = Cx::new(root.clone());
        let before = go_gin_scope_surface(&core, &cx).expect("before surface");
        let pat_dirs =
            super::relative_pattern_dir_presence_digest(&core, &[], &[]).expect("pat dirs");
        let pre_reps = snapshot_external_replacement_digests(&before, &root).expect("pre reps");
        let loaded_modules = vec![
            "example.com/core".to_string(),
            "example.com/used".to_string(),
        ];
        let core_pkg_dir = core.join("pkg").to_string_lossy().into_owned();
        let pkg2_dir = core.join("pkg2").to_string_lossy().into_owned();
        let used_pkg_dir = used.to_string_lossy().into_owned();
        let loaded_dirs = vec![core_pkg_dir.clone(), pkg2_dir.clone(), used_pkg_dir.clone()];
        let loaded_roots = vec![core_pkg_dir.clone(), pkg2_dir];

        let core_mod = core.join("go.mod");
        let used_mod = used.join("go.mod");
        let app_go = core.join("pkg/app.go");
        let used_go = used.join("used.go");
        let core_mod_sha = super::sha256_hex(&std::fs::read(&core_mod).expect("read go.mod"));
        let used_mod_sha = super::sha256_hex(&std::fs::read(&used_mod).expect("read used go.mod"));
        let app_sha = super::sha256_hex(&std::fs::read(&app_go).expect("read app.go"));
        let pkg2_sha = super::sha256_hex(&std::fs::read(&pkg2_go).expect("read extra.go"));
        let pkg_test_sha =
            super::sha256_hex(&std::fs::read(&pkg_test_go).expect("read app_test.go"));
        let used_sha = super::sha256_hex(&std::fs::read(&used_go).expect("read used.go"));
        let fake_temp_sha = super::sha256_hex(b"package pkg\n\ntype Temporary struct{}\n");

        let mk =
            |path: &std::path::Path, sha: &str| crate::analyze::helper::ParsedLocalFileDigest {
                path: path.to_string_lossy().into_owned(),
                sha256: sha.to_string(),
            };
        let exact_parsed = vec![
            mk(&core_mod, &core_mod_sha),
            mk(&used_mod, &used_mod_sha),
            mk(&app_go, &app_sha),
            mk(&pkg_test_go, &pkg_test_sha),
            mk(&pkg2_go, &pkg2_sha),
            mk(&used_go, &used_sha),
        ];

        // 1. Exact matching parsed-byte digests (including `go.mod` and `*_test.go`) pass.
        assert!(
            verify_go_gin_cache_bracket(
                &core,
                &cx,
                &before,
                &pat_dirs,
                Some(&pre_reps),
                "example.com/core",
                &loaded_modules,
                &loaded_dirs,
                &loaded_roots,
                &loaded_roots,
                &[],
                &exact_parsed,
                &[],
                false,
                Some(before.main_vendor_dir_present),
                &pat_dirs,
                &[],
                &[],
            )
            .is_some(),
            "matching local parsed-byte digests must pass bracket"
        );

        // 2. Empty parsed-byte list when local packages were loaded must decline caching.
        assert!(
            verify_go_gin_cache_bracket(
                &core,
                &cx,
                &before,
                &pat_dirs,
                Some(&pre_reps),
                "example.com/core",
                &loaded_modules,
                &loaded_dirs,
                &loaded_roots,
                &loaded_roots,
                &[],
                &[],
                &[],
                false,
                Some(before.main_vendor_dir_present),
                &pat_dirs,
                &[],
                &[],
            )
            .is_none(),
            "missing parsed-byte digests for loaded local dirs must decline caching"
        );

        // 3. ABA edit in main module (`OnDisk -> Temporary -> OnDisk`) must decline caching.
        let main_aba = vec![
            mk(&core_mod, &core_mod_sha),
            mk(&app_go, &fake_temp_sha),
            mk(&pkg_test_go, &pkg_test_sha),
            mk(&pkg2_go, &pkg2_sha),
            mk(&used_go, &used_sha),
        ];
        assert!(
            verify_go_gin_cache_bracket(
                &core,
                &cx,
                &before,
                &pat_dirs,
                Some(&pre_reps),
                "example.com/core",
                &loaded_modules,
                &loaded_dirs,
                &loaded_roots,
                &loaded_roots,
                &[],
                &main_aba,
                &[],
                false,
                Some(before.main_vendor_dir_present),
                &pat_dirs,
                &[],
                &[],
            )
            .is_none(),
            "main-module ABA edit during parsing must decline caching"
        );

        // 4. ABA edit in used local replacement must decline caching.
        let rep_aba = vec![
            mk(&core_mod, &core_mod_sha),
            mk(&app_go, &app_sha),
            mk(&pkg_test_go, &pkg_test_sha),
            mk(&pkg2_go, &pkg2_sha),
            mk(&used_go, &fake_temp_sha),
        ];
        assert!(
            verify_go_gin_cache_bracket(
                &core,
                &cx,
                &before,
                &pat_dirs,
                Some(&pre_reps),
                "example.com/core",
                &loaded_modules,
                &loaded_dirs,
                &loaded_roots,
                &loaded_roots,
                &[],
                &rep_aba,
                &[],
                false,
                Some(before.main_vendor_dir_present),
                &pat_dirs,
                &[],
                &[],
            )
            .is_none(),
            "used-replacement ABA edit during parsing must decline caching"
        );

        // 5. Temporary deletion of the SOLE file in an independent package (`pkg2/extra.go`) so
        //    `pkg2` was NOT even in `loaded_package_dirs`, restored before commit -> must decline.
        let loaded_without_pkg2 = vec![core_pkg_dir.clone(), used_pkg_dir.clone()];
        let roots_without_pkg2 = vec![core_pkg_dir.clone()];
        let parsed_without_pkg2 = vec![
            mk(&core_mod, &core_mod_sha),
            mk(&used_mod, &used_mod_sha),
            mk(&app_go, &app_sha),
            mk(&pkg_test_go, &pkg_test_sha),
            mk(&used_go, &used_sha),
        ];
        assert!(
            verify_go_gin_cache_bracket(
                &core,
                &cx,
                &before,
                &pat_dirs,
                Some(&pre_reps),
                "example.com/core",
                &loaded_modules,
                &loaded_without_pkg2,
                &roots_without_pkg2,
                &roots_without_pkg2,
                &[],
                &parsed_without_pkg2,
                &[],
                false,
                Some(before.main_vendor_dir_present),
                &pat_dirs,
                &[],
                &[],
            )
            .is_none(),
            "temporarily deleted sole file in independent package must decline caching"
        );

        // 5b. Partial wildcard pattern (`./pkg...`) must ALSO cover `pkg2` and decline caching
        //     when `pkg2/extra.go` was temporarily deleted during extraction.
        let partial_wild = vec!["./pkg...".to_string()];
        let partial_pat_dirs =
            super::relative_pattern_dir_presence_digest(&core, &partial_wild, &partial_wild)
                .expect("partial pat dirs");
        assert!(
            verify_go_gin_cache_bracket(
                &core,
                &cx,
                &before,
                &partial_pat_dirs,
                Some(&pre_reps),
                "example.com/core",
                &loaded_modules,
                &loaded_without_pkg2,
                &roots_without_pkg2,
                &roots_without_pkg2,
                &[],
                &parsed_without_pkg2,
                &[],
                false,
                Some(before.main_vendor_dir_present),
                &partial_pat_dirs,
                &partial_wild,
                &partial_wild,
            )
            .is_none(),
            "partial wildcard ./pkg... must decline caching when pkg2/extra.go is missing from reported_paths"
        );

        // 5c. Restored non-`.go` build input (`.c` file in a pure-Go package) missing from
        //     `loaded_parsed_local_files` must decline caching.
        let restored_c = core.join("pkg/extra.c");
        std::fs::write(&restored_c, "int f(void) { return 0; }\n").expect("write extra.c");
        let before_with_c = go_gin_scope_surface(&core, &cx).expect("before with .c");
        assert!(
            verify_go_gin_cache_bracket(
                &core,
                &cx,
                &before_with_c,
                &pat_dirs,
                Some(&pre_reps),
                "example.com/core",
                &loaded_modules,
                &loaded_dirs,
                &loaded_roots,
                &loaded_roots,
                &[],
                &exact_parsed,
                &[],
                false,
                Some(before_with_c.main_vendor_dir_present),
                &pat_dirs,
                &[],
                &[],
            )
            .is_none(),
            "restored .c build input absent from loaded_parsed_local_files must decline caching"
        );
        std::fs::remove_file(&restored_c).expect("rm extra.c");

        // 5d. Undeclared nested `go.mod` submodule inside `core` (`core/alt_sub`) loaded via a
        //     temporary `go.mod` replace switch must decline caching even if its file hashes match.
        let alt_sub = core.join("alt_sub");
        std::fs::create_dir_all(&alt_sub).expect("mkdir alt_sub");
        let alt_mod = alt_sub.join("go.mod");
        let alt_go = alt_sub.join("alt.go");
        std::fs::write(&alt_mod, "module example.com/used\n\ngo 1.22\n").expect("write alt mod");
        std::fs::write(
            &alt_go,
            "package used\n\ntype UsedModel struct{ Alpha bool }\n",
        )
        .expect("write alt go");
        let before_alt = go_gin_scope_surface(&core, &cx).expect("before alt");
        let pre_reps_alt =
            snapshot_external_replacement_digests(&before_alt, &root).expect("pre reps alt");
        let alt_mod_sha = super::sha256_hex(&std::fs::read(&alt_mod).expect("read alt mod"));
        let alt_go_sha = super::sha256_hex(&std::fs::read(&alt_go).expect("read alt go"));
        let loaded_with_alt = vec![
            core_pkg_dir,
            core.join("pkg2").to_string_lossy().into_owned(),
            alt_sub.to_string_lossy().into_owned(),
        ];
        let parsed_with_alt = vec![
            mk(&core_mod, &core_mod_sha),
            mk(&app_go, &app_sha),
            mk(&pkg_test_go, &pkg_test_sha),
            mk(&pkg2_go, &pkg2_sha),
            mk(&alt_mod, &alt_mod_sha),
            mk(&alt_go, &alt_go_sha),
        ];
        assert!(
            verify_go_gin_cache_bracket(
                &core,
                &cx,
                &before_alt,
                &pat_dirs,
                Some(&pre_reps_alt),
                "example.com/core",
                &loaded_modules,
                &loaded_with_alt,
                &loaded_roots,
                &loaded_roots,
                &[],
                &parsed_with_alt,
                &[],
                false,
                Some(before_alt.main_vendor_dir_present),
                &pat_dirs,
                &[],
                &[],
            )
            .is_none(),
            "undeclared nested go.mod submodule loaded via temporary replace switch must decline caching"
        );
        std::fs::remove_dir_all(&alt_sub).expect("rm alt_sub");

        // 5e. Used replacement `go.mod` missing from `reported_paths` must decline caching.
        let parsed_without_used_mod = vec![
            mk(&core_mod, &core_mod_sha),
            mk(&app_go, &app_sha),
            mk(&pkg_test_go, &pkg_test_sha),
            mk(&pkg2_go, &pkg2_sha),
            mk(&used_go, &used_sha),
        ];
        assert!(
            verify_go_gin_cache_bracket(
                &core,
                &cx,
                &before,
                &pat_dirs,
                Some(&pre_reps),
                "example.com/core",
                &loaded_modules,
                &loaded_dirs,
                &loaded_roots,
                &loaded_roots,
                &[],
                &parsed_without_used_mod,
                &[],
                false,
                Some(before.main_vendor_dir_present),
                &pat_dirs,
                &[],
                &[],
            )
            .is_none(),
            "missing used replacement go.mod digest must decline caching"
        );

        // 6. Temporary deletion (or header edit) of a conflicting `*_test.go` file restored before
        //    commit -> must decline caching.
        let parsed_without_test = vec![
            mk(&core_mod, &core_mod_sha),
            mk(&app_go, &app_sha),
            mk(&pkg2_go, &pkg2_sha),
            mk(&used_go, &used_sha),
        ];
        assert!(
            verify_go_gin_cache_bracket(
                &core,
                &cx,
                &before,
                &pat_dirs,
                Some(&pre_reps),
                "example.com/core",
                &loaded_modules,
                &loaded_dirs,
                &loaded_roots,
                &loaded_roots,
                &[],
                &parsed_without_test,
                &[],
                false,
                Some(before.main_vendor_dir_present),
                &pat_dirs,
                &[],
                &[],
            )
            .is_none(),
            "temporarily deleted *_test.go file restored before commit must decline caching"
        );

        // 7. Temporary `go.mod` module rename (`orig -> temp -> orig`): mismatched `loaded_module`
        //    OR missing/mismatched `go.mod` digest must decline caching.
        assert!(
            verify_go_gin_cache_bracket(
                &core,
                &cx,
                &before,
                &pat_dirs,
                Some(&pre_reps),
                "example.com/temporary",
                &loaded_modules,
                &loaded_dirs,
                &loaded_roots,
                &loaded_roots,
                &[],
                &exact_parsed,
                &[],
                false,
                Some(before.main_vendor_dir_present),
                &pat_dirs,
                &[],
                &[],
            )
            .is_none(),
            "go.mod module-rename ABA (loaded_module mismatch) must decline caching"
        );
        let parsed_without_gomod = vec![
            mk(&app_go, &app_sha),
            mk(&pkg_test_go, &pkg_test_sha),
            mk(&pkg2_go, &pkg2_sha),
            mk(&used_go, &used_sha),
        ];
        assert!(
            verify_go_gin_cache_bracket(
                &core,
                &cx,
                &before,
                &pat_dirs,
                Some(&pre_reps),
                "example.com/core",
                &loaded_modules,
                &loaded_dirs,
                &loaded_roots,
                &loaded_roots,
                &[],
                &parsed_without_gomod,
                &[],
                false,
                Some(before.main_vendor_dir_present),
                &pat_dirs,
                &[],
                &[],
            )
            .is_none(),
            "missing go.mod manifest digest must decline caching"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
    #[allow(clippy::too_many_lines)]
    fn go_gin_r30_zero_import_main_arm_math_and_extlink_runtime_cgo_invalidation() {
        use std::os::unix::fs::symlink;

        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-r30-implicit-main-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let store_dir = root.join("store");
        let warm_app = root.join("warm");
        for d in [&store_dir, &warm_app] {
            std::fs::create_dir_all(d).expect("mkdir");
        }
        let root = std::fs::canonicalize(&root).expect("canon");
        let store_dir = root.join("store");
        let warm_app = root.join("warm");
        std::fs::write(
            warm_app.join("go.mod"),
            "module example.org/warm\n\ngo 1.22\n",
        )
        .expect("warm mod");
        let store = crate::store::Store::at(store_dir.clone());
        let _ =
            crate::analyze::helper::goextract_identity(&warm_app.to_string_lossy(), Some(&store))
                .expect("prebuild helper");

        let materialize_goroot_sub = |gr: &std::path::Path, sub: &str| {
            let sub_path = gr.join(sub);
            if let Ok(real_target) = std::fs::read_link(&sub_path) {
                std::fs::remove_file(&sub_path).expect("rm sub link");
                std::fs::create_dir_all(&sub_path).expect("mkdir sub");
                for entry in std::fs::read_dir(&real_target).expect("read real sub") {
                    let entry = entry.expect("entry");
                    symlink(entry.path(), sub_path.join(entry.file_name()))
                        .expect("symlink sub entry");
                }
            }
        };

        // 1. Zero-import `package main` with `GOARCH=arm`: adding `GOROOT/src/math/blocked.go`
        //    FIFO must invalidate BOTH warm local cache and warm Store.
        let Some(gr_arm) = make_symlinked_fake_goroot(&root, "gr-arm") else {
            let _ = std::fs::remove_dir_all(&root);
            return;
        };
        materialize_goroot_sub(&gr_arm, "src/math");
        let arm_app = root.join("arm-main");
        std::fs::create_dir_all(&arm_app).expect("mkdir arm-main");
        std::fs::write(
            arm_app.join("go.mod"),
            "module example.org/armmain\n\ngo 1.22\n",
        )
        .expect("arm mod");
        std::fs::write(arm_app.join("main.go"), "package main\n\nfunc main() {}\n")
            .expect("arm main");
        let arm_vars = || {
            vec![
                ("GOOS".to_string(), "linux".into()),
                ("GOARCH".to_string(), "arm".into()),
                ("CGO_ENABLED".to_string(), "0".into()),
                ("GOPROXY".to_string(), "off".into()),
                ("GOSUMDB".to_string(), "off".into()),
                ("GOWORK".to_string(), "off".into()),
                ("GOROOT".to_string(), gr_arm.clone().into_os_string()),
                ("GOCACHE".to_string(), root.join("gc-arm").into_os_string()),
            ]
        };
        {
            let _env = crate::analyze::helper::test_override_go_env(arm_vars());
            let cx = Cx::new(arm_app.clone());
            let warmed = GoGin::new()
                .inputs(["."])
                .load(&cx, Some(&store))
                .expect("warm arm zero-import package main");
            assert!(warmed.diagnostics.is_empty(), "{:?}", warmed.diagnostics);
            assert_eq!(go_gin_cache_entries(&cx).len(), 1);
        }
        mkfifo_at(&gr_arm.join("src/math/blocked.go"));
        assert_fifo_config_err_real_go(
            arm_app.clone(),
            &[],
            &[],
            arm_vars(),
            store_dir.clone(),
            "GOARCH=arm zero-import main warm local cache invalidates on src/math FIFO",
        );
        let _ = std::fs::remove_dir_all(arm_app.join(".gnr8"));
        assert_fifo_config_err_real_go(
            arm_app,
            &[],
            &[],
            arm_vars(),
            store_dir.clone(),
            "GOARCH=arm zero-import main warm Store invalidates on src/math FIFO",
        );

        // 2. Zero-import `package main` with external linking (`-ldflags=-linkmode=external`,
        //    `CGO_ENABLED=1`): adding `GOROOT/src/runtime/cgo/blocked.go` FIFO must invalidate
        //    BOTH warm local cache and warm Store (when host cgo caching is active).
        let Some(gr_ext) = make_symlinked_fake_goroot(&root, "gr-ext") else {
            let _ = std::fs::remove_dir_all(&root);
            return;
        };
        materialize_goroot_sub(&gr_ext, "src/runtime");
        materialize_goroot_sub(&gr_ext, "src/runtime/cgo");
        let ext_app = root.join("ext-main");
        std::fs::create_dir_all(&ext_app).expect("mkdir ext-main");
        std::fs::write(
            ext_app.join("go.mod"),
            "module example.org/extmain\n\ngo 1.22\n",
        )
        .expect("ext mod");
        std::fs::write(ext_app.join("main.go"), "package main\n\nfunc main() {}\n")
            .expect("ext main");
        let ext_vars = || {
            vec![
                ("CGO_ENABLED".to_string(), "1".into()),
                ("GOFLAGS".to_string(), "-ldflags=-linkmode=external".into()),
                ("GOPROXY".to_string(), "off".into()),
                ("GOSUMDB".to_string(), "off".into()),
                ("GOWORK".to_string(), "off".into()),
                ("GOROOT".to_string(), gr_ext.clone().into_os_string()),
                ("GOCACHE".to_string(), root.join("gc-ext").into_os_string()),
            ]
        };
        let ext_cached = {
            let _env = crate::analyze::helper::test_override_go_env(ext_vars());
            let cx = Cx::new(ext_app.clone());
            let warmed = GoGin::new()
                .inputs(["."])
                .load(&cx, Some(&store))
                .expect("warm extlink zero-import package main");
            assert!(warmed.diagnostics.is_empty(), "{:?}", warmed.diagnostics);
            go_gin_cache_entries(&cx).len() == 1
        };
        assert!(
            ext_cached,
            "zero-import package main under -ldflags=-linkmode=external must populate cache"
        );
        mkfifo_at(&gr_ext.join("src/runtime/cgo/blocked.go"));
        assert_fifo_config_err_real_go(
            ext_app.clone(),
            &[],
            &[],
            ext_vars(),
            store_dir.clone(),
            "extlink zero-import main warm local cache invalidates on src/runtime/cgo FIFO",
        );
        let _ = std::fs::remove_dir_all(ext_app.join(".gnr8"));
        assert_fifo_config_err_real_go(
            ext_app,
            &[],
            &[],
            ext_vars(),
            store_dir,
            "extlink zero-import main warm Store invalidates on src/runtime/cgo FIFO",
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
    #[allow(clippy::too_many_lines)]
    fn go_gin_r29_idle_writer_fifo_and_zero_import_main_warm_runtime_invalidation() {
        use std::os::unix::fs::symlink;

        let _iso = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-r29-fifo-rt-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let store_dir = root.join("store");
        let warm_app = root.join("warm");
        for d in [&store_dir, &warm_app] {
            std::fs::create_dir_all(d).expect("mkdir");
        }
        let root = std::fs::canonicalize(&root).expect("canon");
        let store_dir = root.join("store");
        let warm_app = root.join("warm");
        std::fs::write(
            warm_app.join("go.mod"),
            "module example.org/warm\n\ngo 1.22\n",
        )
        .expect("warm mod");
        let store = crate::store::Store::at(store_dir.clone());
        let _ =
            crate::analyze::helper::goextract_identity(&warm_app.to_string_lossy(), Some(&store))
                .expect("prebuild store helper");
        // Also prebuild the private helper path (`store = None`) so the `build_graph` subcase
        // below never spends its 15-second timeout compiling a cold helper under `GOMAXPROCS=1`.
        let _ = crate::analyze::helper::goextract_identity(&warm_app.to_string_lossy(), None)
            .expect("prebuild private helper");

        // 1. Idle writer (`O_RDWR`, equivalent to `exec 3<>blocked.go`) on both `go list` source
        //    file and `go env GOENV` must fail fast with `CoreError::Config`.
        let idle_app = root.join("idle-app");
        std::fs::create_dir_all(&idle_app).expect("mkdir idle-app");
        std::fs::write(
            idle_app.join("go.mod"),
            "module example.org/idle\n\ngo 1.22\n",
        )
        .expect("idle mod");
        std::fs::write(idle_app.join("ok.go"), "package idle\n").expect("idle ok");
        let blocked_src = idle_app.join("blocked.go");
        mkfifo_at(&blocked_src);
        let src_writer = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&blocked_src)
            .expect("open blocked.go O_RDWR");
        assert_fifo_config_err_real_go(
            idle_app.clone(),
            &[],
            &[],
            vec![
                (
                    "GOCACHE".to_string(),
                    root.join("gc-idle-src").into_os_string(),
                ),
                ("GOWORK".to_string(), "off".into()),
            ],
            store_dir.clone(),
            "idle-writer FIFO on go list source file",
        );
        drop(src_writer);
        std::fs::remove_file(&blocked_src).expect("rm blocked.go");

        let goenv_fifo = root.join("goenv.fifo");
        mkfifo_at(&goenv_fifo);
        let goenv_writer = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&goenv_fifo)
            .expect("open goenv.fifo O_RDWR");
        assert_fifo_config_err_real_go(
            idle_app,
            &[],
            &[],
            vec![
                (
                    "GOCACHE".to_string(),
                    root.join("gc-idle-goenv").into_os_string(),
                ),
                ("GOENV".to_string(), goenv_fifo.into_os_string()),
                ("GOWORK".to_string(), "off".into()),
            ],
            store_dir.clone(),
            "idle-writer FIFO on go env GOENV",
        );
        drop(goenv_writer);

        // 2. Zero-import `package main`: warming local and Store caches then adding
        //    `GOROOT/src/runtime/blocked.go` as a FIFO must invalidate BOTH warm caches and
        //    return `CoreError::Config`.
        let Some(gr_rt) = make_symlinked_fake_goroot(&root, "gr-rt") else {
            let _ = std::fs::remove_dir_all(&root);
            return;
        };
        let real_rt = std::fs::read_link(gr_rt.join("src/runtime")).expect("read runtime link");
        std::fs::remove_file(gr_rt.join("src/runtime")).expect("rm runtime link");
        std::fs::create_dir_all(gr_rt.join("src/runtime")).expect("mkdir runtime");
        for entry in std::fs::read_dir(&real_rt).expect("read real runtime") {
            let entry = entry.expect("entry");
            symlink(
                entry.path(),
                gr_rt.join("src/runtime").join(entry.file_name()),
            )
            .expect("symlink runtime file");
        }
        let main_app = root.join("zero-main");
        std::fs::create_dir_all(&main_app).expect("mkdir zero-main");
        std::fs::write(
            main_app.join("go.mod"),
            "module example.org/zeromain\n\ngo 1.22\n",
        )
        .expect("mod");
        std::fs::write(main_app.join("main.go"), "package main\n\nfunc main() {}\n")
            .expect("main.go");

        let base_rt_vars = || {
            vec![
                ("CGO_ENABLED".to_string(), "0".into()),
                ("GOPROXY".to_string(), "off".into()),
                ("GOSUMDB".to_string(), "off".into()),
                ("GOWORK".to_string(), "off".into()),
                ("GOROOT".to_string(), gr_rt.clone().into_os_string()),
                (
                    "GOCACHE".to_string(),
                    root.join("gc-zero-main").into_os_string(),
                ),
            ]
        };
        {
            let _env = crate::analyze::helper::test_override_go_env(base_rt_vars());
            let cx = Cx::new(main_app.clone());
            let warmed = GoGin::new()
                .inputs(["."])
                .load(&cx, Some(&store))
                .expect("warm zero-import package main");
            assert!(warmed.diagnostics.is_empty(), "{:?}", warmed.diagnostics);
            assert_eq!(go_gin_cache_entries(&cx).len(), 1);
            assert!(store_dir.join("sources").join("go-gin").exists());
        }

        // Now add a FIFO inside GOROOT/src/runtime — both warm local cache and warm Store must
        // invalidate and fail fast with CoreError::Config.
        mkfifo_at(&gr_rt.join("src/runtime/blocked.go"));
        assert_fifo_config_err_real_go(
            main_app.clone(),
            &[],
            &[],
            base_rt_vars(),
            store_dir.clone(),
            "zero-import package main warm local cache invalidates on GOROOT/src/runtime FIFO",
        );
        let _ = std::fs::remove_dir_all(main_app.join(".gnr8"));
        assert_fifo_config_err_real_go(
            main_app,
            &[],
            &[],
            base_rt_vars(),
            store_dir,
            "zero-import package main warm Store invalidates on GOROOT/src/runtime FIFO",
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn go_gin_r32_overlapping_replace_subpackage_and_external_nested_go_mod_boundary() {
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-r32-overlap-nested-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let core = root.join("core");
        let ext = root.join("ext");
        std::fs::create_dir_all(core.join("sub")).expect("mkdir core/sub");
        std::fs::create_dir_all(ext.join("nested")).expect("mkdir ext/nested");
        let root = std::fs::canonicalize(&root).expect("canon");
        let core = root.join("core");
        let ext = root.join("ext");

        std::fs::write(
            core.join("go.mod"),
            "module example.org/p\n\ngo 1.22\n\nrequire example.org/p/sub v0.0.0\n\nreplace example.org/p/sub => ../ext\n",
        )
        .expect("core go.mod");
        std::fs::write(core.join("p.go"), "package p\n").expect("p.go");
        std::fs::write(ext.join("go.mod"), "module example.org/p/sub\n\ngo 1.22\n")
            .expect("ext go.mod");
        std::fs::write(ext.join("x.go"), "package sub\n").expect("ext/x.go");
        std::fs::write(ext.join("nested/y.go"), "package nested\n").expect("ext/nested/y.go");

        let cx = Cx::new(core.clone());
        let surface = super::go_gin_scope_surface_with(&core, &cx, true).expect("surface");
        let covered = super::collect_go_pattern_covered_dirs(
            &core,
            &surface,
            &["example.org/p/...".to_string()],
        );
        let norm_ext = super::normalize_lexical_go_path(&ext);
        let norm_ext_nested = super::normalize_lexical_go_path(&ext.join("nested"));
        assert!(
            !covered.contains(&norm_ext),
            "empty core/sub must shadow ../ext itself in wildcard coverage"
        );
        assert!(
            covered.contains(&norm_ext_nested),
            "empty core/sub must NOT shadow unshadowed ../ext/nested subpackage"
        );

        // Creating empty `core/sub/nested` shadows `../ext/nested` per directory.
        std::fs::create_dir_all(core.join("sub/nested")).expect("mkdir core/sub/nested");
        let covered_shadowed = super::collect_go_pattern_covered_dirs(
            &core,
            &surface,
            &["example.org/p/...".to_string()],
        );
        assert!(!covered_shadowed.contains(&norm_ext_nested));
        std::fs::remove_dir(core.join("sub/nested")).expect("rmdir core/sub/nested");

        // Adding a nested `core/sub/go.mod` stops `core/sub` from shadowing `../ext`.
        std::fs::write(
            core.join("sub/go.mod"),
            "module example.org/nested\n\ngo 1.22\n",
        )
        .expect("nested core/sub/go.mod");
        let covered_unshadowed = super::collect_go_pattern_covered_dirs(
            &core,
            &surface,
            &["example.org/p/...".to_string()],
        );
        assert!(covered_unshadowed.contains(&norm_ext));
        assert!(covered_unshadowed.contains(&norm_ext_nested));
        std::fs::remove_file(core.join("sub/go.mod")).expect("rm core/sub/go.mod");

        // 2. Restored nested `go.mod` inside an external replacement `../ext/nested/go.mod` must
        //    cause `verify_go_gin_cache_bracket` to decline caching when `../ext/nested` was loaded
        //    while `../ext/nested/go.mod` was temporarily absent.
        std::fs::write(
            ext.join("nested/go.mod"),
            "module example.org/extnested\n\ngo 1.22\n",
        )
        .expect("ext/nested/go.mod");
        let before = super::go_gin_scope_surface_with(&core, &cx, true).expect("before");
        let before_pattern_dirs = super::relative_pattern_dir_presence_digest(
            &core,
            &["example.org/p/...".to_string()],
            &["example.org/p/...".to_string()],
        )
        .expect("before pattern dirs");
        let pre_reps = super::snapshot_external_replacement_digests(&before, &cx.project_root)
            .expect("pre rep digests");
        let sha = |p: &std::path::Path| {
            let bytes = std::fs::read(p).expect("read");
            crate::analyze::helper::ParsedLocalFileDigest {
                path: p.to_string_lossy().into_owned(),
                sha256: super::sha256_hex(&bytes),
            }
        };
        let reported = vec![
            sha(&core.join("go.mod")),
            sha(&core.join("p.go")),
            sha(&ext.join("go.mod")),
            sha(&ext.join("nested/y.go")),
        ];
        let r32_dirs = vec![
            core.to_string_lossy().into_owned(),
            ext.join("nested").to_string_lossy().into_owned(),
        ];
        let bracket = super::verify_go_gin_cache_bracket(
            &core,
            &cx,
            &before,
            &before_pattern_dirs,
            Some(&pre_reps),
            "example.org/p",
            &["example.org/p".to_string(), "example.org/p/sub".to_string()],
            &r32_dirs,
            &r32_dirs,
            &r32_dirs,
            &[
                "example.org/p".to_string(),
                "example.org/p/sub/nested".to_string(),
            ],
            &reported,
            &[],
            false,
            Some(before.main_vendor_dir_present),
            &before_pattern_dirs,
            &["example.org/p/...".to_string()],
            &["example.org/p/...".to_string()],
        );
        assert!(
            bracket.is_none(),
            "loaded package dir inside undeclared nested external replacement go.mod must decline caching"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    #[allow(clippy::too_many_lines)]
    fn go_gin_r33_per_scope_roots_go_mod_ignore_and_symlinked_filenames() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!(
            "gnr8-go-r33-roots-ignore-sym-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let core = root.join("core");
        let ext = root.join("ext");
        std::fs::create_dir_all(core.join("sub")).expect("mkdir core/sub");
        std::fs::create_dir_all(ext.join("nested")).expect("mkdir ext/nested");
        let root = std::fs::canonicalize(&root).expect("canon");
        let core = root.join("core");
        let ext = root.join("ext");

        // 1. `ignore ./sub` in `core/go.mod` means empty `core/sub` does NOT shadow `../ext`,
        //    and `ignore ./nested` in `ext/go.mod` excludes `../ext/nested` from wildcard walks.
        std::fs::write(
            core.join("go.mod"),
            concat!(
                "module example.org/p\n\ngo 1.25\n\n",
                "ignore ./sub\n\n",
                "require example.org/p/sub v0.0.0\n\n",
                "replace example.org/p/sub => ../ext\n",
            ),
        )
        .expect("core go.mod");
        std::fs::write(
            core.join("p.go"),
            "package p\n\nimport _ \"example.org/p/sub\"\n\ntype Core struct{}\n",
        )
        .expect("core p.go");
        std::fs::write(
            ext.join("go.mod"),
            "module example.org/p/sub\n\ngo 1.25\n\nignore ./nested\n",
        )
        .expect("ext go.mod");
        std::fs::write(ext.join("x.go"), "package sub\n\ntype Ext struct{}\n").expect("ext x.go");
        std::fs::write(ext.join("nested/y.go"), "package nested\n").expect("ext nested/y.go");

        let cx = Cx::new(core.clone());
        let surface = super::go_gin_scope_surface_with(&core, &cx, true).expect("surface");
        let covered = super::collect_go_pattern_covered_dirs(
            &core,
            &surface,
            &["example.org/p/...".to_string()],
        );
        let norm_ext = super::normalize_lexical_go_path(&ext);
        let norm_ext_nested = super::normalize_lexical_go_path(&ext.join("nested"));
        assert!(
            covered.contains(&norm_ext),
            "ignore ./sub in core/go.mod must stop core/sub from shadowing ../ext"
        );
        assert!(
            !covered.contains(&norm_ext_nested),
            "ignore ./nested in ext/go.mod must exclude ../ext/nested from wildcard walks"
        );

        // 2. Per-scope root membership: remove `core/sub`, leave `../ext` imported transitively
        //    (`loaded_package_dirs` has both `core` and `../ext` and every file digest matches),
        //    but `loaded_schema_root_dirs` has ONLY `core` (simulating `core/sub` temporarily
        //    shadowing `../ext` during extraction) -> MUST decline caching!
        std::fs::remove_dir(core.join("sub")).expect("rm core/sub");
        std::fs::write(
            core.join("go.mod"),
            concat!(
                "module example.org/p\n\ngo 1.25\n\n",
                "require example.org/p/sub v0.0.0\n\n",
                "replace example.org/p/sub => ../ext\n",
            ),
        )
        .expect("core go.mod without ignore");
        std::fs::write(ext.join("go.mod"), "module example.org/p/sub\n\ngo 1.25\n")
            .expect("ext go.mod without ignore");
        std::fs::remove_dir_all(ext.join("nested")).expect("rm ext/nested");

        let before = super::go_gin_scope_surface_with(&core, &cx, true).expect("before");
        let pat_wild = vec!["example.org/p/...".to_string()];
        let pat_rel = vec!["./...".to_string()];
        let pat_dirs = super::relative_pattern_dir_presence_digest(&core, &pat_rel, &pat_wild)
            .expect("pat dirs");
        let pre_reps =
            super::snapshot_external_replacement_digests(&before, &cx.project_root).expect("pre");
        let sha = |p: &std::path::Path| {
            let bytes = std::fs::read(p).expect("read");
            crate::analyze::helper::ParsedLocalFileDigest {
                path: p.to_string_lossy().into_owned(),
                sha256: super::sha256_hex(&bytes),
            }
        };
        let reported = vec![
            sha(&core.join("go.mod")),
            sha(&core.join("p.go")),
            sha(&ext.join("go.mod")),
            sha(&ext.join("x.go")),
        ];
        let all_dirs = vec![
            core.to_string_lossy().into_owned(),
            ext.to_string_lossy().into_owned(),
        ];
        let core_only = vec![core.to_string_lossy().into_owned()];
        let loaded_mods = vec!["example.org/p".to_string(), "example.org/p/sub".to_string()];
        let loaded_paths = vec!["example.org/p".to_string(), "example.org/p/sub".to_string()];

        // Missing `../ext` from `loaded_schema_root_dirs` even though `../ext` is in
        // `loaded_package_dirs` and `loaded_parsed_local_files` MUST decline caching.
        assert!(
            super::verify_go_gin_cache_bracket(
                &core,
                &cx,
                &before,
                &pat_dirs,
                Some(&pre_reps),
                "example.org/p",
                &loaded_mods,
                &all_dirs,
                &core_only,
                &core_only,
                &loaded_paths,
                &reported,
                &[],
                false,
                Some(before.main_vendor_dir_present),
                &pat_dirs,
                &pat_rel,
                &pat_wild,
            )
            .is_none(),
            "transitively imported replacement missing from loaded_schema_root_dirs must decline caching"
        );
        // When `loaded_route_root_dirs = [core]` and `loaded_schema_root_dirs = [core, ../ext]`,
        // matching the exact separate scopes, caching succeeds.
        assert!(
            super::verify_go_gin_cache_bracket(
                &core,
                &cx,
                &before,
                &pat_dirs,
                Some(&pre_reps),
                "example.org/p",
                &loaded_mods,
                &all_dirs,
                &core_only,
                &all_dirs,
                &loaded_paths,
                &reported,
                &[],
                false,
                Some(before.main_vendor_dir_present),
                &pat_dirs,
                &pat_rel,
                &pat_wild,
            )
            .is_some(),
            "matching per-scope route and schema roots must pass bracket"
        );

        // 3. Symlinked filenames (`Thing_test.go -> thing_test.go` and `dupe.go -> p.go`) must
        //    NEVER satisfy `path_reported` via canonicalizing the file leaf onto its target.
        let thing_test = core.join("thing_test.go");
        std::fs::write(&thing_test, "package p\n").expect("write thing_test.go");
        symlink(&thing_test, core.join("Thing_test.go")).expect("symlink Thing_test.go");
        let before_sym_test =
            super::go_gin_scope_surface_with(&core, &cx, true).expect("before sym test");
        let pre_reps_sym_test =
            super::snapshot_external_replacement_digests(&before_sym_test, &cx.project_root)
                .expect("pre sym test");
        let mut reported_only_target = reported.clone();
        reported_only_target.push(sha(&thing_test));
        assert!(
            super::verify_go_gin_cache_bracket(
                &core,
                &cx,
                &before_sym_test,
                &pat_dirs,
                Some(&pre_reps_sym_test),
                "example.org/p",
                &loaded_mods,
                &all_dirs,
                &core_only,
                &all_dirs,
                &loaded_paths,
                &reported_only_target,
                &[],
                false,
                Some(before_sym_test.main_vendor_dir_present),
                &pat_dirs,
                &pat_rel,
                &pat_wild,
            )
            .is_none(),
            "restored Thing_test.go -> thing_test.go symlink must decline caching when only thing_test.go was reported"
        );
        std::fs::remove_file(core.join("Thing_test.go")).expect("rm Thing_test.go");
        std::fs::remove_file(&thing_test).expect("rm thing_test.go");

        symlink(core.join("p.go"), core.join("dupe.go")).expect("symlink dupe.go");
        let before_dupe = super::go_gin_scope_surface_with(&core, &cx, true).expect("before dupe");
        let pre_reps_dupe =
            super::snapshot_external_replacement_digests(&before_dupe, &cx.project_root)
                .expect("pre dupe");
        assert!(
            super::verify_go_gin_cache_bracket(
                &core,
                &cx,
                &before_dupe,
                &pat_dirs,
                Some(&pre_reps_dupe),
                "example.org/p",
                &loaded_mods,
                &all_dirs,
                &core_only,
                &all_dirs,
                &loaded_paths,
                &reported,
                &[],
                false,
                Some(before_dupe.main_vendor_dir_present),
                &pat_dirs,
                &pat_rel,
                &pat_wild,
            )
            .is_none(),
            "restored dupe.go -> p.go symlink must decline caching when only p.go was reported"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn go_gin_r34_ignore_normalization_vendor_dir_and_intermediate_wildcard() {
        // 1. Intermediate `/.../` must never collapse to `/`, and `vendor` exclusion must match
        //    `cmd/internal/pkgpattern.MatchPattern`.
        assert!(!super::match_go_wildcard_pattern("./.../api", "./api"));
        assert!(super::match_go_wildcard_pattern("./.../api", "./v1/api"));
        assert!(!super::match_go_wildcard_pattern(
            "example.org/app/.../api",
            "example.org/app/api"
        ));
        assert!(super::match_go_wildcard_pattern(
            "example.org/app/.../api",
            "example.org/app/v1/api"
        ));
        assert!(super::match_go_wildcard_pattern("./...", "./pkg/vendor"));
        assert!(!super::match_go_wildcard_pattern(
            "./...",
            "./pkg/vendor/sub"
        ));
        assert!(super::match_go_wildcard_pattern(
            "./pkg/vendor/...",
            "./pkg/vendor"
        ));
        assert!(super::match_go_wildcard_pattern(
            "./pkg/vendor/...",
            "./pkg/vendor/sub"
        ));

        let root = std::env::temp_dir().join(format!(
            "gnr8-go-r34-ignore-vendor-wild-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let app = root.join("app");
        for d in [
            app.join("sub"),
            app.join("foo/bar"),
            app.join("vendor/sub"),
            app.join("pkg/vendor/sub"),
            app.join("api"),
            app.join("v1/api"),
        ] {
            std::fs::create_dir_all(&d).expect("mkdir");
        }
        let root = std::fs::canonicalize(&root).expect("canon");
        let app = root.join("app");

        // 2. `ignore "sub//"` and `ignore "foo\\bar"` must NOT exclude `sub` or `foo/bar` on
        //    POSIX, and `vendor` / `pkg/vendor` themselves MUST be included by `./...` and
        //    `example.org/app/...` while `vendor/sub` and `pkg/vendor/sub` are pruned.
        std::fs::write(
            app.join("go.mod"),
            "module example.org/app\n\ngo 1.25\n\nignore \"sub//\"\nignore \"foo\\\\bar\"\n",
        )
        .expect("go.mod");
        std::fs::write(app.join("a.go"), "package app\n\ntype Root struct{}\n").expect("a.go");
        std::fs::write(app.join("sub/s.go"), "package sub\n\ntype Sub struct{}\n").expect("s.go");
        std::fs::write(
            app.join("foo/bar/b.go"),
            "package bar\n\ntype Bar struct{}\n",
        )
        .expect("b.go");
        std::fs::write(
            app.join("vendor/v.go"),
            "package vendor\n\ntype RootVendor struct{}\n",
        )
        .expect("v.go");
        std::fs::write(app.join("vendor/sub/vs.go"), "package sub\n").expect("vs.go");
        std::fs::write(
            app.join("pkg/vendor/pv.go"),
            "package vendor\n\ntype PkgVendor struct{}\n",
        )
        .expect("pv.go");
        std::fs::write(app.join("pkg/vendor/sub/pvs.go"), "package sub\n").expect("pvs.go");
        std::fs::write(
            app.join("api/a.go"),
            "package api\n\ntype TopApi struct{}\n",
        )
        .expect("api/a.go");
        std::fs::write(
            app.join("v1/api/v.go"),
            "package api\n\ntype V1Api struct{}\n",
        )
        .expect("v1/api/v.go");

        let cx = Cx::new(app.clone());
        let surface = super::go_gin_scope_surface_with(&app, &cx, true).expect("surface");
        let norm = |p: std::path::PathBuf| super::normalize_lexical_go_path(&p);

        let cov_rel =
            super::collect_go_pattern_covered_dirs(&app, &surface, &["./...".to_string()]);
        assert!(
            cov_rel.contains(&norm(app.join("sub"))),
            "ignore \"sub//\" must NOT exclude app/sub"
        );
        if cfg!(not(windows)) {
            assert!(
                cov_rel.contains(&norm(app.join("foo/bar"))),
                "ignore \"foo\\\\bar\" on POSIX must NOT exclude app/foo/bar"
            );
        }
        assert!(
            cov_rel.contains(&norm(app.join("vendor")))
                && cov_rel.contains(&norm(app.join("pkg/vendor"))),
            "./... must cover vendor and pkg/vendor themselves"
        );
        assert!(
            !cov_rel.contains(&norm(app.join("vendor/sub")))
                && !cov_rel.contains(&norm(app.join("pkg/vendor/sub"))),
            "./... must prune vendor descendants"
        );

        let cov_mod = super::collect_go_pattern_covered_dirs(
            &app,
            &surface,
            &["example.org/app/...".to_string()],
        );
        assert!(
            cov_mod.contains(&norm(app.join("vendor")))
                && cov_mod.contains(&norm(app.join("pkg/vendor"))),
            "example.org/app/... must cover vendor and pkg/vendor themselves"
        );
        assert!(
            !cov_mod.contains(&norm(app.join("vendor/sub")))
                && !cov_mod.contains(&norm(app.join("pkg/vendor/sub"))),
            "example.org/app/... must prune vendor descendants"
        );

        let cov_rel_pv = super::collect_go_pattern_covered_dirs(
            &app,
            &surface,
            &["./pkg/vendor/...".to_string()],
        );
        assert!(
            cov_rel_pv.contains(&norm(app.join("pkg/vendor")))
                && cov_rel_pv.contains(&norm(app.join("pkg/vendor/sub"))),
            "./pkg/vendor/... must cover both pkg/vendor and pkg/vendor/sub"
        );
        let cov_mod_pv = super::collect_go_pattern_covered_dirs(
            &app,
            &surface,
            &["example.org/app/pkg/vendor/...".to_string()],
        );
        assert!(
            cov_mod_pv.contains(&norm(app.join("pkg/vendor")))
                && !cov_mod_pv.contains(&norm(app.join("pkg/vendor/sub"))),
            "example.org/app/pkg/vendor/... must cover pkg/vendor only"
        );

        let cov_intermediate =
            super::collect_go_pattern_covered_dirs(&app, &surface, &["./.../api".to_string()]);
        assert!(
            !cov_intermediate.contains(&norm(app.join("api")))
                && cov_intermediate.contains(&norm(app.join("v1/api"))),
            "./.../api must cover only v1/api, not api"
        );

        // 3. Bracket verification: if `pkg/vendor/pv.go` or `sub/s.go` was missing during load and
        //    restored before commit, `verify_go_gin_cache_bracket` MUST decline caching.
        let pat_rel = vec!["./...".to_string()];
        let pat_dirs = super::relative_pattern_dir_presence_digest(&app, &pat_rel, &pat_rel)
            .expect("pat dirs");
        let pre_reps =
            super::snapshot_external_replacement_digests(&surface, &cx.project_root).expect("pre");
        let sha = |p: &std::path::Path| {
            let bytes = std::fs::read(p).expect("read");
            crate::analyze::helper::ParsedLocalFileDigest {
                path: p.to_string_lossy().into_owned(),
                sha256: super::sha256_hex(&bytes),
            }
        };
        let app_dir = app.to_string_lossy().into_owned();
        let reported_only_root = vec![sha(&app.join("go.mod")), sha(&app.join("a.go"))];
        assert!(
            super::verify_go_gin_cache_bracket(
                &app,
                &cx,
                &surface,
                &pat_dirs,
                Some(&pre_reps),
                "example.org/app",
                &["example.org/app".to_string()],
                std::slice::from_ref(&app_dir),
                std::slice::from_ref(&app_dir),
                std::slice::from_ref(&app_dir),
                &["example.org/app".to_string()],
                &reported_only_root,
                &[],
                false,
                Some(surface.main_vendor_dir_present),
                &pat_dirs,
                &pat_rel,
                &pat_rel,
            )
            .is_none(),
            "omitting unignored sub/s.go and pkg/vendor/pv.go must decline caching"
        );

        // 4. End-to-end extraction with `./.../api` when BOTH `api` and `v1/api` exist must
        //    populate the cache cleanly instead of discarding a valid cacheable extraction.
        let mid_app = root.join("mid_app");
        std::fs::create_dir_all(mid_app.join("api")).expect("mkdir mid api");
        std::fs::create_dir_all(mid_app.join("v1/api")).expect("mkdir mid v1/api");
        std::fs::write(
            mid_app.join("go.mod"),
            "module example.org/mid\n\ngo 1.25\n",
        )
        .expect("mid go.mod");
        std::fs::write(
            mid_app.join("api/a.go"),
            "package api\n\ntype TopOnly struct { X string `json:\"x\"` }\n",
        )
        .expect("mid api/a.go");
        std::fs::write(
            mid_app.join("v1/api/v.go"),
            "package api\n\ntype V1Only struct { Y string `json:\"y\"` }\n",
        )
        .expect("mid v1/api/v.go");
        let mid_cx = Cx::new(mid_app.clone());
        let mid_store = crate::store::Store::at(root.join("mid_store"));
        let g1 = GoGin::new()
            .inputs(["."])
            .route_packages(["./.../api"])
            .schema_packages(["./.../api"])
            .load(&mid_cx, Some(&mid_store))
            .expect("extract mid_app");
        let schema_names: Vec<&str> = g1.schemas.iter().map(|s| s.name.as_str()).collect();
        assert!(
            schema_names.contains(&"V1Only") && !schema_names.contains(&"TopOnly"),
            "Go ./.../api must extract only V1Only, got {schema_names:?}"
        );
        assert_eq!(
            go_gin_cache_entries(&mid_cx).len(),
            1,
            "./.../api with both api and v1/api must write a cache entry instead of declining"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn go_gin_r35_empty_local_closure_manifests_and_quoted_ignore() {
        let root = std::env::temp_dir().join(format!(
            "gnr8-go-r35-empty-manifest-quote-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let app = root.join("app");
        for d in [app.join("ignore"), app.join("sub"), app.join("vendor")] {
            std::fs::create_dir_all(&d).expect("mkdir");
        }
        let root = std::fs::canonicalize(&root).expect("canon");
        let app = root.join("app");

        // 1. Quoted `ignore "("` followed by `ignore sub` must exclude `sub` and keep `ignore/`.
        std::fs::write(
            app.join("go.mod"),
            "module example.org/app\n\ngo 1.25\n\nignore \"(\"\nignore sub\nignore (\n\t\")\"\n)\n",
        )
        .expect("go.mod");
        std::fs::write(
            app.join("a.go"),
            "package app\n\ntype Root struct { A string `json:\"a\"` }\n",
        )
        .expect("a.go");
        std::fs::write(
            app.join("ignore/i.go"),
            "package ignore\n\ntype KeepIgnoreDir struct { B string `json:\"b\"` }\n",
        )
        .expect("ignore/i.go");
        std::fs::write(app.join("sub/s.go"), "package sub\n\ntype Sub struct{}\n")
            .expect("sub/s.go");
        std::fs::write(
            app.join("vendor/v.go"),
            "package vendor\n\ntype RootVendor struct { V string `json:\"v\"` }\n",
        )
        .expect("vendor/v.go");

        let cx = Cx::new(app.clone());
        let surface = super::go_gin_scope_surface_with(&app, &cx, true).expect("surface");
        let norm = |p: std::path::PathBuf| super::normalize_lexical_go_path(&p);
        let cov = super::collect_go_pattern_covered_dirs(&app, &surface, &["./...".to_string()]);
        assert!(
            cov.contains(&norm(app.join("ignore"))),
            "quoted ignore \"(\" must NOT exclude ignore/"
        );
        assert!(
            !cov.contains(&norm(app.join("sub"))),
            "ignore sub after quoted ignore \"(\" must exclude sub/"
        );

        // 2. Dependency-free automatic vendor mode (with `vendor/v.go` and legitimately absent
        //    `vendor/modules.txt`) MUST cache cleanly end-to-end (R34 bonus perf issue).
        let store = crate::store::Store::at(root.join("store"));
        let extracted = GoGin::new()
            .inputs(["."])
            .load(&cx, Some(&store))
            .expect("extract dependency-free vendor fixture");
        let names: Vec<&str> = extracted.schemas.iter().map(|s| s.name.as_str()).collect();
        assert!(
            names.contains(&"KeepIgnoreDir") && names.contains(&"RootVendor"),
            "expected KeepIgnoreDir and RootVendor, got {names:?}"
        );
        assert_eq!(
            go_gin_cache_entries(&cx).len(),
            1,
            "dependency-free automatic vendor mode with absent vendor/modules.txt must populate local cache"
        );

        // 3. Empty `loaded_package_dirs` (e.g. a remote package remained loaded while the sole
        //    local `.go` file temporarily vanished and returned before commit) MUST decline caching.
        let pat_rel = vec!["./...".to_string()];
        let pat_dirs = super::relative_pattern_dir_presence_digest(&app, &pat_rel, &pat_rel)
            .expect("pat dirs");
        let pre_reps =
            super::snapshot_external_replacement_digests(&surface, &cx.project_root).expect("pre");
        let sha = |p: &std::path::Path| {
            let bytes = std::fs::read(p).expect("read");
            crate::analyze::helper::ParsedLocalFileDigest {
                path: p.to_string_lossy().into_owned(),
                sha256: super::sha256_hex(&bytes),
            }
        };
        let reported_mod_only = vec![sha(&app.join("go.mod"))];
        assert!(
            super::verify_go_gin_cache_bracket(
                &app,
                &cx,
                &surface,
                &pat_dirs,
                Some(&pre_reps),
                "example.org/app",
                &["example.org/app".to_string(), "example.org/remote".to_string()],
                &[],
                &[],
                &[],
                &["example.org/remote".to_string()],
                &reported_mod_only,
                &[],
                false,
                Some(surface.main_vendor_dir_present),
                &pat_dirs,
                &pat_rel,
                &pat_rel,
            )
            .is_none(),
            "empty loaded_package_dirs with unverified local .go files on disk must decline caching"
        );

        // 4. Unreported `go.sum` or `vendor/modules.txt` present on disk MUST decline caching.
        std::fs::write(app.join("go.sum"), "example.org/remote v1.0.0 h1:abc=\n").expect("go.sum");
        let surface_sum = super::go_gin_scope_surface_with(&app, &cx, true).expect("surface sum");
        let all_local_without_sum = vec![
            sha(&app.join("go.mod")),
            sha(&app.join("a.go")),
            sha(&app.join("ignore/i.go")),
            sha(&app.join("vendor/v.go")),
        ];
        let loaded_dirs = vec![
            app.to_string_lossy().into_owned(),
            app.join("ignore").to_string_lossy().into_owned(),
            app.join("vendor").to_string_lossy().into_owned(),
        ];
        let loaded_paths = vec![
            "example.org/app".to_string(),
            "example.org/app/ignore".to_string(),
            "example.org/app/vendor".to_string(),
        ];
        assert!(
            super::verify_go_gin_cache_bracket(
                &app,
                &cx,
                &surface_sum,
                &pat_dirs,
                Some(&pre_reps),
                "example.org/app",
                &["example.org/app".to_string()],
                &loaded_dirs,
                &loaded_dirs,
                &loaded_dirs,
                &loaded_paths,
                &all_local_without_sum,
                &[],
                false,
                Some(surface_sum.main_vendor_dir_present),
                &pat_dirs,
                &pat_rel,
                &pat_rel,
            )
            .is_none(),
            "present go.sum omitted from loaded_parsed_local_files must decline caching"
        );
        let mut with_sum = all_local_without_sum.clone();
        with_sum.push(sha(&app.join("go.sum")));
        assert!(
            super::verify_go_gin_cache_bracket(
                &app,
                &cx,
                &surface_sum,
                &pat_dirs,
                Some(&pre_reps),
                "example.org/app",
                &["example.org/app".to_string()],
                &loaded_dirs,
                &loaded_dirs,
                &loaded_dirs,
                &loaded_paths,
                &with_sum,
                &[],
                false,
                Some(surface_sum.main_vendor_dir_present),
                &pat_dirs,
                &pat_rel,
                &pat_rel,
            )
            .is_some(),
            "verified go.sum included in loaded_parsed_local_files must pass bracket"
        );

        std::fs::write(app.join("vendor/modules.txt"), "## explicit; go 1.25\n")
            .expect("modules.txt");
        let surface_vend = super::go_gin_scope_surface_with(&app, &cx, true).expect("surface vend");
        assert!(
            super::verify_go_gin_cache_bracket(
                &app,
                &cx,
                &surface_vend,
                &pat_dirs,
                Some(&pre_reps),
                "example.org/app",
                &["example.org/app".to_string()],
                &loaded_dirs,
                &loaded_dirs,
                &loaded_dirs,
                &loaded_paths,
                &with_sum,
                &[],
                false,
                Some(surface_vend.main_vendor_dir_present),
                &pat_dirs,
                &pat_rel,
                &pat_rel,
            )
            .is_none(),
            "present vendor/modules.txt omitted from loaded_parsed_local_files must decline caching"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn r36_empty_vendor_removal_and_temporary_wildcard_dir_decline_caching() {
        let root = std::env::temp_dir().join(format!(
            "gnr8-r36-vendor-pat-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        ));
        let app = root.join("app");
        let store_dir = root.join("store");
        let gomodcache = root.join("gomodcache");
        let rem_dir = gomodcache.join("example.org/rem@v1.0.0");
        let rem_dl = gomodcache.join("cache/download/example.org/rem/@v");
        std::fs::create_dir_all(&app).expect("mkdir app");
        std::fs::create_dir_all(&store_dir).expect("mkdir store");
        std::fs::create_dir_all(&rem_dir).expect("mkdir rem");
        std::fs::create_dir_all(&rem_dl).expect("mkdir rem dl");
        std::fs::write(
            rem_dir.join("go.mod"),
            "module example.org/rem\n\ngo 1.22\n",
        )
        .expect("rem go.mod");
        std::fs::write(rem_dir.join("rem.go"), "package rem\n\ntype R struct{}\n").expect("rem.go");
        std::fs::write(
            rem_dl.join("v1.0.0.mod"),
            "module example.org/rem\n\ngo 1.22\n",
        )
        .expect("rem v1.0.0.mod");
        std::fs::write(
            rem_dl.join("v1.0.0.ziphash"),
            "h1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=\n",
        )
        .expect("rem ziphash");

        std::fs::write(
            app.join("go.mod"),
            "module example.org/app\n\ngo 1.22\n\nrequire example.org/rem v1.0.0\n",
        )
        .expect("app go.mod");
        std::fs::write(
            app.join("go.sum"),
            "example.org/rem v1.0.0 h1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=\nexample.org/rem v1.0.0/go.mod h1:PtLj2Pppg5AqHV5E8Et2db4kjqWfx5MP/m2AxLIqK1c=\n",
        )
        .expect("app go.sum");
        std::fs::write(
            app.join("a.go"),
            "package app\n\nimport _ \"example.org/rem\"\n\ntype A struct{}\n",
        )
        .expect("a.go");
        std::fs::create_dir_all(app.join("vendor")).expect("mkdir empty vendor");

        let root = std::fs::canonicalize(&root).expect("canon root");
        let app = root.join("app");
        let store_dir = root.join("store");
        let gomodcache = root.join("gomodcache");

        let cx = Cx::new(app.clone());
        let store = crate::store::Store::at(store_dir.clone());
        // Pre-warm the compiled `goextract` binary into `store` with the host's real GOMODCACHE
        // before overriding `GOMODCACHE` + `GOPROXY=off` for the target module under test.
        let _ = crate::analyze::helper::goextract_identity(&app.to_string_lossy(), Some(&store))
            .expect("prewarm goextract binary in store");

        let _iso_guard = crate::analyze::helper::test_isolate_ambient_cgo_env();
        let _env_guard = crate::analyze::helper::test_override_go_env(vec![
            ("GOWORK".to_string(), std::ffi::OsString::from("off")),
            ("GOFLAGS".to_string(), std::ffi::OsString::from("")),
            (
                "GOMODCACHE".to_string(),
                gomodcache.as_os_str().to_os_string(),
            ),
            ("GOPROXY".to_string(), std::ffi::OsString::from("off")),
            ("GOSUMDB".to_string(), std::ffi::OsString::from("off")),
        ]);
        let pat_dot = vec![".".to_string()];

        // 1. Finding 1 (temporary removal of empty `vendor/` with a required remote dependency):
        //    Fresh extraction with empty `vendor/` fails with `source.load.failed` (inconsistent
        //    vendoring). If empty `vendor/` is temporarily removed only during `goextract` and
        //    restored before `commit_go_gin_cache`, `loaded_vendor_dir_present` (Some(false))
        //    disagrees with `after.main_vendor_dir_present` (true), so NEITHER local cache NOR
        //    Store persists the clean graph.
        let extractor =
            crate::analyze::helper::goextract_identity(&app.to_string_lossy(), Some(&store))
                .expect("extractor");
        let surface_before = super::go_gin_scope_surface(&app, &cx).expect("before surface");
        assert!(surface_before.main_vendor_dir_present);
        let key_vendor = super::go_gin_cache_key_for_load(
            &app,
            &pat_dot,
            &pat_dot,
            &extractor,
            &cx,
            Some(&surface_before),
        )
        .expect("cache key with empty vendor");
        let pre_reps =
            super::snapshot_external_replacement_digests(&surface_before, &cx.project_root)
                .expect("pre reps");
        let local_binding = super::LocalProvenanceBinding::new(
            &surface_before.canon_project_root,
            extractor.goroot(),
            extractor.gomodcache(),
        );

        // Temporarily remove empty `vendor/` ONLY during extraction, then restore it before commit.
        std::fs::remove_dir(app.join("vendor")).expect("temporarily remove empty vendor");
        let loaded_without_vendor = crate::analyze::build_go_graph_with_package_scopes(
            &app.to_string_lossy(),
            &extractor,
            &pat_dot,
            &pat_dot,
        )
        .expect("extract while vendor temporarily absent");
        assert!(
            !loaded_without_vendor
                .graph
                .diagnostics
                .iter()
                .any(|d| d.code.starts_with("source.load.")),
            "extraction while vendor/ absent must succeed cleanly: {:?}",
            loaded_without_vendor.graph.diagnostics
        );
        assert_eq!(
            loaded_without_vendor.loaded_vendor_dir_present,
            Some(false),
            "goextract must report loaded_vendor_dir_present=false when vendor/ was absent"
        );
        std::fs::create_dir_all(app.join("vendor")).expect("restore empty vendor");

        super::commit_go_gin_cache(
            &app,
            &cx,
            Some(&store),
            &surface_before,
            &key_vendor,
            Some(&pre_reps),
            &extractor,
            Some(&local_binding),
            &loaded_without_vendor,
            &pat_dot,
            &pat_dot,
        );
        assert!(
            go_gin_cache_entries(&cx).is_empty(),
            "temporary empty vendor/ removal must never populate local cache"
        );
        assert!(
            super::load_go_gin_cache(
                &cx,
                &key_vendor.key,
                Some(&store),
                Some(&surface_before),
                Some(&local_binding),
            )
            .is_none(),
            "temporary empty vendor/ removal must never populate Store"
        );
        // Subsequent real load with empty vendor/ still fails with inconsistent vendoring.
        let src_dot = GoGin::new()
            .inputs(["."])
            .route_packages(["."])
            .schema_packages(["."]);
        let fresh_vendor_err = src_dot
            .load(&cx, Some(&store))
            .expect_err("fresh load with empty vendor and required remote dep must fail");
        assert!(
            matches!(
                &fresh_vendor_err,
                crate::CoreError::HelperExit { stderr, .. } if stderr.contains("inconsistent vendoring")
            ),
            "expected HelperExit with inconsistent vendoring, got {fresh_vendor_err:?}"
        );

        // 2. Finding 2 (temporary creation of empty `./extra/` with patterns `.` and `./extra/...`):
        //    Remove `vendor/` and remote require so `.` is clean while `./extra/...` fails when
        //    `extra/` is missing. Creating empty `extra/` ONLY during extraction and removing it
        //    before commit MUST be rejected because `loaded_rel_pattern_dirs_digest` disagrees
        //    with `after_pattern_dirs`.
        std::fs::remove_dir(app.join("vendor")).expect("remove empty vendor");
        std::fs::remove_file(app.join("go.sum")).expect("remove go.sum");
        std::fs::write(app.join("go.mod"), "module example.org/app\n\ngo 1.22\n")
            .expect("clean go.mod");
        std::fs::write(app.join("a.go"), "package app\n\ntype A struct{}\n").expect("clean a.go");

        let extra_pats = vec![".".to_string(), "./extra/...".to_string()];
        let surface_extra_before =
            super::go_gin_scope_surface(&app, &cx).expect("before extra surface");
        let key_extra = super::go_gin_cache_key_for_load(
            &app,
            &extra_pats,
            &extra_pats,
            &extractor,
            &cx,
            Some(&surface_extra_before),
        )
        .expect("cache key with missing extra");
        let pre_reps_extra =
            super::snapshot_external_replacement_digests(&surface_extra_before, &cx.project_root)
                .expect("pre reps extra");

        // Temporarily create empty `extra/` ONLY during extraction, then delete it before commit.
        std::fs::create_dir_all(app.join("extra")).expect("temporarily create empty extra");
        let loaded_with_extra = crate::analyze::build_go_graph_with_package_scopes(
            &app.to_string_lossy(),
            &extractor,
            &extra_pats,
            &extra_pats,
        )
        .expect("extract while empty extra/ exists");
        assert!(
            !loaded_with_extra
                .graph
                .diagnostics
                .iter()
                .any(|d| d.code.starts_with("source.load.")),
            "extraction while empty extra/ exists must succeed cleanly: {:?}",
            loaded_with_extra.graph.diagnostics
        );
        let digest_with_extra =
            super::relative_pattern_dir_presence_digest(&app, &extra_pats, &extra_pats)
                .expect("digest with extra");
        assert_eq!(
            loaded_with_extra.loaded_rel_pattern_dirs_digest,
            digest_with_extra,
            "goextract loaded_rel_pattern_dirs_digest must match Rust relative_pattern_dir_presence_digest byte-for-byte"
        );
        assert_ne!(
            loaded_with_extra.loaded_rel_pattern_dirs_digest, key_extra.rel_pattern_dirs,
            "extra/ present digest must differ from missing extra/ digest"
        );
        std::fs::remove_dir(app.join("extra")).expect("remove temporary extra");

        super::commit_go_gin_cache(
            &app,
            &cx,
            Some(&store),
            &surface_extra_before,
            &key_extra,
            Some(&pre_reps_extra),
            &extractor,
            Some(&local_binding),
            &loaded_with_extra,
            &extra_pats,
            &extra_pats,
        );
        assert!(
            go_gin_cache_entries(&cx).is_empty(),
            "temporary empty extra/ creation must never populate local cache"
        );
        assert!(
            super::load_go_gin_cache(
                &cx,
                &key_extra.key,
                Some(&store),
                Some(&surface_extra_before),
                Some(&local_binding),
            )
            .is_none(),
            "temporary empty extra/ creation must never populate Store"
        );
        let src_extra = GoGin::new()
            .inputs(["."])
            .route_packages([".", "./extra/..."])
            .schema_packages([".", "./extra/..."]);
        let fresh_extra_graph = src_extra
            .load(&cx, Some(&store))
            .expect("fresh load with missing extra/");
        assert!(
            fresh_extra_graph
                .diagnostics
                .iter()
                .any(|d| d.code.starts_with("source.load.")),
            "fresh load with missing ./extra/ must still report source.load.*: {:?}",
            fresh_extra_graph.diagnostics
        );

        // 3. When empty `extra/` genuinely exists throughout, both local cache and Store cache it
        //    cleanly (proving Go and Rust digests agree end-to-end).
        std::fs::create_dir_all(app.join("extra")).expect("create genuine empty extra");
        let warm_graph = src_extra
            .load(&cx, Some(&store))
            .expect("warm load with genuine empty extra");
        assert!(
            warm_graph.diagnostics.is_empty(),
            "{:?}",
            warm_graph.diagnostics
        );
        assert_eq!(
            go_gin_cache_entries(&cx).len(),
            1,
            "genuine empty extra/ must populate local cache cleanly"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
