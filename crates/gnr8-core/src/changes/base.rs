//! Load the historical projected graph from its one authoritative source: a committed artifact.

use std::ffi::OsStr;
use std::path::Path;
use std::process::{Command, Output};

use crate::graph::ApiGraph;
use crate::graph_artifact::{GraphArtifact, GRAPH_ARTIFACT_PATH, GRAPH_ARTIFACT_SCHEMA_VERSION};
use crate::CoreError;

/// A historical graph together with the exact commit Git resolved.
#[derive(Debug, Clone, PartialEq)]
pub struct BaseGraph {
    /// User-provided base revision expression.
    pub reference: String,
    /// Full commit object id resolved before reading the artifact.
    pub commit: String,
    /// Projected graph committed by that revision.
    pub graph: ApiGraph,
    /// Whether the committed artifact was schema version 1, read through the format upgrade steps.
    ///
    /// A version 1 artifact held less than this graph does — the bounds of the schema an imported
    /// parameter names with `$ref`, some field facts — and kept the base path on an imported
    /// server, so the comparison reads such a base for what it held
    /// ([`crate::changes::diff_base_graph`]).
    pub upgraded_from_version_1: bool,
}

/// Load the projected graph committed at `reference`.
///
/// Loads only the committed artifact. This never checks out the revision or runs its pipeline.
/// Project comparisons can then bind historical diagnostics with [`BaseGraph::into_comparison`].
///
/// # Errors
///
/// Returns a typed error when Git is unavailable, `project_root` is not a checkout, the ref cannot
/// be resolved, the artifact is absent or corrupt, or its schema version is unsupported.
pub fn load_base_graph(project_root: &Path, reference: &str) -> Result<BaseGraph, CoreError> {
    load_base_graph_with(
        project_root,
        reference,
        GRAPH_ARTIFACT_PATH,
        OsStr::new("git"),
    )
}

fn load_base_graph_with(
    project_root: &Path,
    reference: &str,
    artifact_path: &str,
    git: &OsStr,
) -> Result<BaseGraph, CoreError> {
    let repository_prefix = git_repository_prefix(project_root, git)?;
    let commit = resolve_commit(project_root, reference, git)?;
    let object = format!("{commit}:{repository_prefix}{artifact_path}");
    let output = run_git(
        project_root,
        git,
        ["show", "--no-ext-diff", "--no-textconv", object.as_str()],
    )?;
    if !output.status.success() {
        return Err(CoreError::BaseGraphMissing {
            reference: reference.to_string(),
            path: artifact_path.to_string(),
        });
    }
    let (graph, upgraded_from_version_1) =
        parse_base_artifact(reference, artifact_path, &output.stdout)?;
    Ok(BaseGraph {
        reference: reference.to_string(),
        commit,
        graph,
        upgraded_from_version_1,
    })
}

