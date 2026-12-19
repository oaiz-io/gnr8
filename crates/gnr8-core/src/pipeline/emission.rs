//! The memo of one generation's built-in emission: what the built-in targets and the graph
//! artifact produced, under a key that names everything they read.
//!
//! A warm no-op run re-emits every file the project has — on a 5,165-artifact project that is the
//! second largest cost of the run — and then discovers, file by file, that each one already holds
//! exactly those bytes. Nothing about that work was wasted the first time; it is only wasted the
//! second time, and only because the answer was thrown away.
//!
//! ## What makes reuse legitimate
//!
//! Exactly the discipline [`crate::store`] states: a record may only be offered as the answer to
//! the question it answered. A built-in target is a pure function of the frozen graph and its own
//! declaration — it creates files and reads none — so [`key`] names the graph, every built-in
//! target declaration in plan order, the content hash of the gnr8 executable whose own code those
//! targets ARE, and, when Go is emitted, the content digest of the `gofmt` binary that would have
//! formatted it. A key that cannot be completed is [`None`], and a generation with no key simply
//! emits, which is slower and never wrong.
//!
//! The one target that is NOT such a function is `StaticFiles`, which copies files out of the
//! project. A plan that declares one gets no key at all rather than a key that ignores what it
//! reads.
//!
//! ## What is recorded
//!
//! One entry per built-in target, in plan order, plus the graph artifact — the whole product of the
//! block this memo stands in for, so a hit reproduces that block's output exactly and the placement
//! loop below it cannot tell the difference. The record lives in the project's own cache as a
//! single file that each generation overwrites, so it stays the size of one generation rather than
//! growing a copy per graph the project ever had.
//!
//! Artifact text travels beside the JSON rather than inside it, for the reason
//! [`gnr8::protocol`](gnr8::protocol) already gives: escaping and unescaping megabytes of generated
//! source is most of the cost of moving it, and none of it is needed.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use gnr8::sdk::stage::PlanStage;

use crate::graph::ApiGraph;
use crate::sdk::{Artifact, BuiltinTarget, Cx};
use crate::store::{Namespace, Store};

/// The record's magic and schema version. A record that does not open with it is not read.
const MAGIC: &[u8; 8] = b"GN8EMT02";
/// Byte length of the leading BLAKE3 integrity digest covering the payload after the magic.
const DIGEST_LEN: usize = 32;
/// Maximum single emission memo size accepted on read or publication (256 MiB).
const MAX_EMISSION_MEMO_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum number of emission memo entries retained in the shared [`Store`].
const MAX_STORE_EMISSION_ENTRIES: usize = 16;
/// Maximum cumulative bytes retained across shared [`Store`] emission memo entries (512 MiB).
const MAX_STORE_EMISSION_TOTAL_BYTES: u64 = 512 * 1024 * 1024;

static EMISSION_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// One generation's built-in emission, as it was recorded.
pub(crate) struct Emission {
    /// What each built-in target produced, in the order the plan declares them.
    pub(crate) groups: Vec<Vec<Artifact>>,
    /// The rendered graph artifact.
    pub(crate) graph_artifact: String,
}

/// The key naming everything the built-in targets and the graph artifact read, or `None`.
///
/// `None` whenever some input cannot be named: a target that reads the project tree, a `gofmt` that
/// cannot be resolved, or a gnr8 that cannot read its own executable. The caller then emits, exactly
/// as it always did.
pub(crate) fn key(graph: &mut ApiGraph, targets: &[(usize, &BuiltinTarget)]) -> Option<String> {
    // WHICH gnr8 emitted a record is as much an input to it as the graph it emitted from: the
    // built-in targets are this executable's own code. A version string cannot say that — two builds
    // of one version emit differently the moment a line of an emitter changes, and every gnr8 built
    // between two releases carries the same one — so the key names the executable's own content,
    // exactly as the worker build stamp already does for the same reason.
    let host = crate::worker::build::host_identity()?;
    // Emitted Go IS `gofmt`'s output, so the binary that would have produced it is as much an input
    // as the graph. Skipping emission must never skip noticing that it changed.
    let gofmt = if targets
        .iter()
        .any(|(_, spec)| matches!(spec, BuiltinTarget::GoSdk(_)))
    {
        Some(
            *crate::gosdk::FormatterIdentity::resolve_canonical()
                .ok()?
                .digest(),
        )
    } else {
        None
    };
    key_over(graph, targets, host, gofmt.as_ref())
}

