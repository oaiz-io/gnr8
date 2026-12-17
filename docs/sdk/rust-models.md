# Rust models

[Agent docs index](../agents/index.md)

`RustModels` writes Rust types with Serde serialization for the schemas you select, as one Rust
module tree. It emits models only: no HTTP client, no `Cargo.toml`, no docs, no contract test. The
crate that declares the module owns everything else: helpers, defaults, transport.

```rust
.target(
    RustModels::new()
        .to("crates/job/src/models")
        .model_root("internal/jobspec.Event")
        .model_root("internal/jobspec.JobOutput"),
)
```

`to` names the directory; its root file is `mod.rs`. Declare it in the crate that holds it:

```rust
// crates/job/src/lib.rs
pub mod models;
```

The generated code is ordinary Rust for the toolchain to check, like the rest of the crate; see
[Formatting and lints](#formatting-and-lints).

The generated code derives `serde`'s `Serialize` and `Deserialize`, so the crate that declares the
module depends on `serde` with its `derive` feature. A model with a free-form field also names
`serde_json::Value`, which needs `serde_json`:

```toml
[dependencies]
serde = { version = "1", features = ["derive"] }
serde_json = "1" # only when a selected model has a free-form field
```

`serde`'s traits are format-neutral: the models do not write or parse JSON themselves, so the crate
reading and writing them chooses the format crate (usually `serde_json`) and its version in its own
lockfile. Nothing else is required: no `chrono`, no `uuid`, no runtime crate of gnr8's. Rust's
standard library has no JSON, which is why these models, unlike the Go, Python and TypeScript SDKs,
take a dependency at all.

## Which models it emits

Choose one selection method for each target.

- `.all_models()` emits every schema in the target's view of the graph, including unused schemas.
- `.model_root(schema)` takes a schema id (`internal/jobspec.Event`) or a bare type name (`Event`),
  and may be called more than once. The target follows fields, arrays, maps, aliases and recursive
  references from each root. Shared dependencies appear once.

To emit the same set of schemas as a Python target using `.all_models()`, give the two targets
the same exclusions.

```rust
let admin = OperationSelector::PathPrefix("/admin/".into());
let pipeline = Pipeline::new()
    .source(OpenApi::new().input("catalog.yaml"))
    .target(
        PySdk::new()
            .module("catalog")
            .to("python/catalog")
            .all_models()
            .exclude(admin.clone()),
    )
    .target(
        RustModels::new()
            .to("consumer/src/models")
            .all_models()
            .exclude(admin),
    );
```

Each `.exclude(...)` must match at least one HTTP operation. The target drops those operations and
the schemas only they reach. Schemas needed by retained operations, registered inputs or outputs,
or other retained schemas stay. An exclusion affects only its own target. An explicit
`.model_root(...)` must resolve in the resulting graph.

With explicit roots, HTTP operations and `register_input_schema` / `register_output_schema`
determine field direction. Only the declared roots and their dependencies are emitted.
Combining roots with `.all_models()`, omitting both, or using a missing or ambiguous name
produces a configuration error. `gnr8 inspect graph --json` lists every schema's `id` and `name`.

A schema the graph reaches in both directions with different presence or null rules is projected
into `TypeInput` and `TypeOutput` models, exactly as in the other SDKs (see
[field presence](generation.md#field-presence-in-generated-models)). A root naming the source schema
selects both halves, and each parent refers to the half its own direction reads.

### Select a group from existing registrations

When your application already registers the input and result of each operation, use those same
values as roots in the selected group. Here `operations` is a slice of `(group, input, result)`
rows and `uses` is the existing `ApiOverrides` value with the directions registered once each.

```rust
let mut models = RustModels::new().to("consumer/src/models").split_files();
for &(group, input, result) in operations {
    if group == "catalog" {
        models = models.model_root(input).model_root(result);
    }
}
let pipeline = Pipeline::new()
    .source(OpenApi::new().input("catalog.yaml"))
    .transform(uses)
    .target(models);
```

The [synthetic pipeline](../../fixtures/rust-models/registry/pipeline.rs) also shows how to
register the directions when operations share inputs or results. Adding one row selects both
schemas and their dependencies. Removing it drops models no remaining row needs. An empty
selection is a configuration error.

## Layout

| Layout | Files |
|---|---|
| `SdkFileLayout::compact()` (default) | everything in `mod.rs` |
| `.split_files()` | `mod.rs` plus one `<type_snake>.rs` per model beside it |
| `.layout(SdkFileLayout::split().model_dir("types"))` | one file per model under `types/` |
| `.layout(SdkFileLayout::split().model_file_template("types/{schema_snake}.rs"))` | one file per model where the template puts it |

In a split layout `mod.rs` declares each file as a private module (with `#[path]` when the file is
not `<module>.rs` beside it) and re-exports its type, so callers always write `models::Event`. A
template must produce a `.rs` path. Operation settings of a layout do not apply.

In a split layout each module is declared beside its re-export:

```rust
mod event;
pub use self::event::Event;

mod job_output;
pub use self::job_output::JobOutput;
```

`mod.rs` also carries the target's two private deserializer helpers (only those some field uses)
and one inner attribute of lint allowances, described under
[Formatting and lints](#formatting-and-lints).

## Building a model

Every struct has a `new` that takes its required fields, in field order (the order of the wire
names), and starts every other field as `None`, which leaves its key out:

```rust
let mut output = JobOutput::new(artifacts, JobStatus::Done);
output.summary = Some(Some("ok".to_string()));

// or, naming the optional fields beside it:
let output = JobOutput {
    summary: Some(Some("ok".to_string())),
    ..JobOutput::new(artifacts, JobStatus::Done)
};
```

Build models this way rather than with a full struct literal. A struct literal has to name every
field, so it stops compiling the day the API adds an optional one; a call to `new` does not. A
field the API adds as required changes `new`'s arguments, and that is a compile error on purpose:
the caller has to supply it.

A required key whose value may be `null` is still an argument, typed `Option<T>`. A struct with no
required field also derives `Default`, and its `new()` takes nothing. The fields stay public, so
reading a model and setting an optional field need no accessor.

The arguments are positional. Two neighbouring arguments of the same type can be swapped without a
compile error, and the order follows the wire names, so renaming a field in the API can reorder
them.

## Field presence and nullability

Whether a key may be absent and whether its value may be `null` are read from the API graph,
from the direction each schema is reached from, with the same rules as every other target. The two
answers are independent, and each combination has one Rust spelling:

| The key | Rust field | Decoding an absent key | Decoding `null` | Encoding |
|---|---|---|---|---|
| required, not nullable | `T` | error: missing field | error (unless `T` is free-form JSON) | always written |
| required, nullable | `Option<T>` | error: missing field | `None` | `None` writes `null` |
| optional, not nullable | `Option<T>` | `None` | `None` | `None` leaves the key out |
| optional, nullable | `Option<Option<T>>` | `None` | `Some(None)` | `None` leaves the key out, `Some(None)` writes `null` |

An optional key that is not nullable is the plain Serde spelling,
`#[serde(default, skip_serializing_if = "Option::is_none")]`. It never writes `null`, and it reads
one as the absent key, which is also what the generated Go and Python models do with it. The other
two `Option` rows decode through a helper in `mod.rs`, because Serde's default for an `Option`
cannot tell an absent key from a `null`.

So for one optional, nullable `summary`:

| JSON | Rust |
|---|---|
| `{}` | `summary: None` |
| `{"summary": null}` | `summary: Some(None)` |
| `{"summary": "ok"}` | `summary: Some(Some("ok".to_string()))` |

and each Rust value encodes back to exactly the JSON beside it. A present value is written as itself,
so `false`, `0`, `""` and an empty array or map reach the wire. Keys the graph does not name are
ignored when decoding.

A schema nothing reaches from a request or a response reads the request rules, as in OpenAPI
generation. When a payload travels outside HTTP, register the side that reads it with
`ApiOverrides::register_input_schema` (the service reads it) or `register_output_schema` (the
service writes it).

## Names

The Rust names are spelled from the graph; the wire names never change. Serde already names a key
by its field and a value by its variant, so a rename is written only where that name is not the
wire name:

| Wire names of a struct | What the struct states |
|---|---|
| each is its field's identifier (`id`, `size_bytes`, `type` for `r#type`) | nothing |
| camel case (`dryRun`, `fileId`) | `#[serde(rename_all = "camelCase")]` once, on the struct |
| a name neither spells (`x-request-id`, a numbered `file_id_2`, `self` for `self_`) | `#[serde(rename = "<wire name>")]` on that field |

The struct takes `rename_all = "camelCase"` when that leaves fewer fields to rename one by one, and
a field the convention does not spell keeps its own `rename` beside it. An enum member is renamed
unless its wire value already is its variant's name.

| Graph | Rust | Rule |
|---|---|---|
| schema `JobOutput` | `JobOutput` | kept when it is already upper camel case |
| schema `job_output`, `Page[Item]` | `JobOutput`, `PageItem` | otherwise rebuilt from its words |
| field `dryRun`, `x-request-id` | `dry_run`, `x_request_id` | snake case |
| field `type`, `match` | `r#type`, `r#match` | a keyword becomes a raw identifier |
| field `self`, `crate`, `super` | `self_`, `crate_`, `super_` | keywords Rust has no raw form for |
| field `2fa`, `""` | `value_2fa`, `value` | an identifier starts with a letter |
| fields `fileId`, `file_id` | `file_id`, `file_id_2` | a repeat is numbered, in wire-name order |
| enum members `in-progress`, `queued` | `InProgress`, `Queued` | upper camel case |
| enum members `IN_PROGRESS`, `in-progress` | `InProgress`, `InProgress2` | a repeat is numbered, in member order |
| enum member `Self`, `1st` | `SelfValue`, `Value1st` | |

Two schemas whose Rust type names collide, and a schema whose Rust name would be `Box`, `Option`,
`Self`, `String` or `Vec` (types the generated code names), fail generation; rename one with
`RenameType`, which changes its one canonical name everywhere.

## Types

| Graph type | Rust |
|---|---|
| string | `String` |
| byte string | `Vec<u8>` |
| multipart file field, single or repeated | `MultipartFile` or `Vec<MultipartFile>` |
| boolean | `bool` |
| 8/16/32/64-bit integer | `i8`…`i64`, `u8`…`u64` as the graph states width and sign |
| 32/64-bit float | `f32`, `f64` |
| uuid, date-time, date, duration, decimal, email, uri | `String`, holding the wire text |
| array | `Vec<T>` |
| map with string keys | `BTreeMap<String, V>` |
| free-form value | `serde_json::Value` |
| named object | `pub struct` |
| named string enum | unit variants for declared strings and `Unknown(String)` for every other string |
| inline enum (a Python `Literal[...]` field) | `String`; an unlisted value decodes like any other |
| named alias of any of the above | `pub type` |
| a reference that would make a struct contain itself | `Box<T>` |

Go extraction records a `map[string]any` field as a free-form value, so the Rust field uses
`serde_json::Value` and accepts arrays and scalars as well as objects. If your application
requires an object, check `Value::is_object` when reading the field. A typed Go map such as
`map[string]string` generates `BTreeMap<String, String>`.

A struct derives `Debug, Clone, PartialEq, Serialize, Deserialize`, and `Default` when none of its
fields is required. An enum also derives `Eq, Hash, PartialOrd, Ord`, so it can key a
`BTreeMap`. A field's description from the graph becomes its rustdoc, through
`#[cfg_attr(not(doctest), doc = "…")]` so prose that looks like code never runs as a doctest.
Validation constraints and declared defaults are not enforced or applied: the models carry values,
and the service validates them.

### Enum values

An unrecognized string decodes to `Unknown(original)` and serializes back to the exact string.
Non-string JSON values are rejected. The generated enum owns the string and implements `Clone`
without `Copy`. A declared value such as `"unknown"` receives a numbered unit variant
(`Unknown2` when available), keeping `Unknown(String)` available for future values.

### Bytes and multipart files

A graph byte string, including a named alias, carries raw bytes. Serde JSON writes a `Vec<u8>` as
an array of numbers. The graph supplies no base64 or other text encoding. A wire contract that
requires encoded text should model that text as a string.

In a `multipart/form-data` request object, a binary field carries a filename as well as bytes.
This applies through aliases and to repeated parts. Presence and nullability wrap the resulting
type as usual. The module exports `MultipartFile` only when a selected model needs it.

```rust
let part = models::MultipartFile::new("cover.bin".into(), vec![0, 255])?;
assert_eq!(part.filename(), "cover.bin");
assert_eq!(part.content, [0, 255]);
```

Construction and deserialization reject empty filenames and filenames containing CR or LF.
The Serde representation is an object with `filename` and `content`. The consumer handles HTTP
transport, multipart framing and any application-specific byte encoding.

## Formatting and lints

The generated source is laid out as `rustfmt` lays it out with its default settings, in both the
2021 and the 2024 style edition, so `cargo fmt` formats the crate, generated modules included,
without changing a byte gnr8 wrote, and `gnr8 check` stays up to date. Three limits, and one remedy
for all of them: put `#[rustfmt::skip]` on the `pub mod models;` declaration, which covers the
whole tree.

- A crate that configures `rustfmt` away from its defaults (a `rustfmt.toml` with another
  `max_width`, for example) would have `cargo fmt` rewrite the generated files.
- gnr8 counts a line's width in characters, and `rustfmt` counts display columns. A field
  description or a wire name with double-width characters (CJK text, emoji) can therefore be
  broken at a different point than `rustfmt` would break it.
- The two style editions disagree in one place: an enum member whose wire value is exactly 75
  characters long, whose `rename` attribute then ends on column 100. gnr8 writes the 2021 layout.

The code passes `cargo clippy` with warnings denied. `mod.rs` carries one inner attribute that
allows, for the generated tree only, the lints whose answer the API decides rather than gnr8:

| Allowed | Why the generated code cannot answer it |
|---|---|
| `dead_code` | a crate need not use every model it selects |
| `missing_docs` | the graph has prose for some fields and not for others |
| `unreachable_pub` | the crate chooses whether `models` is public |
| `unused_imports` | a crate that declares `models` privately may use only some of the models the split layout's `mod.rs` re-exports |
| `clippy::style`, `clippy::complexity` | they judge names, prose and shape: a field the API calls `foo`, members sharing a prefix, a deeply nested map |
| `clippy::pedantic`, `clippy::nursery` | opt-in groups, for the same reason |

Clippy's `correctness`, `suspicious` and `perf` groups stay on for the generated tree. A `new` with
more than seven arguments carries its own `#[allow(clippy::too_many_arguments)]`: the API decides
how many fields are required.

## What the target refuses

A graph shape `RustModels` cannot represent faithfully is never approximated. Generation fails with
one error that names every such position by schema id and field:

```text
SDK generation failed: RustModels cannot represent 2 graph positions faithfully:
  - schema `internal/jobspec.BillingInvoice` field `totals_by_line`: a map keyed by signed 32-bit integer: a JSON object key is a string. Use string keys
  - schema `internal/jobspec.Choice`: a union: the graph states no discriminator. Use a named object or a free-form JSON value
See docs/sdk/rust-models.md for the shapes the target supports.
```

| Refused shape | Why | What to do |
|---|---|---|
| union (`oneOf`, a Python `A \| B`) | nothing in the graph says which variant a JSON value is | model the payload as one object, or as free-form JSON |
| inline object | a Rust struct needs a name | declare a named type |
| integer or float of another width | Rust has no such type | use a 8/16/32/64-bit integer or a 32/64-bit float |
| map keyed by anything but a string | a JSON object key is a string | key the map by string |
| an alias that refers to itself (`type Tree = Vec<Tree>`) | a Rust type alias cannot be recursive | declare the recursion through an object |
| colliding or reserved Rust type names | see [Names](#names) | `RenameType` |

Only the selected schemas are checked: a refused shape in a schema no root reaches never stops
generation.

The target renders the graph it is given. Two facts the Go extractor publishes today are worth
knowing before selecting a Go payload: a Go `int` or `uint` is published as a 32-bit integer, so it
becomes `i32`/`u32` (declare `int64` for values beyond that range), and a `[]byte` struct field is
published as an array of unsigned 32-bit integers, so it becomes `Vec<u32>` although
`encoding/json` writes it as base64 text. Inspect a payload's fields with
`gnr8 inspect graph --json` before selecting it.

## Lifecycle

The module tree is a generated artifact like every other: identical input writes identical bytes,
`gnr8 check` reports a file that drifted or went stale, and `gnr8 generate` deletes a model file
that leaves the selection. gnr8 removes only files it wrote, so hand-written modules beside the tree,
or files you keep inside it, survive.

Related: [SDK generation](generation.md), [Transforms](../pipeline/transforms.md), and
[Artifacts and CI](../operations/artifacts-and-ci.md).
