//! Render one typed Rust SDK call: the client construction and the method call, with literal
//! arguments for a sampled set of inputs.
//!
//! Docs code samples render from a consumer's code ([`Qualify::Consumer`]): `use` lines naming the
//! crate by its library name, and a client built on the reader's `transport` with credentials left
//! as variables. A model is built through its own constructor over the fields a sample sets, which
//! are its required ones, and a parameter struct through `new` and struct update syntax.
//!
//! The contract tests do not render through here: they decode every value from JSON, so their
//! statements lay out the way `rustfmt` lays them out ([`super::contract`]).

use serde_json::Value;

use crate::graph::{ApiGraph, Operation, Prim, Type};
use crate::rust_layout::rust_str;
use crate::rust_names::{escape_keyword, snake, type_ident, variant_idents};
use crate::rustmodels::Constructors;
use crate::sdk::emit_common::{CallInputs, CallSite, Qualify};
use crate::verify::{
    SampleAuth, SampleCredential, CONTRACT_TEST_BASIC_PASSWORD, CONTRACT_TEST_BASIC_USER,
    CONTRACT_TEST_BEARER, CONTRACT_TEST_CREDENTIAL,
};
use crate::CoreError;

use super::operations::{plan_one, Plan, Types};

/// The item iterator a paginated operation's client gains, as the emitter names it.
pub(crate) fn iterate_method(op: &Operation) -> String {
    escape_keyword(&format!("iter_{}", snake(&op.id)), "_")
}

/// The Rust type name of the schema called `name`, as the models spell it.
pub(crate) fn model_ident(name: &str) -> String {
    type_ident(name).unwrap_or_else(|| name.to_string())
}

/// The credential setters one client is built with, each a `.method(args)` call.
///
/// From a consumer's code they take the variables `api_key`, `token`, `username` and `password`;
/// otherwise they carry the contract constants.
pub(crate) fn client_credentials(auth: &[SampleAuth], consumer: bool) -> String {
    let value = |constant: &str, variable: &str| {
        if consumer {
            variable.to_string()
        } else {
            rust_str(constant)
        }
    };
    auth.iter()
        .map(|auth| match &auth.credential {
            SampleCredential::ApiKeyHeader { .. } | SampleCredential::ApiKeyQuery { .. } => {
                format!(
                    ".api_key_for({}, {})",
                    rust_str(&auth.scheme_id),
                    value(CONTRACT_TEST_CREDENTIAL, "api_key")
                )
            }
            SampleCredential::Bearer => {
                format!(".bearer_token({})", value(CONTRACT_TEST_BEARER, "token"))
            }
            SampleCredential::Basic => format!(
                ".basic_auth({}, {})",
                value(CONTRACT_TEST_BASIC_USER, "username"),
                value(CONTRACT_TEST_BASIC_PASSWORD, "password")
            ),
        })
        .collect()
}

/// The call sites of one graph's operations, with what every one of them consults derived once:
/// the SDK's type spellings and the models' constructors.
pub(crate) struct CallSites<'g> {
    graph: &'g ApiGraph,
    types: Types<'g>,
    constructors: Constructors<'g>,
}

impl<'g> CallSites<'g> {
    /// # Errors
    ///
    /// Returns the shared SDK helpers' error for a graph they reject.
    pub(crate) fn new(graph: &'g ApiGraph) -> Result<Self, CoreError> {
        Ok(Self {
            graph,
            types: Types::new(graph)?,
            constructors: Constructors::new(graph),
        })
    }