/// A package can shadow predeclared names in a different file. Read the
/// ordinary Go files in the relevant directories at the resolved commit.
/// Use object ids from the tree so paths never enter the batch protocol.
pub(super) fn committed_go_sources(
    root: &Path,
    commit: &str,
    files: &std::collections::BTreeSet<&str>,
) -> Option<std::collections::BTreeMap<String, String>> {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::process::Stdio;

    if files.is_empty() || !is_commit_id(commit) {
        return None;
    }
    let dirs: std::collections::BTreeSet<_> =
        files.iter().filter_map(|f| Path::new(f).parent()).collect();
    let tree = run_git(
        root,
        OsStr::new("git"),
        ["ls-tree", "-rz", commit, "--", "."],
    )
    .ok()?;
    if !tree.status.success() {
        return None;
    }
    let entries = std::str::from_utf8(&tree.stdout)
        .ok()?
        .split_terminator('\0');
    let mut child = Command::new("git")
        .current_dir(root)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let result = (|| {
        let mut requests = child.stdin.take()?;
        let mut replies = BufReader::new(child.stdout.take()?);
        let mut sources = std::collections::BTreeMap::new();
        for entry in entries {
            let (info, path) = entry.split_once('\t')?;
            let file = Path::new(path);
            if file.extension() != Some(OsStr::new("go"))
                || path.ends_with("_test.go")
                || !dirs.contains(file.parent()?)
            {
                continue;
            }
            let (mode, id) = info.split_once(" blob ")?;
            if !matches!(mode, "100644" | "100755") {
                return None;
            }
            writeln!(requests, "{id}").ok()?;
            let mut header = String::new();
            replies.read_line(&mut header).ok()?;
            let (_, size) = header.trim_end().split_once(" blob ")?;
            let size = size.parse::<u64>().ok()?;
            let mut bytes = Vec::new();
            let read = replies.by_ref().take(size).read_to_end(&mut bytes).ok()?;
            let mut separator = [0];
            replies.read_exact(&mut separator).ok()?;
            if read as u64 != size || separator[0] != b'\n' {
                return None;
            }
            sources.insert(path.to_owned(), String::from_utf8(bytes).ok()?);
        }
        Some(sources)
    })();
    child.wait().ok()?.success().then_some(result)?
}

/// Graph v3 spans both Go extractors. The worker handshake requires an exact
/// SDK/host match, so the resolved SDK identifies which versions erased maps.
/// A transform can leave a map diagnostic on an explicit Any in 0.24 or
/// later. Never infer the writer from that diagnostic or the live worker.
pub(super) fn has_collapsed_go_maps(root: &Path, commit: &str) -> bool {
    if !is_commit_id(commit) {
        return false;
    }
    let lock = format!("{commit}:./.gnr8/Cargo.lock");
    run_git(root, OsStr::new("git"), ["cat-file", "blob", &lock])
        .is_ok_and(|o| o.status.success() && sdk_erased_go_maps(&o.stdout))
}

fn sdk_erased_go_maps(bytes: &[u8]) -> bool {
    #[derive(serde::Deserialize)]
    struct Lock {
        version: u32,
        package: Vec<Package>,
    }
    #[derive(serde::Deserialize)]
    struct Package {
        name: String,
        version: String,
        source: Option<String>,
    }

    let Some(lock) = std::str::from_utf8(bytes)
        .ok()
        .and_then(|s| toml::from_str::<Lock>(s).ok())
    else {
        return false;
    };
    let mut sdk = lock.package.iter().filter(|p| p.name == "gnr8");
    let Some(package) = sdk.next() else {
        return false;
    };
    matches!(lock.version, 3 | 4)
        && sdk.next().is_none()
        && package.source.as_deref()
            == Some("registry+https://github.com/rust-lang/crates.io-index")
        && matches!(
            package.version.as_str(),
            "0.20.0" | "0.21.0" | "0.22.0" | "0.23.0"
        )
}

fn git_repository_prefix(project_root: &Path, git: &OsStr) -> Result<String, CoreError> {
    if !project_root.is_dir() {
        return Err(CoreError::NotGitCheckout {
            path: project_root.display().to_string(),
        });
    }
    let checkout = run_git(project_root, git, ["rev-parse", "--is-inside-work-tree"])?;
    if !checkout.status.success() || String::from_utf8_lossy(&checkout.stdout).trim() != "true" {
        return Err(CoreError::NotGitCheckout {
            path: project_root.display().to_string(),
        });
    }
    let prefix = run_git(project_root, git, ["rev-parse", "--show-prefix"])?;
    if !prefix.status.success() {
        return Err(CoreError::NotGitCheckout {
            path: project_root.display().to_string(),
        });
    }
    Ok(String::from_utf8_lossy(&prefix.stdout)
        .trim_end_matches(['\r', '\n'])
        .to_string())
}