/// The key over inputs this module has already been handed, so each one's contribution is its own
/// statement rather than a side effect of resolving it.
fn key_over(
    graph: &mut ApiGraph,
    targets: &[(usize, &BuiltinTarget)],
    host: &str,
    gofmt: Option<&[u8; 32]>,
) -> Option<String> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"gnr8-emission-memo-v2\n");
    hasher.update(b"host\n");
    hasher.update(host.as_bytes());
    hasher.update(b"\n");
    hasher.update(b"targets\n");
    for (position, spec) in targets {
        if matches!(spec, BuiltinTarget::StaticFiles(_)) {
            // Copies files out of the project: its inputs are neither in the graph nor in its own
            // declaration, so no key here can name them.
            return None;
        }
        hasher.update(position.to_string().as_bytes());
        hasher.update(b"\0");
        hasher.update(&serde_json::to_vec(spec).ok()?);
        hasher.update(b"\0");
    }
    if let Some(gofmt) = gofmt {
        hasher.update(b"gofmt\n");
        hasher.update(gofmt);
        hasher.update(b"\0");
    }
    hasher.update(b"graph\n");
    hasher.update(&graph_digest(graph)?);
    Some(hasher.finalize().to_hex().to_string())
}

/// How many elements of one graph vector are digested together.
///
/// Fixed rather than derived from the core count, so the digest a machine computes is a property of
/// the graph and nothing else: a key that moved with `available_parallelism` would make one answer
/// unfindable from a machine that simply has more cores.
const DIGEST_CHUNK: usize = 64;

/// A digest of everything in `graph`, taken in parts so the machine takes them at once.
///
/// The graph is the megabytes of a pipeline and serializing it to name it is most of the cost of
/// asking the question. Each part is digested independently and the part digests are folded in
/// index order, so what comes out depends on the graph and not on how the work was spread.
fn graph_digest(graph: &mut ApiGraph) -> Option<[u8; 32]> {
    // `graph` is borrowed mutably only to lift its three growing vectors out of the way while the
    // rest of it is copied — copying the graph and then clearing them would copy the megabytes this
    // exists to avoid, exactly as `GraphPatch::of` does. It is left as it was found.
    let lifted_operations = std::mem::take(&mut graph.operations);
    let lifted_schemas = std::mem::take(&mut graph.schemas);
    let lifted_diagnostics = std::mem::take(&mut graph.diagnostics);
    let metadata = graph.clone();
    graph.operations = lifted_operations;
    graph.schemas = lifted_schemas;
    graph.diagnostics = lifted_diagnostics;

    let mut parts: Vec<Part<'_>> = vec![Part::Metadata(&metadata)];
    parts.extend(graph.operations.chunks(DIGEST_CHUNK).map(Part::Operations));
    parts.extend(graph.schemas.chunks(DIGEST_CHUNK).map(Part::Schemas));
    parts.extend(
        graph
            .diagnostics
            .chunks(DIGEST_CHUNK)
            .map(Part::Diagnostics),
    );
    let digests = crate::parallel::map_ordered_blocks(&parts, |part| Ok(part.digest()))
        .ok()?
        .into_iter()
        .collect::<Option<Vec<_>>>()?;
    let mut hasher = blake3::Hasher::new();
    for digest in digests {
        hasher.update(&digest);
    }
    Some(*hasher.finalize().as_bytes())
}

