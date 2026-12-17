//! Synthetic consumer data. Each operation supplies its group, input and result schema.
use gnr8::sdk::prelude::*;
use std::collections::BTreeSet;

const OPERATIONS: &[(&str, &str, &str)] = &[
    ("catalog", "Search", "Matches"),
    ("files", "Upload", "Receipt"),
];

fn main() -> std::process::ExitCode {
    let mut uses = ApiOverrides::new();
    let mut inputs = BTreeSet::new();
    let mut outputs = BTreeSet::new();
    let mut models = RustModels::new().to("consumer/src/models").split_files();
    for &(group, input, result) in OPERATIONS {
        // Several operations can share a schema. Register each direction only once.
        if inputs.insert(input) {
            uses = uses.register_input_schema(input);
        }
        if outputs.insert(result) {
            uses = uses.register_output_schema(result);
        }
        if group == "catalog" {
            models = models.model_root(input).model_root(result);
        }
    }

    // Compare the full Rust and Python targets with the same HTTP exclusion.
    let admin = OperationSelector::PathPrefix("/admin/".into());
    gnr8::worker::run(
        Pipeline::new()
            .source(OpenApi::new().input("registry/catalog.yaml"))
            .transform(uses)
            .target(models)
            .target(
                RustModels::new()
                    .to("consumer/src/all")
                    .all_models()
                    .exclude(admin.clone()),
            )
            .target(
                PySdk::new()
                    .module("catalog")
                    .to("catalog")
                    .dataclasses()
                    .source_only()
                    .all_models()
                    .exclude(admin),
            ),
    )
}