fn resolve_commit(project_root: &Path, reference: &str, git: &OsStr) -> Result<String, CoreError> {
    let commit_expression = format!("{reference}^{{commit}}");
    let output = run_git(
        project_root,
        git,
        [
            "rev-parse",
            "--verify",
            "--end-of-options",
            commit_expression.as_str(),
        ],
    )?;
    let commit = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !output.status.success() || !is_commit_id(&commit) {
        return Err(CoreError::BaseRefUnresolvable {
            reference: reference.to_string(),
            detail: git_detail(&output),
        });
    }
    Ok(commit)
}

fn is_commit_id(commit: &str) -> bool {
    (40..=64).contains(&commit.len()) && commit.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn parse_base_artifact(
    reference: &str,
    artifact_path: &str,
    bytes: &[u8],
) -> Result<(ApiGraph, bool), CoreError> {
    let value: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|error| CoreError::BaseGraphCorrupt {
            reference: reference.to_string(),
            path: artifact_path.to_string(),
            detail: error.to_string(),
        })?;
    let version = value
        .get("schema_version")
        .ok_or_else(|| CoreError::BaseGraphCorrupt {
            reference: reference.to_string(),
            path: artifact_path.to_string(),
            detail: "missing integer field 'schema_version'".to_string(),
        })?;
    let version_number = version
        .as_u64()
        .ok_or_else(|| CoreError::BaseGraphCorrupt {
            reference: reference.to_string(),
            path: artifact_path.to_string(),
            detail: "field 'schema_version' must be a non-negative integer".to_string(),
        })?;
    // Read older artifacts through each format step, never through an older pipeline.
    let from_v1 = version_number == 1;
    if !matches!(version_number, 1 | 2)
        && version_number != u64::from(GRAPH_ARTIFACT_SCHEMA_VERSION)
    {
        return Err(CoreError::BaseGraphSchemaVersion {
            reference: reference.to_string(),
            path: artifact_path.to_string(),
            expected: GRAPH_ARTIFACT_SCHEMA_VERSION,
            found: version_number.to_string(),
        });
    }
    let mut artifact: GraphArtifact =
        serde_json::from_value(value).map_err(|error| CoreError::BaseGraphCorrupt {
            reference: reference.to_string(),
            path: artifact_path.to_string(),
            detail: error.to_string(),
        })?;
    if from_v1 {
        crate::sdk::openapi_source::upgrade_graph_from_artifact_v1(&mut artifact.graph);
    }
    if version_number <= 2 {
        crate::graph_artifact::upgrade_graph_from_artifact_v2(&mut artifact.graph);
    }
    crate::graph_artifact::validate_comparison_identities(&artifact.graph).map_err(|detail| {
        CoreError::BaseGraphCorrupt {
            reference: reference.to_string(),
            path: artifact_path.to_string(),
            detail,
        }
    })?;
    match crate::graph::projection::for_generation(&artifact.graph) {
        Ok(std::borrow::Cow::Borrowed(_)) => {}
        Ok(std::borrow::Cow::Owned(_)) => {
            return Err(CoreError::BaseGraphCorrupt {
                reference: reference.to_string(),
                path: artifact_path.to_string(),
                detail: "embedded graph is not generation-projected".to_string(),
            });
        }
        Err(error) => {
            return Err(CoreError::BaseGraphCorrupt {
                reference: reference.to_string(),
                path: artifact_path.to_string(),
                detail: format!("embedded graph cannot be generation-projected: {error}"),
            });
        }
    }
    Ok((artifact.graph, from_v1))
}

fn run_git<I, S>(project_root: &Path, git: &OsStr, args: I) -> Result<Output, CoreError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    Command::new(git)
        .args(args)
        .current_dir(project_root)
        .output()
        .map_err(|source| CoreError::GitToolchainMissing { source })
}

fn git_detail(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = stderr.trim();
    if detail.is_empty() {
        format!("git exited with status {:?}", output.status.code())
    } else {
        bounded_git_detail(detail)
    }
}