/// One independently digestible part of a graph.
enum Part<'graph> {
    /// The graph's own fields, with its three growing vectors digested separately.
    Metadata(&'graph ApiGraph),
    Operations(&'graph [crate::graph::Operation]),
    Schemas(&'graph [crate::graph::Schema]),
    Diagnostics(&'graph [crate::graph::Diagnostic]),
}

impl Part<'_> {
    fn digest(&self) -> Option<[u8; 32]> {
        let mut hasher = blake3::Hasher::new();
        // The tag keeps two parts that happen to serialize alike from folding into one answer.
        match self {
            Self::Metadata(graph) => {
                hasher.update(b"metadata\0");
                serde_json::to_writer(Hashing(&mut hasher), graph).ok()?;
            }
            Self::Operations(chunk) => {
                hasher.update(b"operations\0");
                serde_json::to_writer(Hashing(&mut hasher), chunk).ok()?;
            }
            Self::Schemas(chunk) => {
                hasher.update(b"schemas\0");
                serde_json::to_writer(Hashing(&mut hasher), chunk).ok()?;
            }
            Self::Diagnostics(chunk) => {
                hasher.update(b"diagnostics\0");
                serde_json::to_writer(Hashing(&mut hasher), chunk).ok()?;
            }
        }
        Some(*hasher.finalize().as_bytes())
    }
}

/// The built-in targets of a target plan, with their positions, in composition order.
pub(crate) fn builtin_targets(stages: &[PlanStage<BuiltinTarget>]) -> Vec<(usize, &BuiltinTarget)> {
    stages
        .iter()
        .enumerate()
        .filter_map(|(position, stage)| match stage {
            PlanStage::Builtin(spec) => Some((position, spec)),
            PlanStage::Custom { .. } => None,
        })
        .collect()
}

/// An `io::Write` that only digests what is written to it.
struct Hashing<'hasher>(&'hasher mut blake3::Hasher);

impl std::io::Write for Hashing<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Builds the record as the groups arrive, so nothing is held twice.
///
/// A group is handed straight on to the placement loop after its text has been appended here. The
/// bytes appended ARE the record, so the only copy of a generated file this makes is the one the
/// record is written from — a run that kept the groups to encode them at the end would hold the
/// whole emission a second time.
#[derive(Default)]
pub(crate) struct Recorder {
    described: Vec<Vec<Artifact>>,
    texts: Vec<u8>,
}

impl Recorder {
    /// Append what one built-in target produced.
    pub(crate) fn add_group(&mut self, group: &[Artifact]) {
        let mut described = Vec::with_capacity(group.len());
        for artifact in group {
            self.texts
                .extend_from_slice(&(artifact.text.len() as u64).to_be_bytes());
            self.texts.extend_from_slice(artifact.text.as_bytes());
            described.push(Artifact {
                text: String::new(),
                ..artifact.clone()
            });
        }
        self.described.push(described);
    }

    /// The finished record for `key`, sealed with a BLAKE3 integrity digest over the payload.
    fn encode(self, key: &str, graph_artifact: &str) -> Option<Vec<u8>> {
        let header = serde_json::to_vec(&Header {
            key: key.to_string(),
            groups: self.described,
            graph_artifact_len: graph_artifact.len(),
        })
        .ok()?;
        let payload_offset = MAGIC.len() + DIGEST_LEN;
        let mut out = Vec::with_capacity(
            payload_offset + 8 + header.len() + self.texts.len() + graph_artifact.len(),
        );
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&[0u8; DIGEST_LEN]);
        out.extend_from_slice(&(header.len() as u64).to_be_bytes());
        out.extend_from_slice(&header);
        out.extend_from_slice(&self.texts);
        out.extend_from_slice(graph_artifact.as_bytes());
        let digest = blake3::hash(&out[payload_offset..]);
        out[MAGIC.len()..payload_offset].copy_from_slice(digest.as_bytes());
        Some(out)
    }
}

/// The record's JSON half: every artifact except its text, plus what the text sections add up to.
#[derive(serde::Serialize, serde::Deserialize)]
struct Header {
    key: String,
    groups: Vec<Vec<Artifact>>,
    graph_artifact_len: usize,
}

/// The emission recorded for `key`, or `None` when neither this project nor `store` holds a valid
/// record for it.
///
/// `groups` is how many built-in targets the plan declares. A record holding a different number is
/// not an answer this plan can be handed, whatever its key says — and a record this run cannot use
/// is a MISS, which is the one thing every unreadable record here is. Raising instead would make a
/// damaged cache file fail a generation that is perfectly able to emit.
pub(crate) fn load(cx: &Cx, key: &str, groups: usize, store: Option<&Store>) -> Option<Emission> {
    load_with_max_bytes(cx, key, groups, store, MAX_EMISSION_MEMO_BYTES)
}

