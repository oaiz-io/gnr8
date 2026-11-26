//! Each SDK target emits only the models its own operations reach.
//!
//! The `model-reach` fixture puts one model in each position the walk must follow:
//!
//! | model                         | reached                                                     |
//! |-------------------------------|-------------------------------------------------------------|
//! | `CatalogProduct`              | only through `OrderLine`, a nested array item               |
//! | `OrderStatus`, `SortOrder`    | an enum, only through a field and a query parameter         |
//! | `PaymentMethod`               | a union, whose variants `CardPayment` and `BankTransfer` are reached only through it |
//! | `GiftTag`                     | only as a map value                                         |
//! | `TreeNode`, `TreeEdge`        | recursive and mutually recursive                            |
//! | `OrderTotal` → `MoneyAmount`  | an alias, and the schema it names                           |
//! | `CouponDiscount`              | only through a nullable field                               |
//! | `OrderProblem`                | only as a 404 error body                                    |
//! | `OrderDraft`                  | only as a request body                                      |
//! | `AuditLog`, `AuditEntry`      | only by `listAudit`, which the targets here exclude         |
//! | `UnusedThing`, `UnusedChild`  | by no operation                                             |
//! | `OrderWebhook`                | by no operation; the targets declare it as a model root, and it reaches `WebhookPayload` and `Order` |
//!
//! The registered-schema cases register `UnusedThing` as an input and `Order` and `AuditLog` as
//! outputs, the way `ApiOverrides::register_input_schema` and `register_output_schema` do.
//!
//! Go has no sum types and the Rust SDK refuses a union, so both read the fixture without
//! `PaymentMethod` and its variants.
//!
//! The `registered-schema-roots` fixture runs the whole pipeline over an `OpenAPI` document with
//! `SupportTicket` and `Book` registered, a full target beside it, and narrow targets that leave out
//! every operation or every operation but `getBook`.
//!
//! Each case also builds what it emits: `go build`, a Python import of every reached model from the
//! package root, `tsc` over a file importing every reached model from the index, and `cargo check`
//! over a crate naming every reached model. A dangling
//! reference or a missing export fails there. A missing toolchain skips that step.

// Tests legitimately use unwrap/expect/panic (rust-best-practices skill ch.4).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use gnr8_engine::graph::{ApiGraph, SchemaUse, SchemaUseRoot};
use gnr8_engine::sdk::builtins::{generate_target, PlanTargets};
use gnr8_engine::sdk::prelude::*;
use gnr8_engine::sdk::{Artifacts, BuiltinTarget, Cx, TargetStage};
use gnr8_engine::CoreError;

const FIXTURE: &str = include_str!("../../../fixtures/sdk-targets/model-reach.json");
const REGISTERED_SPEC: &str =
    include_str!("../../../fixtures/sdk-targets/registered-schema-roots.yaml");

/// What every target in this file keeps, beside its operations' own bodies.
const REACHED: [&str; 18] = [
    "BankTransfer",
    "CardPayment",
    "CatalogProduct",
    "CouponDiscount",
    "GiftTag",
    "MoneyAmount",
    "Order",
    "OrderDraft",
    "OrderLine",
    "OrderProblem",
    "OrderStatus",
    "OrderTotal",
    "OrderWebhook",
    "PaymentMethod",
    "SortOrder",
    "TreeEdge",
    "TreeNode",
    "WebhookPayload",
];

/// Reached only by the excluded operation.
const EXCLUDED: [&str; 2] = ["AuditEntry", "AuditLog"];

/// Reached by nothing.
const UNREACHED: [&str; 2] = ["UnusedChild", "UnusedThing"];