fn bounded_git_detail(detail: &str) -> String {
    const MAX_CHARS: usize = 512;
    let mut chars = detail.chars();
    let mut bounded = chars.by_ref().take(MAX_CHARS).collect::<String>();
    if chars.next().is_some() {
        bounded.push('…');
    }
    bounded
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use std::ffi::OsStr;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use super::{bounded_git_detail, load_base_graph_with, parse_base_artifact};
    use crate::analyze::facts::FieldMeta;
    use crate::graph::{
        ApiGraph, Field, Operation, Prim, Response, Schema, SchemaRef, SourceSpan, Type,
    };
    use crate::graph_artifact::{
        GraphArtifact, GRAPH_ARTIFACT_PATH, GRAPH_ARTIFACT_SCHEMA_VERSION,
    };
    use crate::CoreError;

    const FIXTURE_ARTIFACT_PATH: &str = "examples/bookstore/generated/gnr8.graph.json";

    #[test]
    fn only_a_single_known_registry_sdk_identifies_the_old_extractor() {
        use super::sdk_erased_go_maps;
        let package = r#"[[package]]
name = "gnr8"
version = "0.23.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
"#;
        let lock = format!("version = 4\n{package}");
        assert!(sdk_erased_go_maps(lock.as_bytes()));
        for invalid in [
            String::new(),
            "version = 4\n[[package".into(),
            format!("{lock}{package}"),
            lock.replace("0.23.0", "0.23.0-dev"),
            lock.replace("0.23.0", "0.24.0"),
            lock.replace("registry+", "git+"),
            lock.replace("source =", "other ="),
            lock.replace("gnr8", "other"),
        ] {
            assert!(!sdk_erased_go_maps(invalid.as_bytes()), "{invalid}");
        }
    }

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "gnr8-base-graph-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn repository_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .expect("canonical repository root")
    }

    fn real_git_fixture() -> PathBuf {
        let fixture = unique_temp_dir("repository");
        let status = Command::new("git")
            .args(["clone", "--quiet", "--no-hardlinks"])
            .arg(repository_root())
            .arg(&fixture)
            .status()
            .expect("clone local repository");
        assert!(status.success());
        fixture
    }

    #[test]
    fn loads_the_committed_graph_from_a_real_git_fixture() {
        let fixture = real_git_fixture();
        let loaded =
            load_base_graph_with(&fixture, "HEAD", FIXTURE_ARTIFACT_PATH, OsStr::new("git"))
                .expect("load committed graph");
        assert_eq!(loaded.reference, "HEAD");
        assert_eq!(loaded.commit.len(), 40);
        assert!(
            !loaded.graph.operations.is_empty(),
            "expected a non-empty `operations`"
        );
        std::fs::remove_dir_all(fixture).unwrap();
    }

    #[test]
    fn loads_project_relative_artifact_from_a_repository_subdirectory() {
        let fixture = real_git_fixture();
        let project = fixture.join("examples/bookstore");
        let loaded = super::load_base_graph(&project, "HEAD").expect("load nested graph");
        assert!(
            !loaded.graph.operations.is_empty(),
            "expected a non-empty `operations`"
        );
        std::fs::remove_dir_all(fixture).unwrap();
    }

    #[test]
    fn reports_non_git_checkout_and_missing_git_separately() {
        let non_git = unique_temp_dir("not-git");
        let error = load_base_graph_with(&non_git, "HEAD", GRAPH_ARTIFACT_PATH, OsStr::new("git"))
            .unwrap_err();
        assert!(matches!(error, CoreError::NotGitCheckout { .. }));

        let error = load_base_graph_with(
            &non_git,
            "HEAD",
            GRAPH_ARTIFACT_PATH,
            OsStr::new("/definitely/missing/gnr8-git"),
        )
        .unwrap_err();
        assert!(matches!(error, CoreError::GitToolchainMissing { .. }));
        std::fs::remove_dir_all(non_git).unwrap();
    }

    #[test]
    fn reports_unresolvable_ref_and_missing_artifact_separately() {
        let fixture = real_git_fixture();
        let error = load_base_graph_with(
            &fixture,
            "refs/heads/does-not-exist",
            GRAPH_ARTIFACT_PATH,
            OsStr::new("git"),
        )
        .unwrap_err();
        assert!(matches!(error, CoreError::BaseRefUnresolvable { .. }));

        let error = load_base_graph_with(
            &fixture,
            "HEAD",
            "generated/does-not-exist.json",
            OsStr::new("git"),
        )
        .unwrap_err();
        assert!(matches!(error, CoreError::BaseGraphMissing { .. }));
        assert!(error
            .to_string()
            .contains("run `gnr8 generate` and commit it"));
        std::fs::remove_dir_all(fixture).unwrap();
    }

    #[test]
    fn rejects_corrupt_and_wrong_version_artifacts_explicitly() {
        let corrupt = parse_base_artifact("main", GRAPH_ARTIFACT_PATH, b"{not json").unwrap_err();
        assert!(matches!(corrupt, CoreError::BaseGraphCorrupt { .. }));

        let current = format!("\"schema_version\": {GRAPH_ARTIFACT_SCHEMA_VERSION}");
        let text = GraphArtifact::new(crate::graph::ApiGraph::default())
            .to_json()
            .expect("serialize current artifact")
            .replace(&current, "\"schema_version\": 99");
        let mismatch =
            parse_base_artifact("main", GRAPH_ARTIFACT_PATH, text.as_bytes()).unwrap_err();
        assert!(matches!(
            mismatch,
            CoreError::BaseGraphSchemaVersion {
                expected: GRAPH_ARTIFACT_SCHEMA_VERSION,
                ref found,
                ..
            } if found == "99"
        ));
    }

    /// A base artifact written by gnr8 0.18.0 or earlier (schema version 1) is read, upgraded to the
    /// current representation, so a project's first comparison after upgrading still works.
    #[test]
    fn a_version_1_base_artifact_is_read_and_upgraded() {
        assert_eq!(GRAPH_ARTIFACT_SCHEMA_VERSION, 3);
        let current = format!("\"schema_version\": {GRAPH_ARTIFACT_SCHEMA_VERSION}");
        let text = GraphArtifact::new(crate::graph::ApiGraph::default())
            .to_json()
            .expect("serialize current artifact")
            .replace(&current, "\"schema_version\": 1");
        let (graph, upgraded) =
            parse_base_artifact("origin/main", GRAPH_ARTIFACT_PATH, text.as_bytes())
                .expect("a version 1 artifact is read");
        assert_eq!(graph, crate::graph::ApiGraph::default());
        assert!(upgraded, "the reader says the base was upgraded");
    }

    #[test]
    fn a_version_2_base_artifact_drops_historical_lines() {
        let graph = ApiGraph {
            schemas: vec![Schema {
                id: "Book".into(),
                name: "Book".into(),
                body: Type::string(),
                enum_source_order: Vec::new(),
                provenance: SourceSpan {
                    file: "models.go".into(),
                    start_line: 900,
                    end_line: 910,
                },
            }],
            ..ApiGraph::default()
        };
        let bytes = serde_json::to_vec(&serde_json::json!({
            "schema_version": 2, "graph": graph
        }))
        .unwrap();
        let (loaded, from_v1) =
            parse_base_artifact("origin/main", GRAPH_ARTIFACT_PATH, &bytes).unwrap();
        assert!(!from_v1);
        assert_eq!(loaded.schemas[0].provenance.file, "models.go");
        assert_eq!(loaded.schemas[0].provenance.start_line, 0);
        assert_eq!(loaded.schemas[0].provenance.end_line, 0);
    }

    #[test]
    fn rejects_an_artifact_with_ambiguous_comparison_identities() {
        let schema = Schema {
            id: "Duplicate".to_string(),
            name: "Duplicate".to_string(),
            body: Type::Primitive(Prim::String),
            enum_source_order: Vec::new(),
            provenance: SourceSpan {
                file: "api.rs".to_string(),
                start_line: 1,
                end_line: 1,
            },
        };
        let artifact = GraphArtifact::new(ApiGraph {
            schemas: vec![schema.clone(), schema],
            ..ApiGraph::default()
        });
        // Bypass `GraphArtifact::to_json`, whose writer correctly refuses this graph, to model a
        // hand-edited or historical committed artifact reaching the reader.
        let text = serde_json::to_vec(&artifact).expect("serialize adversarial artifact");

        let error = parse_base_artifact("main", GRAPH_ARTIFACT_PATH, &text)
            .expect_err("ambiguous base identities must fail");
        assert!(matches!(error, CoreError::BaseGraphCorrupt { .. }));
        assert!(error.to_string().contains("duplicate schema id"));
    }

    #[test]
    fn rejects_an_artifact_that_was_not_generation_projected() {
        let provenance = SourceSpan {
            file: "api.rs".to_string(),
            start_line: 1,
            end_line: 1,
        };
        let mut operation = Operation {
            id: "roundTrip".to_string(),
            method: "POST".to_string(),
            path: "/round-trip".to_string(),
            handler: "roundTrip".to_string(),
            summary: None,
            description: None,
            group: None,
            middleware: Vec::new(),
            params: Vec::new(),
            request_body: Some(SchemaRef {
                ref_id: "Payload".to_string(),
                provenance: None,
            }),
            request_body_required: true,
            request_body_content_type: None,
            request_body_variants: Vec::new(),
            responses: Vec::new(),
            security: Vec::new(),
            security_overrides_global: false,
            provenance: provenance.clone(),
        };
        operation.responses.push(Response {
            status: 200,
            body: Some(SchemaRef {
                ref_id: "Payload".to_string(),
                provenance: None,
            }),
            body_kind: "json".to_string(),
            content_type: Some("application/json".to_string()),
            content_types: Vec::new(),
            headers: Vec::new(),
        });
        let graph = ApiGraph {
            operations: vec![operation],
            schemas: vec![Schema {
                id: "Payload".to_string(),
                name: "Payload".to_string(),
                body: Type::Object(vec![Field {
                    json_name: "value".to_string(),
                    serializer_may_omit: false,
                    deserializer_accepts_absent: true,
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
                provenance,
            }],
            ..ApiGraph::default()
        };
        let text = GraphArtifact::new(graph)
            .to_json()
            .expect("serialize unprojected fixture");

        let error = parse_base_artifact("main", GRAPH_ARTIFACT_PATH, text.as_bytes())
            .expect_err("unprojected graph must fail");
        assert!(matches!(error, CoreError::BaseGraphCorrupt { .. }));
        assert!(error.to_string().contains("not generation-projected"));
    }

    #[test]
    fn bounds_git_failure_detail_on_unicode_boundaries() {
        let detail = "é".repeat(600);
        let bounded = bounded_git_detail(&detail);
        assert_eq!(bounded.chars().count(), 513);
        assert!(bounded.ends_with('…'));
        assert_eq!(bounded_git_detail("short detail"), "short detail");
    }

    #[test]
    fn ref_text_is_an_argument_not_a_shell_expression() {
        let fixture = real_git_fixture();
        let marker = fixture.join("must-not-exist");
        let reference = format!("HEAD;touch {}", marker.display());
        let error =
            load_base_graph_with(&fixture, &reference, GRAPH_ARTIFACT_PATH, OsStr::new("git"))
                .unwrap_err();
        assert!(matches!(error, CoreError::BaseRefUnresolvable { .. }));
        assert!(!marker.exists());
        std::fs::remove_dir_all(fixture).unwrap();
    }
}
