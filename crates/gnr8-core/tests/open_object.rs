//! A map of free-form values and a free-form value are two graph facts, and every target keeps
//! them apart where its language can.
//!
//! A Go `map[string]any` is written by `encoding/json` as a JSON object (or `null`), never as a
//! scalar or an array; a Go `any` or `json.RawMessage` holds any JSON value at all. The graph
//! states the first as `Map { key: string, value: Any }` and the second as `Any`. Each target here
//! renders both from one graph, and the test pins what each one publishes for the map.

// Tests legitimately use unwrap/expect/panic (rust-best-practices skill ch.4).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeSet;

use gnr8_engine::analyze::facts::FieldMeta;
use gnr8_engine::changes::{diff_base_graph, load_base_graph, BaseGraph};
use gnr8_engine::graph::{ApiGraph, Field, Schema, SchemaUse, SchemaUseRoot, SourceSpan, Type};
use gnr8_engine::graph_artifact::GraphArtifact;
use gnr8_engine::sdk::builtins::{generate_target, PlanTargets};
use gnr8_engine::sdk::prelude::*;
use gnr8_engine::sdk::{Artifacts, BuiltinTarget, Cx, StagePlan};

fn required(json_name: &str, schema: Type) -> Field {
    Field {
        json_name: json_name.to_string(),
        serializer_may_omit: false,
        deserializer_accepts_absent: false,
        deserializer_accepts_null: false,
        serializer_may_emit_null: false,
        validator_requires_presence: true,
        validator_rejects_null: true,
        schema,
        description: None,
        example: None,
        meta: FieldMeta::default(),
    }
}

fn open_object() -> Type {
    Type::Map {
        key: Box::new(Type::string()),
        value: Box::new(Type::Any {}),
    }
}

fn git(dir: &std::path::Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

fn compare(
    project: &std::path::Path,
    base: &BaseGraph,
    current: &ApiGraph,
) -> gnr8_engine::changes::ChangeReport {
    let plan = StagePlan::of(&Pipeline::new().source(GoGin::new().inputs(["."])));
    let view = base.clone().into_comparison(project, &plan, current);
    diff_base_graph(&view, current, &BTreeSet::new(), &[]).unwrap()
}

fn commit_graph(dir: &std::path::Path, graph: ApiGraph, version: &str) -> BaseGraph {
    let project = dir.join("service");
    std::fs::create_dir_all(project.join(".gnr8/src")).unwrap();
    std::fs::create_dir_all(project.join("generated")).unwrap();
    std::fs::write(project.join(".gnr8/src/main.rs"), "fn main() { panic!() }").unwrap();
    std::fs::write(
        project.join(".gnr8/Cargo.lock"),
        format!(
            r#"version = 4
[[package]]
name = "gnr8"
version = "{version}"
source = "registry+https://github.com/rust-lang/crates.io-index"
"#
        ),
    )
    .unwrap();
    let artifact = GraphArtifact::new(graph);
    assert_eq!(artifact.schema_version, 3);
    std::fs::write(
        project.join("generated/gnr8.graph.json"),
        artifact.to_json().unwrap(),
    )
    .unwrap();
    git(dir, &["init", "--quiet"]);
    git(dir, &["add", "-f", "service"]);
    git(dir, &["commit", "--quiet", "-m", "save graph"]);
    load_base_graph(&project, "HEAD").unwrap()
}

#[test]
fn a_transformed_sibling_cannot_lend_its_map_diagnostic_to_another_wire_field() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("map-tags-{}", std::process::id()));
    let project = dir.join("service");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        project.join("go.mod"),
        "module example.com/records\n\ngo 1.23\n",
    )
    .unwrap();
    let source = r#"package records
type Record struct {
    Metadata map[string]any `json:"other"`
    Other any `json:"metadata"`
}
"#;
    let extract = |text: &str| {
        std::fs::write(project.join("records.go"), text).unwrap();
        let mut graph = gnr8_engine::analyze::build_graph(project.to_str().unwrap()).unwrap();
        // An unchanged field type override hides the map at "other".
        let Type::Object(fields) = &mut graph.schemas[0].body else {
            panic!()
        };
        fields
            .iter_mut()
            .find(|f| f.json_name == "other")
            .unwrap()
            .schema = Type::string();
        graph
    };
    let old = commit_graph(&dir, extract(source), "0.23.0");
    let current = extract(&source.replace("Other any", "Other map[string]any"));
    let report = compare(&project, &old, &current);
    std::fs::remove_dir_all(dir).unwrap();
    assert!(
        report.changes.iter().any(|c| c.gating
            && c.subject.as_deref() == Some("Record.metadata")
            && c.code == "schema.type.changed"),
        "{report:?}"
    );
}