/// The union and its variants, which the Go and Rust fixtures leave out.
const UNION: [&str; 3] = ["BankTransfer", "CardPayment", "PaymentMethod"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sdk {
    Go,
    Python,
    TypeScript,
    Rust,
}

const SDKS: [Sdk; 4] = [Sdk::Go, Sdk::Python, Sdk::TypeScript, Sdk::Rust];

/// Whether `sdk` reads the fixture without the union.
fn without_union(sdk: Sdk) -> bool {
    matches!(sdk, Sdk::Go | Sdk::Rust)
}

fn graph(sdk: Sdk) -> ApiGraph {
    let mut graph: serde_json::Value = serde_json::from_str(FIXTURE).unwrap();
    if without_union(sdk) {
        let schemas = graph["schemas"].as_array_mut().unwrap();
        schemas.retain(|schema| !UNION.contains(&schema["name"].as_str().unwrap()));
        for schema in schemas {
            if schema["id"] == "shop.Order" {
                let fields = schema["body"]["of"].as_array_mut().unwrap();
                fields.retain(|field| field["json_name"] != "payment");
            }
        }
    }
    serde_json::from_value(graph).expect("model-reach fixture must deserialize")
}

/// The models `sdk` can emit from `names`.
fn expressible(sdk: Sdk, names: &[&'static str]) -> Vec<&'static str> {
    names
        .iter()
        .copied()
        .filter(|name| !without_union(sdk) || !UNION.contains(name))
        .collect()
}

fn admin() -> OperationSelector {
    OperationSelector::PathPrefix("/admin/".to_string())
}

/// A target for `sdk` writing under `dir`, configured by the same calls in every language.
macro_rules! sdk_target {
    ($sdk:expr, $dir:expr, |$t:ident| $configure:expr) => {
        match $sdk {
            Sdk::Go => BuiltinTarget::GoSdk({
                let $t = GoSdk::new()
                    .module("example.com/shop/sdk")
                    .to($dir)
                    .without_contract_tests();
                $configure
            }),
            Sdk::Python => BuiltinTarget::PySdk({
                let $t = PySdk::new()
                    .module("shop")
                    .to($dir)
                    .without_contract_tests();
                $configure
            }),
            Sdk::TypeScript => BuiltinTarget::TsSdk({
                let $t = TsSdk::new()
                    .module("shop")
                    .to($dir)
                    .without_contract_tests();
                $configure
            }),
            Sdk::Rust => BuiltinTarget::RustSdk({
                let $t = RustSdk::new()
                    .module("shop")
                    .to($dir)
                    .without_contract_tests();
                $configure
            }),
        }
    };
}

/// Every file one target writes, as `(path, text)`, in a plan of `plan`.
fn try_emit(
    target: &BuiltinTarget,
    graph: &ApiGraph,
    plan: &[&BuiltinTarget],
) -> Result<Vec<(String, String)>, CoreError> {
    let targets: Vec<(usize, &BuiltinTarget)> = plan.iter().copied().enumerate().collect();
    let mut out = Artifacts::new();
    generate_target(
        target,
        graph,
        &mut out,
        &Cx::new(std::env::temp_dir()),
        None,
        &PlanTargets::new(&targets),
    )?;
    Ok(out
        .into_files()
        .into_iter()
        .map(|artifact| (artifact.path, artifact.text))
        .collect())
}

fn emit(target: &BuiltinTarget, graph: &ApiGraph) -> Vec<(String, String)> {
    try_emit(target, graph, &[target]).expect("target must generate")
}

/// Whether one of `files` declares the model `name`.
fn declares(sdk: Sdk, files: &[(String, String)], name: &str) -> bool {
    let spellings = match sdk {
        Sdk::Go => vec![format!("\ntype {name} ")],
        Sdk::Python => vec![format!("\nclass {name}("), format!("\n{name} = ")],
        Sdk::TypeScript => vec![
            format!("export interface {name} "),
            format!("export type {name} ="),
            format!("export const {name} ="),
        ],
        Sdk::Rust => vec![
            format!("pub struct {name} "),
            format!("pub enum {name} "),
            format!("pub type {name} ="),
        ],
    };
    files
        .iter()
        .any(|(_, text)| spellings.iter().any(|spelling| text.contains(spelling)))
}

/// Whether any of `files` mentions `name` at all: a model, an export, an import, or a docs line.
fn mentions(files: &[(String, String)], name: &str) -> bool {
    files.iter().any(|(_, text)| text.contains(name))
}

fn assert_models(sdk: Sdk, files: &[(String, String)], present: &[&str], absent: &[&str]) {
    let paths: Vec<&str> = files.iter().map(|(path, _)| path.as_str()).collect();
    for name in present {
        assert!(
            declares(sdk, files, name),
            "{sdk:?} must declare {name}; files: {paths:?}"
        );
    }
    for name in absent {
        assert!(
            !mentions(files, name),
            "{sdk:?} must not mention {name}; files: {paths:?}"
        );
    }
}

#[test]
fn each_sdk_emits_only_the_models_its_operations_and_declared_roots_reach() {
    for sdk in SDKS {
        for split in [false, true] {
            let target = sdk_target!(sdk, "sdk", |t| {
                let t = t.exclude(admin()).model_root("shop.OrderWebhook");
                if split {
                    t.split_files()
                } else {
                    t
                }
            });
            let graph = graph(sdk);
            let files = emit(&target, &graph);
            let absent: Vec<&str> = EXCLUDED.iter().chain(&UNREACHED).copied().collect();
            assert_models(sdk, &files, &expressible(sdk, &REACHED), &absent);
            build(sdk, &files, &expressible(sdk, &REACHED));
        }
    }
}

#[test]
fn without_a_declared_root_the_webhook_models_are_not_emitted() {
    for sdk in SDKS {
        let target = sdk_target!(sdk, "sdk", |t| t.exclude(admin()));
        let files = emit(&target, &graph(sdk));
        assert_models(
            sdk,
            &files,
            &expressible(sdk, &["Order", "PaymentMethod", "TreeNode"]),
            &["OrderWebhook", "WebhookPayload", "AuditLog", "UnusedThing"],
        );
    }
}

#[test]
fn a_root_may_name_a_model_by_its_bare_name() {
    for sdk in SDKS {
        let target = sdk_target!(sdk, "sdk", |t| t.model_root("OrderWebhook"));
        let files = emit(&target, &graph(sdk));
        assert_models(
            sdk,
            &files,
            &["OrderWebhook", "WebhookPayload", "AuditLog"],
            &["UnusedThing"],
        );
    }
}

#[test]
fn all_models_emits_every_model_but_those_only_excluded_operations_reach() {
    for sdk in SDKS {
        let every: Vec<&str> = REACHED
            .iter()
            .chain(&EXCLUDED)
            .chain(&UNREACHED)
            .copied()
            .collect();

        let target = sdk_target!(sdk, "sdk", |t| t.all_models());
        let files = emit(&target, &graph(sdk));
        assert_models(sdk, &files, &expressible(sdk, &every), &[]);
        build(sdk, &files, &expressible(sdk, &every));

        let target = sdk_target!(sdk, "sdk", |t| t.exclude(admin()).all_models());
        let files = emit(&target, &graph(sdk));
        let kept: Vec<&str> = REACHED.iter().chain(&UNREACHED).copied().collect();
        assert_models(sdk, &files, &expressible(sdk, &kept), &EXCLUDED);
    }
}

#[test]
fn an_allowlist_target_and_a_full_target_keep_their_own_models() {
    for sdk in SDKS {
        let graph = graph(sdk);
        // Everything but `getOrder` is left out.
        let only_get_order =
            OperationSelector::Not(Box::new(OperationSelector::operation("getOrder")));
        let allowlist = sdk_target!(sdk, "allowlist", |t| t.exclude(only_get_order.clone()));
        let full = sdk_target!(sdk, "full", |t| t);
        let plan = [&allowlist, &full];

        let allowlist_files = try_emit(&allowlist, &graph, &plan).unwrap();
        assert_models(
            sdk,
            &allowlist_files,
            &expressible(
                sdk,
                &["Order", "OrderProblem", "SortOrder", "CatalogProduct"],
            ),
            &["OrderDraft", "AuditLog", "OrderWebhook", "UnusedThing"],
        );
        let full_files = try_emit(&full, &graph, &plan).unwrap();
        assert_models(
            sdk,
            &full_files,
            &["Order", "OrderDraft", "AuditLog", "AuditEntry", "SortOrder"],
            &["OrderWebhook", "UnusedThing"],
        );

        assert_eq!(
            allowlist_files,
            emit(&allowlist, &graph),
            "{sdk:?}: the full target beside it must not change the allowlist target"
        );
        assert_eq!(
            full_files,
            emit(&full, &graph),
            "{sdk:?}: the allowlist target beside it must not change the full target"
        );
    }
}

#[test]
fn a_root_that_names_no_schema_is_a_configuration_error() {
    for sdk in SDKS {
        let target = sdk_target!(sdk, "sdk", |t| t.model_root("shop.Gone"));
        let error = try_emit(&target, &graph(sdk), &[&target])
            .expect_err("a stale model root must fail")
            .to_string();
        assert!(error.contains("shop.Gone"), "{error}");
        assert!(error.contains("model root"), "{error}");
    }
}

#[test]
fn a_root_beside_all_models_is_a_configuration_error() {
    for sdk in SDKS {
        let target = sdk_target!(sdk, "sdk", |t| t
            .all_models()
            .model_root("shop.OrderWebhook"));
        let error = try_emit(&target, &graph(sdk), &[&target])
            .expect_err("a root beside all_models must fail")
            .to_string();
        assert!(error.contains("all_models"), "{error}");
        assert!(error.contains("shop.OrderWebhook"), "{error}");
    }
}

/// `graph(sdk)` with `UnusedThing` registered as an input and `Order` and `AuditLog` as outputs.
fn registered_graph(sdk: Sdk) -> ApiGraph {
    let mut graph = graph(sdk);
    for (schema_id, use_) in [
        ("shop.UnusedThing", SchemaUse::Input),
        ("shop.Order", SchemaUse::Output),
        ("admin.AuditLog", SchemaUse::Output),
    ] {
        graph.schema_uses.push(SchemaUseRoot {
            schema_id: schema_id.to_string(),
            use_,
        });
    }
    graph
}

#[test]
fn a_target_emits_the_registered_schemas_by_default() {
    for sdk in SDKS {
        let target = sdk_target!(sdk, "sdk", |t| t.exclude(admin()));
        let files = emit(&target, &registered_graph(sdk));
        let present = [
            "Order",
            "UnusedThing",
            "UnusedChild",
            "AuditLog",
            "AuditEntry",
        ];
        assert_models(sdk, &files, &present, &["OrderWebhook"]);
    }
}

#[test]
fn without_registered_schema_roots_a_target_emits_what_its_operations_and_roots_reach() {
    for sdk in SDKS {
        let graph = registered_graph(sdk);
        let target = sdk_target!(sdk, "sdk", |t| t
            .exclude(admin())
            .model_root("shop.OrderWebhook")
            .without_registered_schema_roots());
        let files = emit(&target, &graph);
        // `Order` is registered and reached by `getOrder`, so it stays.
        let absent: Vec<&str> = EXCLUDED.iter().chain(&UNREACHED).copied().collect();
        assert_models(sdk, &files, &expressible(sdk, &REACHED), &absent);
        build(sdk, &files, &expressible(sdk, &REACHED));

        let target = sdk_target!(sdk, "sdk", |t| t
            .exclude(admin())
            .without_registered_schema_roots());
        let files = emit(&target, &graph);
        assert_models(
            sdk,
            &files,
            &["Order"],
            &["OrderWebhook", "UnusedThing", "AuditLog"],
        );
    }
}

#[test]
fn without_registered_schema_roots_changes_nothing_when_none_are_registered() {
    for sdk in SDKS {
        let graph = graph(sdk);
        let default = sdk_target!(sdk, "sdk", |t| t.exclude(admin()));
        let opted_out = sdk_target!(sdk, "sdk", |t| t
            .exclude(admin())
            .without_registered_schema_roots());
        assert_eq!(emit(&default, &graph), emit(&opted_out, &graph), "{sdk:?}");
    }
}

#[test]
fn an_opted_out_target_does_not_change_the_target_beside_it() {
    for sdk in SDKS {
        let graph = registered_graph(sdk);
        let everything = OperationSelector::PathPrefix("/".to_string());
        let narrow = sdk_target!(sdk, "narrow", |t| t
            .exclude(everything.clone())
            .without_registered_schema_roots());
        let full = sdk_target!(sdk, "full", |t| t);
        let plan = [&narrow, &full];

        let narrow_files = try_emit(&narrow, &graph, &plan).unwrap();
        assert_models(
            sdk,
            &narrow_files,
            &[],
            &["Order", "UnusedThing", "AuditLog"],
        );
        let full_files = try_emit(&full, &graph, &plan).unwrap();
        assert_models(sdk, &full_files, &["Order", "UnusedThing", "AuditLog"], &[]);
        assert_eq!(full_files, emit(&full, &graph), "{sdk:?}");
    }
}

#[test]
fn without_registered_schema_roots_beside_all_models_is_a_configuration_error() {
    for sdk in SDKS {
        let target = sdk_target!(sdk, "sdk", |t| t
            .all_models()
            .without_registered_schema_roots());
        let error = try_emit(&target, &registered_graph(sdk), &[&target])
            .expect_err("the opt-out beside all_models must fail")
            .to_string();
        assert!(error.contains("all_models"), "{error}");
        assert!(error.contains("without_registered_schema_roots"), "{error}");
    }
}

/// Every file the pipeline over [`REGISTERED_SPEC`] writes under `dir`, with `SupportTicket`
/// registered as an input and `Book` as an output, and `narrow` beside a full target in `full`.
fn run_registered_pipeline(sdk: Sdk, narrow: BuiltinTarget) -> Vec<(String, String)> {
    let root = unique_temp_dir("registered");
    std::fs::write(root.join("openapi.yaml"), REGISTERED_SPEC).unwrap();
    let pipeline = Pipeline::new()
        .source(OpenApi::new().input("openapi.yaml"))
        .transform(
            ApiOverrides::new()
                .register_input_schema("SupportTicket")
                .register_output_schema("Book"),
        )
        .target(TargetStage::Builtin(sdk_target!(sdk, "full", |t| t)))
        .target(TargetStage::Builtin(narrow));
    let outcome = gnr8_engine::pipeline::run_in_process(&pipeline, &Cx::new(&root), None)
        .expect("pipeline must generate");
    std::fs::remove_dir_all(&root).unwrap();
    outcome
        .artifacts
        .into_iter()
        .map(|artifact| (artifact.path, artifact.text))
        .collect()
}

/// The files of `files` written under `dir/`.
fn under(files: &[(String, String)], dir: &str) -> Vec<(String, String)> {
    files
        .iter()
        .filter(|(path, _)| path.starts_with(&format!("{dir}/")))
        .cloned()
        .collect()
}

#[test]
fn a_narrow_target_leaves_the_registered_schemas_to_the_full_target() {
    let every = || OperationSelector::PathPrefix("/".to_string());
    let only_get_book =
        || OperationSelector::Not(Box::new(OperationSelector::operation("getBook")));
    let registered = ["SupportTicket", "SupportNote"];
    for sdk in SDKS {
        // Without the opt-out, a target that keeps no operation still writes the registered schemas.
        let files =
            run_registered_pipeline(sdk, sdk_target!(sdk, "narrow", |t| t.exclude(every())));
        assert_models(sdk, &under(&files, "narrow"), &registered, &["StaffMember"]);
        let full = under(&files, "full");
        assert_models(
            sdk,
            &full,
            &["Book", "Author", "StaffMember", "SupportTicket"],
            &[],
        );

        let files = run_registered_pipeline(
            sdk,
            sdk_target!(sdk, "narrow", |t| t
                .exclude(every())
                .without_registered_schema_roots()),
        );
        let narrow = under(&files, "narrow");
        assert_models(
            sdk,
            &narrow,
            &[],
            &["Book", "StaffMember", "SupportTicket", "SupportNote"],
        );
        assert_eq!(
            under(&files, "full"),
            full,
            "{sdk:?}: the opt-out must not change the full target"
        );

        // `Book` is registered too, and `getBook` reaches it, so it stays; `BookWebhook` reaches
        // `Book` but nothing reaches `BookWebhook` until it is a model root.
        let files = run_registered_pipeline(
            sdk,
            sdk_target!(sdk, "narrow", |t| t
                .exclude(only_get_book())
                .without_registered_schema_roots()),
        );
        let narrow = under(&files, "narrow");
        assert_models(
            sdk,
            &narrow,
            &["Book", "Author"],
            &["StaffMember", "SupportTicket", "SupportNote", "BookWebhook"],
        );
        build(sdk, &narrow, &["Book", "Author"]);

        let files = run_registered_pipeline(
            sdk,
            sdk_target!(sdk, "narrow", |t| t
                .exclude(only_get_book())
                .model_root("BookWebhook")
                .without_registered_schema_roots()),
        );
        let narrow = under(&files, "narrow");
        assert_models(
            sdk,
            &narrow,
            &["Book", "Author", "BookWebhook"],
            &["StaffMember", "SupportTicket", "SupportNote"],
        );
        assert_eq!(under(&files, "full"), full, "{sdk:?}");
    }
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_temp_dir(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "gnr8-model-reach-{label}-{}-{seq}-{nanos}",
        std::process::id(),
    ));
    std::fs::create_dir_all(&dir).expect("create unique temp dir");
    dir
}

/// Write `files` (each under the target's `sdk/` dir) into `root`.
fn write(files: &[(String, String)], root: &Path) {
    for (path, text) in files {
        let relative = path.split_once('/').map_or(path.as_str(), |(_, rest)| rest);
        let destination = root.join(relative);
        std::fs::create_dir_all(destination.parent().unwrap()).unwrap();
        std::fs::write(destination, text).unwrap();
    }
}

fn run(program: &str, args: &[&str], dir: &Path, envs: &[(&str, &str)]) -> Option<String> {
    let output = Command::new(program)
        .args(args)
        .current_dir(dir)
        .envs(envs.iter().copied())
        .output()
        .ok()?;
    assert!(
        output.status.success(),
        "{program} {args:?} failed in {}:\n{}\n{}",
        dir.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Build the emitted SDK and import `models` from its public surface.
fn build(sdk: Sdk, files: &[(String, String)], models: &[&str]) {
    let dir = unique_temp_dir(&format!("{sdk:?}").to_lowercase());
    match sdk {
        Sdk::Go => {
            write(files, &dir);
            let envs = [("GOPROXY", "off"), ("GOFLAGS", "-mod=mod")];
            if run("go", &["build", "./..."], &dir, &envs).is_none() {
                eprintln!("skipping the Go build: go is not available");
            }
        }
        Sdk::Python => {
            write(files, &dir.join("shop"));
            std::fs::write(dir.join("pydantic.py"), PYDANTIC_STUB).unwrap();
            let import = format!("from shop import {}", models.join(", "));
            let envs = [("PYTHONDONTWRITEBYTECODE", "1"), ("PYTHONNOUSERSITE", "1")];
            if run("python3", &["-c", &import], &dir, &envs).is_none() {
                eprintln!("skipping the Python import: python3 is not available");
            }
        }
        Sdk::TypeScript => {
            let tsc = concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../tsextract/node_modules/typescript/bin/tsc"
            );
            if Path::new(tsc).exists() {
                write(files, &dir);
                let uses: Vec<String> = models
                    .iter()
                    .map(|name| format!("export type Use{name} = {name};"))
                    .collect();
                let consumer = format!(
                    "import type {{ {} }} from \"./index\";\n{}\n",
                    models.join(", "),
                    uses.join("\n")
                );
                std::fs::write(dir.join("consumer.ts"), consumer).unwrap();
                let args = [
                    tsc,
                    "--noEmit",
                    "--strict",
                    "--target",
                    "es2022",
                    "--module",
                    "esnext",
                    "--moduleResolution",
                    "bundler",
                    "--lib",
                    "es2022,dom",
                    "consumer.ts",
                ];
                if run("node", &args, &dir, &[]).is_none() {
                    eprintln!("skipping tsc: node is not available");
                }
            } else {
                eprintln!("skipping tsc: {tsc} is not installed");
            }
        }
        Sdk::Rust => build_rust(files, models, &dir),
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `cargo check` the emitted crate with a function naming every model in `models`.
///
/// The lockfile is the `rust-models` consumer fixture's, which pins `serde` and `serde_json`, so
/// the check is `--locked` and not `--offline`: no other build on the machine is sure to have
/// fetched those versions. The crate takes a name of its own, because crates under one name share
/// a build record in the target directory every Rust check here shares.
fn build_rust(files: &[(String, String)], models: &[&str], dir: &Path) {
    const PACKAGE: &str = "name = \"jobs-consumer\"\n";
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = format!("shop-reach-{seq}");
    write(files, dir);
    let manifest = std::fs::read_to_string(dir.join("Cargo.toml"))
        .unwrap()
        .replace("name = \"shop\"\n", &format!("name = \"{name}\"\n"));
    std::fs::write(dir.join("Cargo.toml"), format!("{manifest}\n[workspace]\n")).unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/rust-models/consumer/Cargo.lock");
    let lock = std::fs::read_to_string(fixture)
        .unwrap()
        .replace(PACKAGE, &format!("name = \"{name}\"\n"));
    std::fs::write(dir.join("Cargo.lock"), lock).unwrap();
    let uses: Vec<String> = models
        .iter()
        .map(|name| format!("models::{name}"))
        .collect();
    let mut lib = std::fs::read_to_string(dir.join("src/lib.rs")).unwrap();
    let _ = std::fmt::Write::write_fmt(
        &mut lib,
        format_args!("\npub fn reached(_: ({},)) {{}}\n", uses.join(", ")),
    );
    std::fs::write(dir.join("src/lib.rs"), lib).unwrap();
    let target = Path::new(env!("CARGO_TARGET_TMPDIR")).join("rust-models-target");
    let target = target.to_string_lossy().into_owned();
    if run(
        env!("CARGO"),
        &["check", "--quiet", "--locked"],
        dir,
        &[("CARGO_TARGET_DIR", target.as_str())],
    )
    .is_none()
    {
        eprintln!("skipping cargo check: cargo is not available");
    }
}

/// Enough of Pydantic for a generated package to import: the class bodies run, nothing validates.
const PYDANTIC_STUB: &str = r"class ConfigDict(dict):
    pass


def Field(default=None, *args, **kwargs):
    return default


class ValidationError(ValueError):
    pass


class BaseModel:
    def __init__(self, **kwargs):
        for name, value in kwargs.items():
            setattr(self, name, value)
";
