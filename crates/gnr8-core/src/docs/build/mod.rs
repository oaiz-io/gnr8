//! The one derivation of the docs model from a projected graph and the plan's sibling SDKs.

use std::collections::{HashMap, HashSet};

use crate::docs::identity::consumer_identity;
use crate::docs::model::{DocsModel, SdkDoc, View};
use crate::graph::direction::{schema_consumers, schema_directions};
use crate::graph::{ApiGraph, EffectiveOperationTags};
use crate::sdk::builtins::SiblingSdk;
use crate::sdk::emit_common::SchemaLookup;
use crate::CoreError;

mod catalog;
mod nav;
mod operation;
mod schema;

pub(crate) use catalog::language_name;

impl DocsModel {
    /// Derive the model for `graph` — the projected graph every target consumes — with samples for
    /// `sdks`, the plan's sibling SDK declarations in plan order, for `view`.
    ///
    /// Rung 0's structural facts are checked here, before anything is rendered: no heading the
    /// renderer emits is empty, no two subjects share a page, and every operation has exactly one
    /// page.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::InvalidExample`] for a declared example that is not a value of its
    /// input, [`CoreError::DocsGen`] for a blank title or group name, a slug collision or an
    /// unwritable page name, and the graph's own error for a fact the shared SDK helpers reject.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn build(
        graph: &ApiGraph,
        sdks: &[SiblingSdk<'_>],
        view: View,
    ) -> Result<Self, CoreError> {
        // Declared examples are sampler inputs: every one is checked before any page samples.
        let lookup = SchemaLookup::new(graph);
        let directions = schema_directions(graph);
        crate::verify::check_declared_examples_with_lookup(graph, &lookup)?;
        // No empty heading: the only headings whose text is not a fixed word, an id or a schema
        // name (each refused elsewhere when it cannot form a page name) are the API title and the
        // group names, so those are checked here. Verbatim prose is the user's and is never read
        // as a heading.
        if graph.title.trim().is_empty() {
            return Err(CoreError::DocsGen {
                message: "the docs cannot print an empty heading: the API title is blank — set \
                          one with SetTitle"
                    .to_string(),
            });
        }
        if let Some(op) = graph.operations.iter().find(|op| {
            op.group
                .as_deref()
                .is_some_and(|group| group.trim().is_empty())
        }) {
            return Err(CoreError::DocsGen {
                message: format!(
                    "the docs cannot print an empty heading: operation '{}' has a blank group \
                     name",
                    op.id
                ),
            });
        }
        // The error catalog is the SDK model's own error plan, so the page lists exactly the error
        // responses every generated client models. The package name plays no part in that plan.
        let errors = crate::sdk::model::SdkModel::build(
            graph,
            "docs",
            graph.base_path.clone(),
            &crate::sdk::layout::SdkFileLayout::default(),
        )?
        .errors;
        let nav = nav::Nav::build(graph, view)?;
        let sdks = sdks
            .iter()
            .map(|sdk| {
                Ok((
                    *sdk,
                    SdkDoc {
                        language: sdk.language(),
                        identity: consumer_identity(*sdk)?,
                    },
                ))
            })
            .collect::<Result<Vec<_>, CoreError>>()?;
        let published_diagnostics: Vec<_> = operation::published_diagnostics(graph).collect();
        let mut diagnostics_by_op: HashMap<&str, Vec<&crate::graph::Diagnostic>> = HashMap::new();
        for &diagnostic in &published_diagnostics {
            if let Some(op_identity) = diagnostic.operation.as_deref() {
                diagnostics_by_op
                    .entry(op_identity)
                    .or_default()
                    .push(diagnostic);
            }
        }
        let effective_tags = EffectiveOperationTags::new(graph);
        // Initialize per-SDK CLI operation sets lazily inside `operation_doc` so any earlier
        // operation error surfaces in the exact same order as before caching.
        let mut sdk_cli_ops: Vec<(&gnr8::sdk::SdkCli, Option<HashSet<&str>>)> = sdks
            .iter()
            .filter_map(|(sdk, _)| match sdk {
                SiblingSdk::Go(t) => t.cli.as_ref(),
                SiblingSdk::Python(t) => t.cli.as_ref(),
                SiblingSdk::TypeScript(_) => None,
            })
            .map(|cli| (cli, None))
            .collect();
        let operations = graph
            .operations
            .iter()
            .map(|op| {
                operation::operation_doc(
                    graph,
                    &lookup,
                    &directions,
                    &effective_tags,
                    &nav,
                    &sdks,
                    &mut sdk_cli_ops,
                    &diagnostics_by_op,
                    op,
                )
            })
            .collect::<Result<Vec<_>, CoreError>>()?;
        if operations.len() != graph.operations.len()
            || nav.operation_count() != graph.operations.len()
        {
            return Err(CoreError::DocsGen {
                message: format!(
                    "StaticDocs rendered {} operation pages for {} operations",
                    nav.operation_count(),
                    graph.operations.len()
                ),
            });
        }
        let mut consumers = schema_consumers(graph).operations;
        let schemas = graph
            .schemas
            .iter()
            .map(|schema| {
                let used_by = consumers
                    .remove(schema.id.as_str())
                    .map(|operations| operations.into_iter().collect())
                    .unwrap_or_default();
                schema::schema_doc(&nav, schema, &directions, used_by)
            })
            .collect::<Result<Vec<_>, CoreError>>()?;
        let (groups, ungrouped) = catalog::groups(graph, &nav);
        let errors = catalog::error_catalog(&lookup, &nav, &errors, &sdks)?;
        let auth = catalog::auth_doc(graph, &sdks)?;
        // A diagnostic naming no operation the graph carries is about the API as a whole, so every
        // published diagnostic is printed exactly once.
        let identities: std::collections::BTreeSet<String> = graph
            .operations
            .iter()
            .map(operation::diagnostic_identity)
            .collect();
        let api_diagnostics = published_diagnostics
            .into_iter()
            .filter(|diagnostic| {
                diagnostic
                    .operation
                    .as_ref()
                    .is_none_or(|identity| !identities.contains(identity))
            })
            .map(operation::diagnostic_doc)
            .collect();
        Ok(Self {
            api: catalog::api_doc(graph),
            sdks: sdks.into_iter().map(|(_, doc)| doc).collect(),
            groups,
            ungrouped,
            operations,
            schemas,
            errors,
            auth,
            api_diagnostics,
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use crate::analyze::facts::Constraints;
    use crate::graph::{Operation, Param, SourceSpan, Type};
    use gnr8::sdk::builtins::{GoSdk, OperationSelector};
    use gnr8::sdk::SdkCli;

    #[test]
    fn operation_example_error_precedes_unmatched_cli_selector_error() {
        let span = SourceSpan {
            file: "api.go".into(),
            start_line: 1,
            end_line: 1,
        };
        let graph = ApiGraph {
            title: "Docs Error Order".into(),
            operations: vec![Operation {
                id: "brokenOp".into(),
                handler: "Broken".into(),
                method: "GET".into(),
                path: "/broken/{id}".into(),
                params: vec![Param {
                    name: "id".into(),
                    location: "path".into(),
                    required: true,
                    schema: Type::Named("pkg.Missing".into()),
                    description: None,
                    example: None,
                    constraints: Constraints::default(),
                    item_constraints: Constraints::default(),
                    default: None,
                    style: None,
                    explode: None,
                    allow_reserved: false,
                    openapi_content: None,
                    openapi_fields: Vec::new(),
                    provenance: span.clone(),
                }],
                request_body: None,
                request_body_required: false,
                request_body_content_type: None,
                request_body_variants: Vec::new(),
                responses: Vec::new(),
                group: None,
                middleware: Vec::new(),
                summary: None,
                description: None,
                security: Vec::new(),
                security_overrides_global: false,
                provenance: span,
            }],
            ..ApiGraph::default()
        };
        let go_sdk = GoSdk::new()
            .to("sdk/go")
            .module("example.com/test/sdk")
            .cli(
                SdkCli::new("acme").commands(OperationSelector::OperationId("doesNotExist".into())),
            );
        let sdks = [SiblingSdk::Go(&go_sdk)];
        let err = DocsModel::build(&graph, &sdks, View::Site)
            .expect_err("broken operation and unmatched CLI selector must fail");
        assert!(
            matches!(err, CoreError::SdkGen { .. }),
            "expected operation example SdkGen error before unmatched CLI Config error, got: {err:?}"
        );
    }
}