#[test]
fn go_source_distinguishes_arbitrary_json_from_named_embedded_and_array_maps() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("maps-{}", std::process::id()));
    let project = dir.join("service");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        project.join("go.mod"),
        "module example.com/records\n\ngo 1.23\n",
    )
    .unwrap();
    std::fs::create_dir_all(project.join("shared")).unwrap();
    std::fs::write(
        project.join("shared/details.go"),
        r#"package shared
type Details struct { Labels map[string]any `json:"labels"` }
"#,
    )
    .unwrap();
    let source = r#"package records
import "encoding/json"
import "example.com/records/shared"
type Unrelated struct { ID string `json:"id"` }
type Dictionary map[string]any
type Record struct {
    shared.Details
    Codes Dictionary `json:"codes"`
    Value any `json:"value"`
    Raw json.RawMessage `json:"raw"`
    Rows []*map[string]any `json:"rows"`
}
"#;
    let extract = |text: &str| {
        std::fs::write(project.join("records.go"), text).unwrap();
        gnr8_engine::analyze::build_graph(project.to_str().unwrap()).unwrap()
    };
    let mut base = extract(source);
    // Reproduce the erased leaves, keeping the real Go diagnostic identities.
    for schema in &mut base.schemas {
        match &mut schema.body {
            Type::Object(fields) => {
                for field in fields {
                    match field.json_name.as_str() {
                        "labels" => field.schema = Type::Any {},
                        "rows" => field.schema = Type::array(Type::Any {}),
                        _ => {}
                    }
                }
            }
            ty if schema.name == "Dictionary" => *ty = Type::Any {},
            _ => {}
        }
    }

    // The named map, embedded Labels and array of map pointers all have
    // direct evidence. Only the two actual narrowings should survive.
    let old = commit_graph(&dir, base.clone(), "0.23.0");
    let current = extract(
        &source
            .replace("import \"encoding/json\"", "")
            .replace("Value any", "Value map[string]any")
            .replace("Raw json.RawMessage", "Raw map[string]any"),
    );

    let compare = |base: &BaseGraph| compare(&project, base, &current);
    let report = compare(&old);
    let subjects: Vec<_> = report
        .changes
        .iter()
        .map(|c| c.subject.as_deref().unwrap())
        .collect();
    assert_eq!(subjects, ["Record.raw", "Record.value"], "{report:?}");

    // Setting a map to Any in a transform can leave exactly the same graph.
    // The identical bytes under a newer SDK must still show all six changes.
    let strict = diff_base_graph(&old, &current, &BTreeSet::new(), &[]).unwrap();
    assert_eq!(strict.summary.breaking, 6);
    let overridden = commit_graph(&dir, base, "0.24.0");
    assert_eq!(old.graph, overridden.graph);
    assert_eq!(compare(&overridden), strict);
    assert_eq!(compare(&old), report, "use the resolved base commit");

    // An unrelated worker edit is no evidence about the base declaration.
    std::fs::write(project.join(".gnr8/src/main.rs"), "fn main() {}").unwrap();
    assert_eq!(compare(&old), report);
    assert_eq!(compare(&overridden), strict);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn archived_map_proof_is_field_local_and_preserves_every_other_axis() {
    fn field(graph: &mut ApiGraph) -> &mut Field {
        let Type::Object(fields) = &mut graph.schemas[0].body else {
            panic!()
        };
        &mut fields[0]
    }

    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("map-axes-{}", std::process::id()));
    let project = dir.join("service");
    let input = project.join("api");
    std::fs::create_dir_all(&input).unwrap();
    std::fs::write(
        input.join("go.mod"),
        "module example.com/records\n\ngo 1.23\n",
    )
    .unwrap();
    let file = input.join("record.go");
    std::fs::write(
        &file,
        r#"package records
type Record struct { Attributes *map[string]any `json:"custom_name"` }
"#,
    )
    .unwrap();
    let mut current = gnr8_engine::analyze::build_graph(input.to_str().unwrap()).unwrap();
    current.schemas[0].id.push_str("::input");
    current.schemas[0].name = "BookInput".into();
    let mut old = current.clone();
    field(&mut old).schema = Type::Any {};
    let base = commit_graph(&dir, old, "0.23.0");
    let plan = StagePlan::of(&Pipeline::new().source(GoGin::new().inputs(["api"])));
    let compare = |base: &BaseGraph, now: &ApiGraph| {
        let view = base.clone().into_comparison(&project, &plan, now);
        diff_base_graph(&view, now, &BTreeSet::new(), &[]).unwrap()
    };
    // Only the base blob can witness the old wire binding. A different working
    // file at the same path must have no bearing on the already extracted pair.
    std::fs::write(&file, "package records").unwrap();
    assert!(compare(&base, &current).changes.is_empty());

    for (key, value) in [
        (Type::integer(), Type::Any {}),
        (Type::string(), Type::string()),
    ] {
        let mut changed = current.clone();
        field(&mut changed).schema = Type::Map {
            key: Box::new(key),
            value: Box::new(value),
        };
        assert!(compare(&base, &changed).is_gating());
    }
    let mut missing = base.clone();
    missing.graph.diagnostics.clear();
    assert!(compare(&missing, &current).is_gating());
    let mut ambiguous = base.clone();
    ambiguous
        .graph
        .diagnostics
        .extend(base.graph.diagnostics.clone());
    assert!(compare(&ambiguous, &current).is_gating());

    // A package declaration outside the diagnosed file can change a key
    // even when the map declaration itself is byte-for-byte identical.
    git(&dir, &["restore", "service/api/record.go"]);
    std::fs::write(
        input.join("keys.go"),
        "package records\ntype string = int\n",
    )
    .unwrap();
    let shadowed = commit_graph(&dir, base.graph.clone(), "0.23.0");
    assert!(compare(&shadowed, &current).is_gating());
    assert!(compare(&base, &current).changes.is_empty());

    let attributes = field(&mut current);
    attributes.deserializer_accepts_absent = false;
    attributes.deserializer_accepts_null = false;
    attributes.meta.constraints.min_properties = Some(2);
    let report = compare(&base, &current);
    assert_eq!(report.summary.gating, 3, "{report:?}");
    for code in [
        "schema.property.required.added",
        "schema.property.nullability.removed",
        "schema.property.constraints.changed",
    ] {
        assert!(
            report.changes.iter().any(|c| c.gating && c.code == code),
            "{report:?}"
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// `jobs.Record` holds an open object, one free-form value, and a list of them; the service writes
/// it, so every SDK emits it.
fn graph() -> ApiGraph {
    let record = Schema {
        id: "jobs.Record".to_string(),
        name: "Record".to_string(),
        body: Type::Object(vec![
            required("cell", Type::Any {}),
            required("cells", Type::array(Type::Any {})),
            required("properties", open_object()),
        ]),
        enum_source_order: Vec::new(),
        provenance: SourceSpan {
            file: "jobs.go".to_string(),
            start_line: 1,
            end_line: 1,
        },
    };
    let mut graph: ApiGraph = serde_json::from_value(serde_json::json!({
        "module": "example.com/jobs",
        "base_path": "/",
        "title": "Jobs",
        "security": [],
        "diagnostics": [],
        "operations": [],
        "schemas": [record],
    }))
    .unwrap();
    graph.schema_uses = vec![SchemaUseRoot {
        schema_id: "jobs.Record".to_string(),
        use_: SchemaUse::Output,
    }];
    graph
}

/// Every file `spec` writes, concatenated.
fn emit(spec: &BuiltinTarget) -> String {
    let targets = [(0, spec)];
    let mut out = Artifacts::new();
    generate_target(
        spec,
        &graph(),
        &mut out,
        &Cx::new(std::env::temp_dir()),
        None,
        &PlanTargets::new(&targets),
    )
    .expect("target generates");
    out.into_files()
        .into_iter()
        .map(|artifact| artifact.text)
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn openapi_publishes_the_map_as_an_open_object() {
    let text = emit(&BuiltinTarget::OpenApi31Json(
        OpenApi31Json::new().to("openapi.json"),
    ));
    let doc: serde_json::Value = serde_json::from_str(&text).unwrap();
    let properties = &doc["components"]["schemas"]["Record"]["properties"];
    // Its values are free-form, not objects: `additionalProperties: true`, the schema the OpenAPI
    // source imports back as this same map.
    assert_eq!(
        properties["properties"],
        serde_json::json!({"type": "object", "additionalProperties": true}),
        "{properties:#}"
    );
    assert!(properties["cells"]["items"].is_object(), "{properties:#}");
}

#[test]
fn the_sdks_render_the_map_as_a_string_keyed_map() {
    let go = emit(&BuiltinTarget::GoSdk(
        GoSdk::new()
            .module("example.com/jobs/sdk")
            .to("go")
            .without_contract_tests()
            .source_only(),
    ));
    assert!(go.contains("Properties map[string]any"), "{go}");

    let python = emit(&BuiltinTarget::PySdk(
        PySdk::new()
            .module("jobs-sdk")
            .to("py")
            .without_contract_tests()
            .source_only(),
    ));
    assert!(python.contains("properties: dict[str, Any]"), "{python}");

    let typescript = emit(&BuiltinTarget::TsSdk(
        TsSdk::new()
            .module("jobs-sdk")
            .to("ts")
            .without_contract_tests()
            .source_only(),
    ));
    assert!(
        typescript.contains("properties: Record<string, unknown>;"),
        "{typescript}"
    );
}