fn load_with_max_bytes(
    cx: &Cx,
    key: &str,
    groups: usize,
    store: Option<&Store>,
    max_bytes: u64,
) -> Option<Emission> {
    let path = record_path(cx);
    if let Some(bytes) = read_bounded_file(&path, max_bytes) {
        if let Some(emission) = decode(&bytes, key, groups) {
            return Some(emission);
        }
    }
    let store = store?;
    let bytes = store.read_bounded(Namespace::EmissionMemo, key, max_bytes)?;
    let Some(emission) = decode(&bytes, key, groups) else {
        store.discard(Namespace::EmissionMemo, key);
        return None;
    };
    if let Some(parent) = path.parent() {
        if std::fs::create_dir_all(parent).is_ok() {
            write_atomically(&path, &bytes);
        }
    }
    Some(emission)
}

fn read_bounded_file(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    use std::io::Read;

    let link_meta = std::fs::symlink_metadata(path).ok()?;
    if link_meta.file_type().is_symlink() || !link_meta.is_file() || link_meta.len() > max_bytes {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    let limit = max_bytes.saturating_add(1);
    let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0).min(1024 * 1024));
    file.take(limit).read_to_end(&mut bytes).ok()?;
    if u64::try_from(bytes.len()).is_ok_and(|len| len <= max_bytes) {
        Some(bytes)
    } else {
        None
    }
}

/// Record `recorder`'s groups as the answer to `key`, replacing whatever this project held before
/// and publishing into `store` when enabled.
///
/// A record this generation cannot write (or that exceeds [`MAX_EMISSION_MEMO_BYTES`]) is a miss
/// for the next one, never a failure for this one.
pub(crate) fn save(
    cx: &Cx,
    key: &str,
    recorder: Recorder,
    graph_artifact: &str,
    store: Option<&Store>,
) {
    let Some(bytes) = recorder.encode(key, graph_artifact) else {
        return;
    };
    if !u64::try_from(bytes.len()).is_ok_and(|len| len <= MAX_EMISSION_MEMO_BYTES) {
        return;
    }
    let path = record_path(cx);
    if let Some(parent) = path.parent() {
        if std::fs::create_dir_all(parent).is_ok() {
            write_atomically(&path, &bytes);
        }
    }
    if let Some(store) = store {
        store.publish_bounded(
            Namespace::EmissionMemo,
            key,
            &bytes,
            MAX_EMISSION_MEMO_BYTES,
            MAX_STORE_EMISSION_ENTRIES,
            MAX_STORE_EMISSION_TOTAL_BYTES,
        );
    }
}

fn record_path(cx: &Cx) -> PathBuf {
    cx.project_root
        .join(crate::lifecycle::WORKSPACE_DIR)
        .join("cache")
        .join("emission.memo")
}

