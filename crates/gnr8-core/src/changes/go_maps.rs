//! Bind a historical Go map diagnostic to its exact payload field. Version 3
//! recorded the Go identifier, while the projected schema kept only the wire
//! name. Even a unique case-insensitive match can be wrong after a transform.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::base::{committed_go_sources, has_collapsed_go_maps, BaseGraph};
use crate::analyze::helper::{map_fields, MapField};
use crate::graph::projection::unsplit_id;
use crate::graph::{ApiGraph, Diagnostic, DiagnosticCategory, Type};
use crate::sdk::{stage::PlanStage, BuiltinSource, StagePlan};

impl BaseGraph {
    /// Prepare a comparison-only base using the current project's source identity.
    /// No file is written. Without a verified older writer and an exact binding,
    /// the committed type stands.
    #[must_use]
    pub fn into_comparison(mut self, root: &Path, plan: &StagePlan, current: &ApiGraph) -> Self {
        let [PlanStage::Builtin(BuiltinSource::GoGin(go))] = plan.sources.as_slice() else {
            return self;
        };
        let [input] = go.inputs.as_slice() else {
            return self;
        };
        let target = root.join(input);
        if self.upgraded_from_version_1
            || self.graph.module != current.module
            || !target.starts_with(root)
            || target
                .components()
                .any(|c| c == std::path::Component::ParentDir)
        {
            return self;
        }
        let old = diagnostics(&self.graph.diagnostics);
        if old.is_empty() {
            return self;
        }
        let new = diagnostics(&current.diagnostics);
        let mut files: BTreeSet<_> = old.intersection(&new).map(|key| key.0).collect();
        if files.is_empty() || !has_collapsed_go_maps(root, &self.commit) {
            return self;
        }
        // Promoted fields are diagnosed at their declaration, which can live
        // in a different package from the schema that exposes them.
        for schema in &self.graph.schemas {
            if let Type::Object(fields) = &schema.body {
                if fields.iter().any(|f| erased_leaf(&f.schema)) {
                    files.insert(schema.provenance.file.as_str());
                }
            }
        }
        let Some(fields) = committed_go_sources(&target, &self.commit, &files)
            .filter(|sources| !sources.is_empty())
            .and_then(|sources| map_fields(&target, &self.graph.module, &sources))
        else {
            return self;
        };
        let schemas: BTreeMap<_, _> = current.schemas.iter().map(|s| (s.id.as_str(), s)).collect();
        for schema in &mut self.graph.schemas {
            let Some(now) = schemas.get(schema.id.as_str()) else {
                continue;
            };
            let file = schema.provenance.file.as_str();
            if file != now.provenance.file {
                continue;
            }
            let Some(bindings) = fields.get(file) else {
                continue;
            };
            let id = unsplit_id(&schema.id);
            let owner = id.rsplit_once('.').map_or(id, |(_, name)| name);
            for binding in bindings.get(owner).into_iter().flatten() {
                let key = (
                    binding.file.as_str(),
                    binding.owner.as_str(),
                    binding.field.as_str(),
                );
                if old.contains(&key) && new.contains(&key) {
                    restore(&mut schema.body, &now.body, binding);
                }
            }
        }
        self
    }
}

type Identity<'a> = (&'a str, &'a str, &'a str);

fn diagnostics(diagnostics: &[Diagnostic]) -> BTreeSet<Identity<'_>> {
    let mut unique = BTreeSet::new();
    let mut duplicates = BTreeSet::new();
    for d in diagnostics {
        let (Some(owner), Some(field)) = (d.schema.as_deref(), d.subject.as_deref()) else {
            continue;
        };
        if d.code == "schema.free_form_map"
            && Path::new(&d.file)
                .extension()
                .is_some_and(|ext| ext == "go")
        {
            let key = (d.file.as_str(), owner, field);
            if !unique.insert(key)
                || d.category != DiagnosticCategory::Schema
                || d.operation.is_some()
                || d.span.file != d.file
            {
                duplicates.insert(key);
            }
        }
    }
    unique.retain(|key| !duplicates.contains(key));
    unique
}

fn erased_leaf(mut ty: &Type) -> bool {
    while let Type::Array(inner) = ty {
        ty = inner;
    }
    matches!(ty, Type::Any {})
}

fn restore(base: &mut Type, current: &Type, binding: &MapField) {
    let (mut erased, mut precise) = if let Some(wire) = &binding.wire {
        let (Type::Object(before), Type::Object(after)) = (base, current) else {
            return;
        };
        let Some(old) = before.iter_mut().find(|f| f.json_name == *wire) else {
            return;
        };
        let Some(new) = after.iter().find(|f| f.json_name == *wire) else {
            return;
        };
        (&mut old.schema, &new.schema)
    } else {
        (base, current)
    };
    for _ in 0..binding.depth {
        let (Type::Array(a), Type::Array(b)) = (erased, precise) else {
            return;
        };
        (erased, precise) = (a, b);
    }
    if let (Type::Any {}, Type::Map { key, value }) = (&*erased, precise) {
        if **key == Type::string() && matches!(**value, Type::Any {}) {
            *erased = precise.clone();
        }
    }
}