    /// The graph the calls are rendered over.
    pub(crate) const fn graph(&self) -> &'g ApiGraph {
        self.graph
    }

    /// Render the client construction and the call of `op` with `inputs`.
    ///
    /// `call` is the call expression, which returns the method's `Result`.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::SdkGen`] when the operation is one the SDK refuses, or a sampled value
    /// has no Rust literal of its type.
    pub(crate) fn render_call(
        &self,
        op: &Operation,
        inputs: &CallInputs<'_>,
        qualify: &Qualify<'_>,
    ) -> Result<CallSite, CoreError> {
        let plan = plan_one(self.graph, &self.types, op)?.ok_or_else(|| CoreError::SdkGen {
            message: format!("the Rust SDK emits no method for operation '{}'", op.id),
        })?;
        let consumer = matches!(qualify, Qualify::Consumer { .. });
        let mut names_a_model = false;
        let arguments = self.call_arguments(&plan, inputs, &mut names_a_model)?;
        let joined = arguments.join(", ");
        let call = format!("client.{}({joined})", plan.method);
        let mut imports = Vec::new();
        if let Qualify::Consumer { identity } = qualify {
            let krate = identity.import();
            let mut names = vec!["Client".to_string()];
            if let Some((name, _)) = &plan.params {
                names.push(name.clone());
            }
            if let Some(name) = plan.body.as_ref().and_then(|body| body.enum_name()) {
                names.push(name.to_string());
            }
            names.sort();
            if names_a_model {
                imports.push(format!("use {krate}::models;"));
            }
            for name in names {
                imports.push(format!("use {krate}::{name};"));
            }
        }
        let credentials = client_credentials(inputs.auth, consumer);
        let construct = if consumer {
            format!("let client = Client::builder(base_url, transport){credentials}.build();")
        } else {
            format!(
                "let client = Client::builder(BASE_URL, recorder.clone()){credentials}.build();"
            )
        };
        Ok(CallSite {
            imports,
            construct,
            call,
            arguments: joined,
        })
    }

    /// The call's arguments, setting `names_a_model` when one of them spells a model.
    fn call_arguments(
        &self,
        plan: &Plan<'_>,
        inputs: &CallInputs<'_>,
        names_a_model: &mut bool,
    ) -> Result<Vec<String>, CoreError> {
        let op = plan.op;
        let sample = |name: &str, path: bool| {
            inputs
                .params
                .iter()
                .find(|param| param.name == name && (param.location == "path") == path)
        };
        let mut arguments = Vec::new();
        for (_, param, _, borrowed) in &plan.path_args {
            let value = sample(&param.name, true).ok_or_else(|| CoreError::SdkGen {
                message: format!(
                    "sampled call of '{}' has no value for path parameter '{}'",
                    op.id, param.name
                ),
            })?;
            arguments.push(match (&value.value, borrowed) {
                (Value::String(text), true) => rust_str(text),
                _ => self.literal(&param.schema, &value.value, names_a_model)?,
            });
        }
        if let Some(body) = &plan.body {
            match inputs.body {
                Some(sampled) => {
                    let value = self.literal(
                        &Type::Named(sampled.schema_id.clone()),
                        &sampled.value,
                        names_a_model,
                    )?;
                    let value = match body.variant_of(sampled.selection) {
                        Some((name, variant)) => format!("{name}::{variant}({value})"),
                        None => value,
                    };
                    arguments.push(if body.required {
                        format!("&{value}")
                    } else {
                        format!("Some(&{value})")
                    });
                }
                None if body.required => {
                    return Err(CoreError::SdkGen {
                        message: format!("sampled call of '{}' has no body", op.id),
                    })
                }
                None => arguments.push("None".to_string()),
            }
        }
        if let Some((name, fields)) = &plan.params {
            let mut required = Vec::new();
            let mut set = Vec::new();
            for field in fields {
                let Some(value) = sample(&field.param.name, false) else {
                    if field.param.required {
                        return Err(CoreError::SdkGen {
                            message: format!(
                                "sampled call of '{}' has no value for required parameter '{}'",
                                op.id, field.param.name
                            ),
                        });
                    }
                    continue;
                };
                let value = self.literal(&field.param.schema, &value.value, names_a_model)?;
                if field.param.required {
                    required.push(value);
                } else {
                    set.push(format!("{}: Some({value})", field.ident));
                }
            }
            let new = format!("{name}::new({})", required.join(", "));
            arguments.push(if set.is_empty() {
                format!("&{new}")
            } else {
                format!("&{name} {{ {}, ..{new} }}", set.join(", "))
            });
        }
        Ok(arguments)
    }

    /// One sampled value as a Rust expression of the owned type the SDK spells `ty` with,
    /// setting `names_a_model` when the expression spells a model.
    fn literal(
        &self,
        ty: &Type,
        value: &Value,
        names_a_model: &mut bool,
    ) -> Result<String, CoreError> {
        let unrenderable = || CoreError::SdkGen {
            message: format!("cannot render a Rust literal for {ty:?} from {value}"),
        };
        Ok(match ty {
            Type::Primitive(Prim::String) | Type::WellKnown(_) | Type::Enum(_) => {
                format!(
                    "{}.to_string()",
                    rust_str(value.as_str().ok_or_else(unrenderable)?)
                )
            }
            Type::Primitive(Prim::Bool) => value.as_bool().ok_or_else(unrenderable)?.to_string(),
            Type::Primitive(Prim::Int { .. }) => match value {
                Value::Number(number) if !number.is_f64() => number.to_string(),
                _ => return Err(unrenderable()),
            },
            Type::Primitive(Prim::Float { .. }) => {
                format!("{:?}", value.as_f64().ok_or_else(unrenderable)?)
            }
            Type::Primitive(Prim::Bytes) | Type::Object(_) | Type::Union(_) => {
                return Err(unrenderable())
            }
            Type::Array(items) => {
                let items = value
                    .as_array()
                    .ok_or_else(unrenderable)?
                    .iter()
                    .map(|item| self.literal(items, item, names_a_model))
                    .collect::<Result<Vec<_>, _>>()?;
                format!("vec![{}]", items.join(", "))
            }
            Type::Map { value: item, .. } => {
                let entries = value
                    .as_object()
                    .ok_or_else(unrenderable)?
                    .iter()
                    .map(|(key, entry)| {
                        Ok(format!(
                            "({}.to_string(), {})",
                            rust_str(key),
                            self.literal(item, entry, names_a_model)?
                        ))
                    })
                    .collect::<Result<Vec<_>, CoreError>>()?;
                format!(
                    "::std::collections::BTreeMap::from([{}])",
                    entries.join(", ")
                )
            }
            Type::Any {} => format!("::serde_json::json!({value})"),
            Type::Named(id) => {
                let schema = self.constructors.schema(id).ok_or_else(unrenderable)?;
                let ident = model_ident(&schema.name);
                match &schema.body {
                    Type::Enum(members) => {
                        let text = value.as_str().ok_or_else(unrenderable)?;
                        let index = members
                            .iter()
                            .position(|member| member == text)
                            .ok_or_else(unrenderable)?;
                        let variant = variant_idents(members)
                            .into_iter()
                            .nth(index)
                            .ok_or_else(unrenderable)?;
                        *names_a_model = true;
                        format!("models::{ident}::{variant}")
                    }
                    Type::Object(_) => {
                        let fields = self.constructors.fields(id).ok_or_else(unrenderable)?;
                        let object = value.as_object().ok_or_else(unrenderable)?;
                        let mut args = Vec::new();
                        for field in fields {
                            let entry = object.get(field.json_name).unwrap_or(&Value::Null);
                            let mut arg = if entry.is_null() && field.nullable {
                                "None".to_string()
                            } else {
                                self.literal(field.schema, entry, names_a_model)?
                            };
                            if field.boxed && arg != "None" {
                                arg = format!("Box::new({arg})");
                            }
                            if field.nullable && !entry.is_null() {
                                arg = format!("Some({arg})");
                            }
                            args.push(arg);
                        }
                        *names_a_model = true;
                        format!("models::{ident}::new({})", args.join(", "))
                    }
                    body => self.literal(body, value, names_a_model)?,
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use serde_json::json;

    use super::CallSites;
    use crate::docs::identity::ConsumerIdentity;
    use crate::graph::{ApiGraph, Prim, Type};
    use crate::sdk::emit_common::{CallInputs, Qualify};
    use crate::verify::{ContractTestLanguage, SampleBody, SampleParam};

    fn graph() -> ApiGraph {
        let provenance = json!({ "file": "main.go" });
        let item = json!({ "ref_id": "Item", "provenance": provenance });
        serde_json::from_value(json!({
            "module": "shop",
            "operations": [
                {
                    "id": "search", "method": "GET", "path": "/search", "handler": "search",
                    "params": [{
                        "name": "q", "location": "query", "required": true,
                        "schema": { "type": "primitive", "of": { "prim": "string" } },
                        "provenance": provenance
                    }],
                    "responses": [{ "status": 204 }],
                    "provenance": provenance
                },
                {
                    "id": "createItem", "method": "POST", "path": "/items", "handler": "createItem",
                    "params": [],
                    "request_body": item,
                    "request_body_content_type": "application/json",
                    "responses": [{ "status": 204 }],
                    "provenance": provenance
                }
            ],
            "schemas": [{
                "id": "Item", "name": "Item",
                "body": { "type": "object", "of": [{
                    "json_name": "name", "serializer_may_omit": false,
                    "deserializer_accepts_absent": false, "deserializer_accepts_null": false,
                    "serializer_may_emit_null": false, "validator_requires_presence": true,
                    "validator_rejects_null": true,
                    "schema": { "type": "primitive", "of": { "prim": "string" } }
                }] },
                "provenance": provenance
            }],
            "diagnostics": [],
            "base_path": "",
            "title": "Shop",
            "security": []
        }))
        .expect("a graph")
    }

    #[test]
    fn the_models_import_follows_the_values_not_the_text() {
        let graph = graph();
        let sites = CallSites::new(&graph).unwrap();
        let identity = ConsumerIdentity {
            import: "shop".to_string(),
            qualifier: "shop".to_string(),
            install: "shop".to_string(),
            language: ContractTestLanguage::Rust,
        };
        let qualify = Qualify::Consumer {
            identity: &identity,
        };
        let operation = |id: &str| graph.operations.iter().find(|op| op.id == id).unwrap();

        // A string that spells a model path names no model.
        let params = [SampleParam {
            name: "q".to_string(),
            location: "query".to_string(),
            schema: Type::Primitive(Prim::String),
            required: true,
            value: json!("models::Item"),
            wire: "models::Item".to_string(),
            unmet: Vec::new(),
        }];
        let inputs = CallInputs {
            params: &params,
            body: None,
            auth: &[],
        };
        let site = sites
            .render_call(operation("search"), &inputs, &qualify)
            .unwrap();
        assert!(site.call.contains("models::Item"), "{}", site.call);
        assert_eq!(
            site.imports,
            ["use shop::Client;", "use shop::SearchParams;"]
        );

        // A model built through its constructor does.
        let body = SampleBody {
            content_type: "application/json".to_string(),
            schema_id: "Item".to_string(),
            model: "Item".to_string(),
            value: json!({ "name": "lamp" }),
            selection: 0,
            representations: 1,
            unmet: Vec::new(),
            example: None,
        };
        let inputs = CallInputs {
            params: &[],
            body: Some(&body),
            auth: &[],
        };
        let site = sites
            .render_call(operation("createItem"), &inputs, &qualify)
            .unwrap();
        assert_eq!(site.imports, ["use shop::models;", "use shop::Client;"]);
    }
}