/// Replace `path` in one step using a unique `create_new(true)` temporary file, so concurrent
/// writers never collide and readers see either a complete record or the previous one.
fn write_atomically(path: &Path, bytes: &[u8]) {
    let Some(parent) = path.parent() else {
        return;
    };
    let name = path
        .file_name()
        .map_or_else(|| "entry".to_string(), |name| name.to_string_lossy().into());
    let pid = std::process::id();
    for _ in 0..32 {
        let seq = EMISSION_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let temporary = parent.join(format!(".{name}.{pid}.{seq}.tmp"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
        {
            Ok(mut file) => {
                let write_ok = file.write_all(bytes).is_ok() && file.flush().is_ok();
                drop(file);
                if !write_ok || std::fs::rename(&temporary, path).is_err() {
                    let _ = std::fs::remove_file(&temporary);
                }
                return;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return,
        }
    }
}

/// The emission a record holds, if its integrity digest passes and it proves it answers `key` under
/// a schema this gnr8 reads.
fn decode(bytes: &[u8], key: &str, groups: usize) -> Option<Emission> {
    let rest = bytes.strip_prefix(MAGIC)?;
    let (recorded_digest, payload) = rest.split_at_checked(DIGEST_LEN)?;
    if blake3::hash(payload).as_bytes() != recorded_digest {
        return None;
    }
    let (len, rest) = split_len(payload)?;
    let (header, mut rest) = rest.split_at_checked(len)?;
    let header: Header = serde_json::from_slice(header).ok()?;
    if header.key != key || header.groups.len() != groups {
        return None;
    }
    let mut groups = header.groups;
    for group in &mut groups {
        for artifact in group.iter_mut() {
            let (len, tail) = split_len(rest)?;
            let (text, tail) = tail.split_at_checked(len)?;
            artifact.text = std::str::from_utf8(text).ok()?.to_string();
            rest = tail;
        }
    }
    if rest.len() != header.graph_artifact_len {
        return None;
    }
    Some(Emission {
        groups,
        graph_artifact: std::str::from_utf8(rest).ok()?.to_string(),
    })
}

/// Split the next big-endian `u64` length prefix off `rest`.
fn split_len(rest: &[u8]) -> Option<(usize, &[u8])> {
    let (prefix, tail) = rest.split_at_checked(8)?;
    let len = u64::from_be_bytes(prefix.try_into().ok()?);
    Some((usize::try_from(len).ok()?, tail))
}

#[cfg(test)]
pub(crate) fn reseal_for_test(bytes: &mut [u8]) {
    let payload_offset = MAGIC.len() + DIGEST_LEN;
    if bytes.len() >= payload_offset {
        let digest = blake3::hash(&bytes[payload_offset..]);
        bytes[MAGIC.len()..payload_offset].copy_from_slice(digest.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::{decode, key, key_over, Recorder};
    use crate::graph::ApiGraph;
    use crate::sdk::{builtins as decl, Artifact, BuiltinTarget};

    fn recorded(key: &str) -> Vec<u8> {
        let mut recorder = Recorder::default();
        recorder.add_group(&[
            Artifact::new("a/one.go", "package one\n"),
            Artifact::new("a/two.go", "package two\n"),
        ]);
        recorder.add_group(&[Artifact::new("b/spec.yaml", "openapi: 3.1.0\n")]);
        recorder
            .encode(key, "{\"version\":1}")
            .expect("a record encodes")
    }

    #[test]
    fn a_record_round_trips_every_group_in_order() {
        let bytes = recorded("k");
        let restored = decode(&bytes, "k", 2).expect("a record answers its own key");
        assert_eq!(restored.groups.len(), 2);
        assert_eq!(restored.groups[0][0].path, "a/one.go");
        assert_eq!(restored.groups[0][0].text, "package one\n");
        assert_eq!(restored.groups[0][1].text, "package two\n");
        assert_eq!(restored.groups[1][0].text, "openapi: 3.1.0\n");
        assert_eq!(restored.graph_artifact, "{\"version\":1}");
    }

    #[test]
    fn a_record_is_never_offered_as_the_answer_to_another_key() {
        let bytes = recorded("k");
        assert!(decode(&bytes, "other", 2).is_none());
    }

    #[test]
    fn a_truncated_or_foreign_record_is_a_miss_not_an_error() {
        let bytes = recorded("k");
        assert!(decode(&bytes[..bytes.len() - 4], "k", 2).is_none());
        assert!(decode(b"not a gnr8 record", "k", 2).is_none());
        assert!(decode(&[], "k", 2).is_none());
    }

    #[test]
    fn same_length_corruption_in_payload_or_digest_is_rejected() {
        let original = recorded("k");
        // Flip one byte inside an artifact's text without changing length.
        let mut flipped_text = original.clone();
        let needle = b"package one";
        let pos = flipped_text
            .windows(needle.len())
            .position(|window| window == needle)
            .expect("artifact text must appear in payload");
        flipped_text[pos] ^= 0x01;
        assert!(
            decode(&flipped_text, "k", 2).is_none(),
            "same-length single-bit flip in artifact text must fail integrity check"
        );

        // Flip one byte inside the rendered graph artifact without changing length.
        let mut flipped_graph = original.clone();
        let last = flipped_graph.len() - 1;
        flipped_graph[last] ^= 0x01;
        assert!(
            decode(&flipped_graph, "k", 2).is_none(),
            "same-length single-bit flip in graph artifact must fail integrity check"
        );

        // Flip one byte inside the digest itself.
        let mut flipped_digest = original;
        flipped_digest[super::MAGIC.len()] ^= 0x01;
        assert!(
            decode(&flipped_digest, "k", 2).is_none(),
            "flipped integrity digest must be rejected"
        );
    }

    #[test]
    fn shared_store_serves_valid_emission_memo_and_discards_corrupt_entries() {
        let base = std::env::temp_dir().join(format!("gnr8-emission-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let prod = base.join("produced");
        let cons = base.join("consumed");
        let store_dir = base.join("store");
        std::fs::create_dir_all(&prod).unwrap();
        std::fs::create_dir_all(&cons).unwrap();
        let store = super::Store::at(store_dir);
        let key = "a".repeat(64);
        let cx_prod = super::Cx::new(prod);
        let cx_cons = super::Cx::new(cons);

        let mut recorder = Recorder::default();
        recorder.add_group(&[Artifact::new("a/one.go", "package one\n")]);
        super::save(&cx_prod, &key, recorder, "{\"version\":1}", Some(&store));

        // Consumer checkout with no local cache hits the shared store and populates local cache.
        let hit = super::load(&cx_cons, &key, 1, Some(&store)).expect("store hit");
        assert_eq!(hit.groups[0][0].text, "package one\n");
        assert!(
            super::record_path(&cx_cons).is_file(),
            "store hit must populate local emission.memo"
        );

        // Corrupt the store entry in-place with a same-length bit flip; a clean checkout rejects
        // and discards it rather than adopting corrupt bytes.
        let mut raw = store
            .read(super::Namespace::EmissionMemo, &key)
            .expect("entry in store");
        let last = raw.len() - 1;
        raw[last] ^= 0x01;
        store.publish(super::Namespace::EmissionMemo, &key, &raw);
        let clean = base.join("clean");
        std::fs::create_dir_all(&clean).unwrap();
        let cx_clean = super::Cx::new(clean);
        assert!(super::load(&cx_clean, &key, 1, Some(&store)).is_none());
        assert!(
            store.read(super::Namespace::EmissionMemo, &key).is_none(),
            "corrupt store entry must be discarded"
        );
        assert!(
            !super::record_path(&cx_clean).exists(),
            "corrupt store entry must not be written into local cache"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// A record holds one group per built-in target the plan declared, so one that holds a
    /// different number cannot be this plan's answer — and, like every record this run cannot use,
    /// it is a miss rather than a failure.
    #[test]
    fn a_record_for_a_different_number_of_targets_is_a_miss() {
        let bytes = recorded("k");
        assert!(decode(&bytes, "k", 2).is_some());
        assert!(decode(&bytes, "k", 1).is_none());
        assert!(decode(&bytes, "k", 3).is_none());
    }

    fn openapi_target() -> BuiltinTarget {
        BuiltinTarget::OpenApi31(decl::OpenApi31::new().to("spec.yaml"))
    }

    #[test]
    fn the_key_moves_with_the_graph_and_with_the_declaration() {
        let mut graph = ApiGraph {
            title: "Bookstore".to_string(),
            schemas: vec![],
            ..ApiGraph::default()
        };
        let mut other = ApiGraph {
            title: "Library".to_string(),
            ..ApiGraph::default()
        };
        let target = openapi_target();
        let renamed = BuiltinTarget::OpenApi31(decl::OpenApi31::new().to("other.yaml"));
        let base = key(&mut graph, &[(0, &target)]).expect("a keyable plan");
        assert_ne!(base, key(&mut other, &[(0, &target)]).unwrap());
        assert_ne!(base, key(&mut graph, &[(0, &renamed)]).unwrap());
        assert_ne!(base, key(&mut graph, &[(1, &target)]).unwrap());
        assert_eq!(base, key(&mut graph, &[(0, &target)]).unwrap());
    }

    /// The vectors are digested apart from the rest, so a graph that differs only inside one of
    /// them must still key differently — and the graph must come back exactly as it went in.
    #[test]
    fn the_key_reaches_inside_the_graphs_vectors_and_leaves_them_as_it_found_them() {
        let mut graph = ApiGraph {
            title: "Bookstore".to_string(),
            schemas: vec![crate::graph::Schema {
                id: "Book".to_string(),
                name: "Book".to_string(),
                body: gnr8::facts::Type::Primitive(gnr8::facts::Prim::String),
                enum_source_order: Vec::new(),
                provenance: crate::graph::SourceSpan {
                    file: "book.go".to_string(),
                    start_line: 1,
                    end_line: 2,
                },
            }],
            ..ApiGraph::default()
        };
        let before = graph.clone();
        let target = openapi_target();
        let with_schema = key(&mut graph, &[(0, &target)]).expect("a keyable plan");
        assert_eq!(graph, before, "the graph is left exactly as it was found");

        graph.schemas.clear();
        assert_ne!(with_schema, key(&mut graph, &[(0, &target)]).unwrap());
    }

    /// WHICH gnr8 emitted a record is part of the question it answers. The built-in targets are the
    /// host executable's own code, so a host whose emitters changed must never be handed the
    /// emission of one whose had not — and a version string cannot tell two such hosts apart.
    #[test]
    fn the_key_moves_with_the_gnr8_that_emitted_it() {
        let mut graph = ApiGraph::default();
        let target = openapi_target();
        let one = key_over(&mut graph, &[(0, &target)], "host-a", None).expect("a keyable plan");
        let other = key_over(&mut graph, &[(0, &target)], "host-b", None).expect("a keyable plan");
        assert_ne!(one, other, "a different gnr8 is a different question");
        assert_eq!(
            one,
            key_over(&mut graph, &[(0, &target)], "host-a", None).unwrap(),
            "and the same gnr8 is the same one"
        );
    }

    /// Emitted Go IS `gofmt`'s output, so an upgraded formatter is an emission no earlier record
    /// answers for — including the record of a run that emitted no Go at all.
    #[test]
    fn the_key_moves_with_the_formatter_the_go_would_have_been_formatted_by() {
        let mut graph = ApiGraph::default();
        let target = openapi_target();
        let unformatted = key_over(&mut graph, &[(0, &target)], "host", None);
        let one = key_over(&mut graph, &[(0, &target)], "host", Some(&[7; 32]));
        let other = key_over(&mut graph, &[(0, &target)], "host", Some(&[8; 32]));
        assert!(one.is_some() && other.is_some());
        assert_ne!(one, other, "a different gofmt is a different question");
        assert_ne!(one, unformatted, "and naming one at all is a third");
    }

    /// A target that reads the project tree cannot be named by the graph and its declaration, so
    /// the whole block gets no key rather than one that ignores what it read.
    #[test]
    fn a_target_that_reads_the_project_tree_refuses_a_key() {
        let mut graph = ApiGraph::default();
        let statics = BuiltinTarget::StaticFiles(decl::StaticFiles::new().from("docs").to("out"));
        assert!(key(&mut graph, &[(0, &openapi_target()), (1, &statics)]).is_none());
    }

    /// The docs target reads nothing but the graph and the declarations, so it keeps the memo — and
    /// its own declaration, like every other, is part of the question a record answers.
    #[test]
    fn memo_key_moves_when_the_static_docs_declaration_moves() {
        let mut graph = ApiGraph::default();
        let docs = BuiltinTarget::StaticDocs(decl::StaticDocs::new().to("generated/docs"));
        let moved = BuiltinTarget::StaticDocs(decl::StaticDocs::new().to("generated/reference"));
        let base = key(&mut graph, &[(0, &openapi_target()), (1, &docs)])
            .expect("a static docs target keeps the memo");
        assert_ne!(
            base,
            key(&mut graph, &[(0, &openapi_target()), (1, &moved)]).unwrap()
        );
        assert_ne!(base, key(&mut graph, &[(0, &openapi_target())]).unwrap());
        assert_eq!(
            base,
            key(&mut graph, &[(0, &openapi_target()), (1, &docs)]).unwrap()
        );
    }

    #[test]
    fn oversized_emission_memo_is_rejected_before_decoding() {
        let base =
            std::env::temp_dir().join(format!("gnr8-emission-bounded-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let proj = base.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let store = super::Store::at(base.join("store"));
        let cx = super::Cx::new(proj);
        let key = "f".repeat(64);
        let mut rec = Recorder::default();
        rec.add_group(&[Artifact::new("a.go", "package a\n")]);
        super::save(&cx, &key, rec, "{}", Some(&store));

        // Reading with a limit smaller than the file size returns None (both locally & from store).
        assert!(
            super::load_with_max_bytes(&cx, &key, 1, Some(&store), 16).is_none(),
            "record exceeding max_bytes must be rejected before reading"
        );
        // Reading with a sufficient limit still succeeds.
        assert!(
            super::load_with_max_bytes(&cx, &key, 1, Some(&store), 1024 * 1024).is_some(),
            "record within max_bytes must still load"
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
