//! Prepare a one-time comparison base for Go maps erased before 0.24.
//!
//! A reviewer supplies the link between each projected field and its Go
//! declaration. A diagnostic alone cannot establish that link or the key type.
//! Read only the old artifact. Never consult the proposed API or run a pipeline.

use gnr8_engine::graph::{DiagnosticCategory, Type};
use gnr8_engine::graph_artifact::GraphArtifact;
use std::io::{self, Write};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let input = io::read_to_string(io::stdin().lock())?;
    let output = prepare(&input, &args)?;
    io::stdout().lock().write_all(output.as_bytes())?;
    Ok(())
}

fn prepare(input: &str, args: &[String]) -> Result<String> {
    let entries = args.chunks_exact(3);
    if args.is_empty() || !entries.remainder().is_empty() {
        return Err("expected triples of schema id, wire name and Go field name".into());
    }
    let mut base: GraphArtifact = serde_json::from_str(input)?;
    // Reject ambiguous identities, unknown fields and lossy round trips.
    if base.schema_version != 3 || base.to_json()? != input {
        return Err("expected an unmodified schema 3 graph emitted by gnr8".into());
    }

    let mut used = std::collections::BTreeSet::new();
    for entry in entries {
        let (id, wire, source) = (&entry[0], &entry[1], &entry[2]);
        let Some(schema) = base.graph.schemas.iter_mut().find(|s| s.id == *id) else {
            return Err(format!("unknown schema id {id:?}").into());
        };
        // A projected name can differ from its declaration. Only accept a
        // direct field with a unique record in the declaring schema's file.
        let original = id
            .strip_suffix("::input")
            .or_else(|| id.strip_suffix("::output"))
            .unwrap_or(id);
        let owner = original.rsplit_once('.').map_or(original, |(_, name)| name);
        let matches = base.graph.diagnostics.iter().filter(|d| {
            d.code == "schema.free_form_map"
                && d.category == DiagnosticCategory::Schema
                && d.file == schema.provenance.file
                && d.span.file == d.file
                && d.operation.is_none()
                && d.schema.as_deref() == Some(owner)
                && d.subject.as_ref() == Some(source)
        });
        if matches.count() != 1 || !used.insert((id, source)) {
            return Err(format!("expected one map diagnostic for {id:?} {source:?}").into());
        }
        let mut ty = match &mut schema.body {
            Type::Object(fields) => {
                let Some(field) = fields.iter_mut().find(|f| f.json_name == *wire) else {
                    return Err(format!("unknown field {wire:?} on {id:?}").into());
                };
                &mut field.schema
            }
            body if wire.is_empty() && owner == source => body,
            _ => return Err(format!("{id:?} has no fields").into()),
        };
        while let Type::Array(inner) = ty {
            ty = inner;
        }
        if !matches!(ty, Type::Any {}) {
            return Err(format!("expected an Any leaf at {id:?} {wire:?}").into());
        }
        *ty = Type::Map {
            key: Box::new(Type::string()),
            value: Box::new(Type::Any {}),
        };
    }
    Ok(base.to_json()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gnr8_engine::graph::{ApiGraph, Diagnostic, SourceSpan};

    #[test]
    fn only_a_reviewed_leaf_changes() -> Result<()> {
        let mut graph: ApiGraph = serde_json::from_value(serde_json::json!({
            "module": "example.org/books", "base_path": "/", "title": "Books",
            "operations": [], "security": [], "diagnostics": [],
            "schemas": [{
                "id": "dto.Book::input", "name": "BookInput", "provenance": {"file":"book.go"},
                "body": {"type":"object","of":[{
                    "json_name":"labels", "serializer_may_omit":true,
                    "deserializer_accepts_absent":false, "deserializer_accepts_null":true,
                    "serializer_may_emit_null":false, "validator_requires_presence":true,
                    "validator_rejects_null":false,
                    "schema":{"type":"array","of":{"type":"any","of":{}}}
                }]}
            }]
        }))?;
        let diagnostic = Diagnostic::new(
            "schema.free_form_map",
            DiagnosticCategory::Schema,
            "INFO",
            "",
            SourceSpan {
                file: "book.go".into(),
                start_line: 0,
                end_line: 0,
            },
        )
        .schema("Book")
        .subject("Labels");
        let args = ["dto.Book::input", "labels", "Labels"].map(String::from);
        let missing = GraphArtifact::json_for(&graph)?;
        assert!(prepare(&missing, &args).is_err());
        graph.diagnostics.push(diagnostic.clone());
        graph.diagnostics.push(Diagnostic {
            message: "second record".into(),
            ..diagnostic
        });
        assert!(prepare(&GraphArtifact::json_for(&graph)?, &args).is_err());
        graph.diagnostics.pop();
        let old = GraphArtifact::json_for(&graph)?;
        assert!(prepare(&old, &[args.clone(), args.clone()].concat()).is_err());
        assert!(prepare(&old, &args[..2]).is_err());
        let result = prepare(&old, &args)?;
        assert!(prepare(&result, &args).is_err());
        let Type::Object(fields) = &mut graph.schemas[0].body else {
            return Err("expected object".into());
        };
        fields[0].schema = Type::array(Type::Map {
            key: Box::new(Type::string()),
            value: Box::new(Type::Any {}),
        });
        assert_eq!(result, GraphArtifact::json_for(&graph)?);
        Ok(())
    }
}
