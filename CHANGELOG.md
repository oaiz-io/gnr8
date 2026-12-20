# Changelog

Notable changes to `gnr8`. Entries under **Unreleased** land in the next release; the
[release runbook](docs/RELEASE.md) chooses `patch` or `minor` based on whether this section
contains a **Breaking** heading.

Cargo treats `0.x.y → 0.x.(y+1)` as a compatible upgrade, so any release with breaking changes
must move the minor version.

## Unreleased

## 0.26.1 — 2026-12-21

### Added

- `gnr8 changes` supports `--markdown-output <path>`, `--json-output <path>`, and `--graph-only`
  (backed by `gnr8_engine::pipeline::run_graph_only` and `gnr8_engine::worker::run_graph_pipeline`)
  so callers and CI can emit both report formats from one pipeline run or skip target emission and
  post-processors when comparing projected graphs.
- Composite GitHub Action inputs `skip-check` and `go-cache-dependency-path` allow skipping
  redundant `gnr8 check` steps and scoping Go module caching.
- `Artifacts::get` looks up one artifact by exact project-relative path in `O(log n)` time.
- `gnr8::protocol::Patched::unchanged` and `gnr8::protocol::write_frame_with_bodies` support
  zero-copy frame serialization for unchanged spans and borrowed artifact bodies under protocol
  version 11.

### Changed

- **Narrowed Go source-cache hashing and TOCTOU-bracketed local replacement validation.** `GoGin`
  source caching now hashes only the `go/build`-visible header of valid `*_test.go` files via a
  single Go-grammar header classifier (decoding standard Go string escapes in `import` clauses
  without inspecting comments, and failing closed to full-file hashing on malformed headers, Go
  keywords, invalid/empty import paths, or `"embed"`/`"C"` imports), records the host-private
  resolved module closure via
  `goextract --include-loaded-modules --goroot <dir> --gomodcache <dir>` (keeping the public
  `gnr8::facts::GoFacts` struct surface unchanged) so edits to unimported external `replace`
  directories remain cache hits while used, overlapping, or stdlib-shadowing replacements
  invalidate accurately, tracks directory structure with component-boundary-preserving encoding
  (including empty directories that can shadow overlapping replacements without colliding literal
  Unix backslash directory names), `vendor/` presence, and explicit relative pattern directory
  presence (anchored to the exact snapshot hashed into the key), isolates `goextract` against
  concurrent `GOENV` edits via a private `0o600` temporary `GOENV` pin and post-extraction
  environment revalidation, bypasses caching cleanly when inputs cannot be bounded (cgo/SWIG in
  any non-`GOROOT` package across the loaded dependency closure — including `GOMODCACHE`
  dependencies — as well as production `import "C"` or `.swig`/`.swigcxx` in the main module or a
  used replacement, without falsely triggering on standalone `.c`/`.h` files, comments, or
  non-cgo template `.go` fixtures; `source.load.*` failures or empty closures; symlinked `vendor`
  trees; active `GOWORK`; external `GOFLAGS` such as `-overlay`/`-modfile`/`-toolexec`/`-C`;
  active `GOPACKAGESDRIVER`; suppressed or mismatched `GOMOD` selection (such as `TMPDIR` equal to
  the module root or `GO111MODULE=off`); non-default cgo/C-compiler commands, wrappers or
  unverifiable compiler provenance on `PATH` (including non-Unix platforms when `CGO_ENABLED != 0`),
  and flags/env settings such as
  `CC`/`CXX`/`AR`/`GCCGO`/`CGO_CFLAGS`/`CGO_CPPFLAGS`/`PKG_CONFIG`/`CPATH`/`GCC_COMPARE_DEBUG`/`CCC_OVERRIDE_OPTIONS`/`CLANG_CONFIG_PATH`
  evaluated atomically against a pinned `GOENV` snapshot when `CGO_ENABLED != 0` (skipping costly
  cgo flag evaluation when `CGO_ENABLED=0`);
  skipped-directory imports; and unbounded/unnormalized patterns),
  brackets pre/post extraction digests before writing to cache or `Store`, verifies every loaded
  non-`GOROOT` / non-`GOMODCACHE` package directory against walked directories, hashes dangling
  symlinks outside `vendor` and handles unwalked directory symlinks (such as `node_modules` / pnpm
  trees) without descending while preserving cross-checkout `Store` sharing for portable graphs
  and relative symlinks (binding non-portable absolute provenance and `//line`-adjusted position
  graphs in project-local `.gnr8/cache` to their canonical checkout root, `GOROOT`, and
  `GOMODCACHE` and keeping them out of `Store`), normalizes Windows drive/verbatim/UNC roots in
  `ApiGraph` provenance relativization without misclassifying POSIX backslash paths, and uses
  bounded no-follow atomic I/O for local cache entries.
- **Persisted integrity-checked `goextract` helper binaries and normalized `GOFLAGS` cache identity.**
  `goextract` helper binaries are persisted under `helpers/goextract/` in `GNR8_CACHE_STORE` under
  content-addressed filenames (`goextract-<hash>`), serialized with a per-key build lock and
  verified against a sidecar `goextract.meta.json` length, BLAKE3 digest, and owner-only
  permissions via no-follow opens, falling back to a private per-user `$TMPDIR/gnr8-goextract-<uid>`
  directory when sharing is off, the store is unavailable, or direct execution from the store is
  denied (staging the exact verified bytes locally). Go toolchain probing uses `go env -json` (with
  credential-redacted error summaries), tracks `GOEXPERIMENT`, `GOFIPS140`, `GO111MODULE`, and Go
  architecture feature build-tag settings (`GOAMD64`, `GOARM64`, etc.), strips only validated
  `-p=N`/`--p=N` parallelism flags from target cache identity, compiles `goextract` as an isolated
  pure-Go host binary (`CGO_ENABLED=0`, `GO111MODULE=on`, `GOFIPS140=off`, `GOOS=GOHOSTOS`,
  `GOARCH=GOHOSTARCH`, `-mod=readonly`, `-pgo=off`, `-buildvcs=false`, `-trimpath`, `GOWORK=off`,
  `GOENV=off`, empty `GOFLAGS`/`GOEXPERIMENT`/`GO_EXTLINK_ENABLED`/compiler-debug vars) while
  forwarding download/VCS/cache settings (`GOPROXY`, `GOVCS`, `GOMODCACHE`, etc.), and invokes
  `goextract` with `--compact`.
- **Single-pass Action change reporting and CI/test cache reuse.** `scripts/run-action-changes.sh`
  renders JSON and Markdown in one `gnr8 changes --json --markdown-output` invocation when supported
  by the installed CLI; CI workflows add explicit `go.sum` cache-dependency paths and release
  dry-run Rust caching; CLI e2e test binaries share fresh per-process `CARGO_TARGET_TMPDIR` stores;
  and `make gates` removes duplicate integration-test invocations already covered by
  `cargo test -p gnr8-engine`.
- **Warm host/worker IPC and `Artifacts` allocation reductions.** `WorkerSession` buffers worker
  stdio pipes, streams fresh artifact bodies without cloning text, tracks read-only built-in
  transform spans on terminal one-shot sessions, and preserves reusable session state across
  pre-write frame rejections; `Artifacts::rewrite` borrows existing text in place and
  `Artifacts::from_files` skips sorting already-sorted inputs.
- **Lazy post-emission planning and `-vv` phase timings.** `gnr8 generate`, `gnr8 check`,
  `gnr8 changes`, and `gnr8 watch` skip verification-suite planning (`RunOptions::none()`) and only
  compute unreached-model summaries when outputs change. Passing `-vv` reports per-phase timings
  (worker, extract, transforms, projection, emit/memo/`gofmt`, posts, verify planning, shutdown, and
  write planning).
- **Integrity-checked shared emission and `gofmt` memos.** Built-in emission memos (`GN8EMT02`) and
  `gofmt` memos (`GN8FMT02`) carry BLAKE3 integrity digests over their payloads; built-in emissions
  are also shared through the machine-global `Store` (`emission/`) under bounded entry size and
  retention limits using no-follow, non-blocking directory-relative I/O.
- **Under-lock no-op fast path.** Identical regenerations whose canonical manifest and on-disk
  outputs already match skip durable generation-lease creation and manifest rewriting while
  preserving full recovery and repair checks.

## 0.26.0 — 2026-12-17

### Breaking

- **Generated Rust string enums preserve unrecognized values** in `Unknown(String)`. Handle
  the new variant in exhaustive matches and borrow or clone values previously copied.
  Declared variants that would be named `Unknown` receive a numeric suffix.
- **The host/worker protocol is now version 11.** Upgrade the CLI and the `.gnr8/` dependency
  together so both understand Rust target exclusions.

### Added

- `RustModels::all_models()` accepts the same `.exclude(OperationSelector)` filters as
  `PySdk`. Shared dependencies and registered input and result schemas stay in the output.
- Rust models now represent bytes as `Vec<u8>` and multipart file parts as `MultipartFile`,
  including repeated and aliased parts. Serde JSON writes bytes as arrays of numbers.
  The consumer handles HTTP transport and multipart encoding.

## 0.25.0 — 2026-12-14

### Breaking

- **Go extraction again records `map[K]any` fields as `Any`.** This restores the graph emitted
  through 0.23 for maps whose values are Go interfaces. The `schema.free_form_map` diagnostic
  remains. Comparing against a 0.24 graph can report `type.changed` for these fields. The graph
  can no longer distinguish a change between such a field and a plain Go `any`.
- **Rust models generated from these fields use `serde_json::Value`.** Code that constructed a
  `BTreeMap<String, serde_json::Value>` for a `map[string]any` field now supplies a JSON value.
  Decoding accepts scalars and arrays too. Consumers that require an object must validate it.
  Typed maps such as `map[string]string` still generate `BTreeMap`.

The OpenAPI target continues to emit `additionalProperties: true` for maps of free-form values.

## 0.24.0 — 2026-12-03

### Breaking

- **Go extraction keeps a `map[K]any` field a map.** A struct field typed `map[string]any` (or any
  map of interface values) is now `Map { key, value: Any }` in the graph, where it used to be the
  free-form `Any` that a Go `any` or `json.RawMessage` field also is. `encoding/json` writes such a
  map as an object or `null`, never as a scalar or an array, and the graph now says so. The
  generated Go, Python and TypeScript SDKs and the OpenAPI document publish such a field exactly as
  before; a custom stage that matched `Type::Any` to find these fields must match the map instead,
  and `gnr8 changes` against a graph extracted before this release reports `type.changed` once for
  each of them. A map keyed by anything but a string (`map[int]any`) is now refused by the OpenAPI
  target like every other such map, where before it was published as a free-form object.
- **OpenAPI publishes a map of free-form values as `additionalProperties: true`.** It used to nest a
  free-form object schema under `additionalProperties`, which said every value was an object. This
  changes the document for a Python `dict[str, Any]`, a TypeScript `Record<string, unknown>`, a
  non-literal `gin.H` response, an imported open object, and a custom stage's `Map { value: Any }`;
  the OpenAPI source already imports `additionalProperties: true` as this map.
- **`BuiltinTarget` gains `RustModels`.** Rust code that matches `BuiltinTarget` exhaustively needs
  an arm. The host/worker protocol is now version 10, so a worker and CLI cannot silently disagree
  about the stage-plan shape.

### Added

- `RustModels` target: Rust types with Serde serialization for the schemas its `.model_root(...)`s
  reach, or every schema with `.all_models()`, written as one module tree whose root is `mod.rs`
  (compact, or one file per model with `.split_files()` / a split `SdkFileLayout`). Field presence
  and nullability follow the graph's direction rules: a required key is `T`, a required nullable key
  `Option<T>`, an optional key `Option<T>` that reads a `null` as absent and never writes one, and
  an optional nullable key `Option<Option<T>>` that keeps absent, `null` and a value apart. Every
  struct has a `new` over its required fields that starts the rest as `None`, so a field the API
  adds as optional leaves its callers compiling, and a struct with no required field derives
  `Default`. Wire names are kept exactly while Rust names are escaped and numbered where they
  collide; a rename is written only where Serde's own name for the field or variant is not the wire
  name, and a struct with camel-case wire names states `rename_all = "camelCase"` once. The source
  is laid out as `rustfmt` lays it out by default and passes `cargo clippy` with warnings denied,
  so a consuming crate formats and lints it like its own code, whether it declares the tree with
  `pub mod` or a private `mod`. An inline enum is a `String`, and a value outside its members
  decodes like any other. A union, a byte string, an inline object, an integer or float of a width
  Rust lacks, a map keyed by anything but a string, a self-referential alias, and a colliding or
  reserved Rust type name fail generation with one error naming every schema and field. See
  `docs/sdk/rust-models.md`.

## 0.23.0 — 2026-11-12

### Breaking

- `GoSdk`, `PySdk` and `TsSdk` have a new public `registered_schema_roots` field, so a struct
  literal of one of them must set it. Build them with `new()` and the builder methods instead.

### Added

- `GoSdk`, `PySdk` and `TsSdk` accept `.without_registered_schema_roots()`. The schemas
  `register_input_schema` and `register_output_schema` register stop being model roots of that
  target: it emits the models its operations and `.model_root(...)` schemas reach, and a registered
  schema only when one of those reaches it. Other targets keep the registered schemas, and a target
  without the call emits what it did in 0.22.0. Calling it beside `.all_models()` is a
  configuration error.

## 0.22.0 — 2026-11-12

### Breaking

- `GoSdk`, `PySdk` and `TsSdk` emit only the models their own operations reach: the request and
  response bodies, parameters, headers and error bodies of the operations the target keeps after
  `.exclude(...)`, the schemas `register_input_schema` and `register_output_schema` register, and
  every model those reference. A project whose SDK carried models no operation reaches, such as
  webhook payloads or types only shared with another service, loses them on its next
  `gnr8 generate`, which removes them and names them on stderr. Keep one, with every model it
  reaches, with `.model_root("Schema")`; keep every model with `.all_models()`, which restores the
  previous output byte for byte. OpenAPI targets, the API graph and `gnr8 changes` are unchanged.
- `GoSdk`, `PySdk` and `TsSdk` have new public `model_roots` and `all_models` fields, so a struct
  literal of one of them must set them. Build them with `new()` and the builder methods instead.

### Added

- `GoSdk`, `PySdk` and `TsSdk` accept `.model_root(schema)` and `.all_models()`. A root names a
  schema by id or bare type name; one that names no schema or several is a configuration error, and
  so is a root beside `.all_models()`.

### Fixed

- A union schema that no operation reaches no longer makes `GoSdk` generation fail, because the
  model is not emitted. With `.all_models()` it fails as before.

## 0.21.0 — 2026-10-22

### Breaking

- `OpenApi31`, `OpenApi31Json`, `GoSdk`, `PySdk` and `TsSdk` have a new public
  `excluded_operations` field, so a struct literal of one of them must set it. Build them with
  `new()` and the builder methods instead.

### Added

- `OpenApi31`, `OpenApi31Json`, `GoSdk`, `PySdk` and `TsSdk` accept `.exclude(OperationSelector)`.
  The target leaves the matched operations out of its own output, with their per-operation policies
  and every schema only they reach; sibling targets still emit them. A published reference and a
  first-party client can come from one pipeline. A selector that matches no operation is a
  configuration error, and `StaticDocs` refuses a sibling SDK that excludes operations.

## 0.20.0 — 2026-10-19

### Breaking

- Committed graph artifacts use schema version 3: provenance keeps the source file, and the graph
  retains its existing symbol identities. Source line spans and diagnostic line numbers are
  omitted. `gnr8 changes` upgrades schema-v1 and schema-v2 base artifacts before comparison and
  reports source locations from the current run. Live diagnostics retain lines.
- Generated SDK READMEs no longer include aggregate operation and schema counters. Published
  diagnostics show file paths only and sort by file, code, message and symbol, with identical
  rendered diagnostics deduplicated. OpenAPI YAML enums and required fields use one block-sequence
  item per line, preserving value order. These outputs no longer change when source lines move.

### Fixed

- OpenAPI YAML quotes strings a YAML reader would otherwise resolve to a number or a merge: radix
  integers (`0x1F`, `0o17`, `0b101`), underscore-grouped digits (`1_000`) and `<<`, whether they
  appear as enum members, required fields or schema keys.

## 0.19.0 — 2026-10-12

### Breaking

- **Go extraction no longer publishes a request null that a custom decoder decides.**
  `encoding/json`'s rules say whether a field accepts an explicit `null` only for the null it
  decodes itself. gnr8 used them for every field, so a field whose `UnmarshalJSON` refuses null was
  published as nullable, and the SDKs offered a null the server rejects. A field is now published as
  not accepting null, and raises the new `WARN` diagnostic `schema.nullability.unresolved`, when its
  null goes to code gnr8 does not read:
  - every field of a type that implements `json.Unmarshaler`, its own method or one promoted from an
    embedded struct;
  - every field of a type decoded inside such a type's value, at any depth, whatever else decodes
    it;
  - a value field whose own type implements `json.Unmarshaler` (a pointer field is not: `encoding/json`
    sets it to nil without calling the pointee's method, and neither is `time.Time`);
  - a `binding:"required"` / `validate:"required"` `json.RawMessage`, which keeps a literal null as the
    bytes `null` that `required` passes. A required map was already not nullable, since `required`
    refuses its nil.

  The diagnostic names the type and the JSON field and is raised only where `encoding/json`'s rules
  would have published the null; its `schema` is the schema id and its `subject` the JSON name. It
  counts only while its schema publishes an input answer: a `DiagnosticPolicy` asks of the graph it
  runs on, and the run reports it only if the finished graph still does, so it is dropped when only
  responses reach the schema or a transform removes it. It stays through every transform, so a later
  `register_input_schema` or request body brings it back into scope, and it follows a `RenameType`
  to the new name. State the answer in `.gnr8` with
  `ApiOverrides::force_nullable(schema, field, SchemaUse::Input)` or `force_non_nullable` with the same
  arguments: on such a field either one is accepted, neither is redundant, and the diagnostic is
  retired. A `DiagnosticPolicy` that denies the code fails the pipeline on every null left unstated.
  There is no struct tag for this fact. A field that is no longer nullable keeps 0.18.1's rule: a
  Python `None` in an optional field is the absent key, so the SDK never sends the null.
  `openapi.yaml` drops `null` from each such property, and every generated model changes for it as
  for any field that stops accepting null: TypeScript drops `| null`, a required Python field drops
  `Optional[…]` and an optional one defaults to `None` instead of `UNSET`. Regenerate, then declare
  each field the diagnostic names.

## 0.18.3 — 2026-10-12

### Fixed

- Generated CLI body help preserves field-level enum restrictions and request nullability, quotes
  ambiguous enum labels, and distinguishes container element unions from nullable containers.
  Body help no longer recalculates whole-graph directions for every command.
- OpenAPI output intersects inline enums with field constraints, retains empty enum sets, and
  includes null in nullable enums. In 3.1 `enum` constrains every value, so a nullable property's
  member list without `null` rejected the null it admits. Consumers that read `enum` members as
  strings must now skip `null`. A constraint narrows an inline enum without discarding the
  member order `SetEnumOrder` gave it.
- Fixed the generated CLI documentation's Body example closing fence.
- Go extraction reports a field-scope `oneof` rule on a slice or map field as
  `schema.metadata.unresolved` instead of publishing an `enum` on the collection itself, which no
  non-null value satisfied (the validator panics on that rule). A `oneof` past `dive` and the element
  type's own values are unaffected.
- OpenAPI import reads a `{type: 'null'}` arm of `oneOf`/`anyOf` as nullability. The 3.1
  nullable-`$ref` form gnr8 emits now imports as the referenced type, nullable, instead of a union
  with an untyped member that the Go SDK rejected. A `$ref` to a component written that way is
  nullable too.
- OpenAPI YAML quotes `,`, `[`, `]`, `{` and `}` anywhere in a flow-sequence item (enum members,
  tags, `required`, scopes), so a member such as `a, b` no longer splits in two.

## 0.18.2 — 2026-10-11

### Added

- **Retired flags.** A `CliRenameError` may end in one long flag the command no longer takes:
  `CliRenameError::new(["books", "get", "--book-id"], "books get <id>")`. `books get --book-id 1`
  prints `books get --book-id is now bookstore books get <id>`, exits 2 and sends no request, in
  the Go and Python CLIs. Generation refuses a retired flag that the command binds, one after a
  topic or with no command, one after a path that extends a generated command, `--help`, `-h` and
  `--version`, and (Python) one that begins a bound flag, because argparse reads `--deb` as
  `--debug`.
- **`checkRetired` for hand-owned Go commands.** Generated `package cli` always declares
  `checkRetired(path, args []string) int`. A hand-owned dispatcher calls it before it reports an
  unknown command, so the declared table also covers retired paths under hand-owned commands.
  Only a retired invocation beyond `path` matches. `parseFlags` calls it with the flag tokens when
  a parse fails, and reads the command path from the `flag.FlagSet` name, so it resolves only
  retired flags of that path. Generation now accepts retired invocations under root and topic
  owned commands.

### Changed

- **Retired invocations resolve on the error path.** The generated CLIs no longer match retired
  paths before dispatch. The Go CLI looks up the table only for an unknown command under the root,
  a topic or a sub-noun, an unexpected argument after a generated command that takes none, and a
  failed flag parse; the Python CLI only when argparse rejects the arguments. A retired invocation
  therefore never shadows a live command. When several match, the longest command path wins, then
  a retired flag over the path it follows, then the retired flag typed first. Order no longer
  matters, so generation accepts a retired path under a shorter one and refuses only a
  duplicate. A retired path that extends a generated command without arguments now yields to that
  command's `--help`. The message, exit code and output channel do not change. Generated Go names
  each command's `flag.FlagSet` after its full invocation (`books get`), and `checkRetired`
  replaces the undocumented `checkRename`.

## 0.18.1 — 2026-10-11

### Breaking

- **`BuiltinTarget` gains `StaticDocs`.** Rust code that matches `BuiltinTarget` exhaustively needs
  an arm. The host/worker protocol is now version 9, so a worker and CLI cannot silently disagree
  about the stage-plan shape.
- **`gnr8::facts::Constraints` gains `multiple_of` and `unique_items`, and `gnr8::graph::Param`
  gains `example`.** Code that builds either struct with a literal, an `OpenApiFieldPatch`'s
  `constraints` included, must set the new fields or finish with `..Default::default()`.
- **Go extraction no longer reads `enums:"…"` / `enum:"…"` struct tags.** That spelling belongs to
  another generator, and no Go runtime consumes it. A field or bound parameter that stated its enum
  only that way now publishes a plain string, with no enum and no diagnostic. State the enum with
  the validator's own rule instead: `binding:"oneof=a b"` or `validate:"oneof=a b"`. Separate the
  members with spaces. That rule is the one source of an enum constraint.
- **`generated/gnr8.graph.json` is schema version 2.** An imported parameter's validation keywords
  now live in its typed constraints instead of the raw schema the graph keeps, its scalar
  `example` moves into the new `Param::example`, `Constraints` carries `multiple_of` and
  `unique_items`, and an imported server no longer repeats the base path. Tools that read the
  artifact must accept version 2. `gnr8 changes --base <ref>` still reads a version 1 base, by the
  importer's own rules, so the first comparison after upgrading reports no change the API did not
  make. The rules below that leave a fact unknown apply only to what the base imported from an
  OpenAPI document: a node whose provenance file is a JSON or YAML document (`openapi.yaml`), or
  for servers, a base with such a node. Anything gnr8 extracted from source code is compared whole,
  so a fact added to it is reported:
  - A parameter is read through the importer's parameter rules. 0.18.0 did not import a Swagger 2
    parameter's `multipleOf`, so an imported parameter's `multipleOf` is unknown when the base
    states none; one the base states is compared. A field bound kept as the OpenAPI
    3.0 flag (`minimum: 0` with `exclusiveMinimum: "true"`, in a schema, a parameter's type or a
    response header's type) reads as the exclusive bound.
  - A fact a version 1 artifact could not hold of an imported field is unknown, not added:
    `multipleOf` and `uniqueItems`, an enum or an example the base does not state, and a plain
    string that is now a string enum. Every fact the base states is still compared. So on that
    first comparison, an enum or example newly added to an imported field whose base had none is
    not reported.
  - An imported field that names the same schema as before with `$ref` and now accepts null is
    unknown, not changed: 0.18.0 dropped the null such a schema admits (see Fixed).
  - A version 1 artifact never held the bounds of the schema an imported parameter names with
    `$ref`. A keyword the current graph holds tighter than the base states reads as the base's
    value, and so does an enum that is a subset of the base's; a keyword loosened or removed is
    still reported, `pattern` is compared as it is, and `multipleOf` as any imported parameter's
    is (above). So on that first
    comparison, a real tightening stated beside the `$ref` is not reported.
  - An imported base server whose URL is a current server's URL followed by the base graph's base
    path (`https://api.example.com/v1` beside `/v1`, trailing slashes ignored) is the same server.
    A server set with `OpenApiMetadata::server` in a graph read from source code was sent as
    written in both versions, so moving it off the base path is reported.
- **A Python field that is optional and nullable can be sent as an explicit `null` again**, the
  PATCH that clears a value. A dataclass field of that kind is typed `Union[T, Unset]` and defaults
  to `UNSET`, defined in the new `unset.py` every dataclass SDK carries (`from <package>.unset
  import UNSET`; falsy, with `__bool__` typed `Literal[False]` so a type checker narrows on it,
  and `UNSET` as both `repr` and `str`). `to_dict` sends `UNSET` as no key and `None` as `null`, and
  `from_dict` reads an absent key as `UNSET` and a `null` as `None`, where both used to read `None`.
  Code that tests such a field with `is None` after decoding a reply must test `is UNSET` for an
  absent key. The generated CLI prints `UNSET` as `null`. A Pydantic model's field still reads
  `None`, and `to_dict` sends `null` when the field was set (`model_fields_set`) and omits it
  otherwise. An optional field that is not nullable is unchanged: its `None` is the absent key.
  Generated dataclass `models.py` and `contract_test.py` change for such fields, the generated CLI's
  `output.py` changes in every dataclass SDK with an object schema (it imports `UNSET`), and
  Pydantic `models.py` changes for every model with one.
- **Each SDK's `README.md` and `reference.md` are rewritten from the docs model** that `StaticDocs`
  renders its pages from, built for that one SDK. `README.md` replaces the `Package/module` line
  with `Import` (the Go module path, the Python import package, the `package.json` name) and
  `Install` (`go get`, `pip install` with the distribution name `pyproject.toml` lists, `npm
  install`), and its `<Language> quick start` placeholder with `## Quick start`: the first sampled
  operation's call, byte for byte as `reference.md` prints it, or, when none has one, a line saying
  that no operation has a sample call and that `reference.md` says why under each operation. An SDK with no package metadata
  says why it has no import and no quick start. Its Agent workflow's first step now points to
  `reference.md` for every operation, schema, error and credential, each with its sample.
  `reference.md` is one file holding every docs page as a section, one heading level down: the
  index (which lists every operation and schema, and the Errors and Authentication sections by
  name), each operation (parameters, bodies, responses, the call, typed-error and iterator samples
  for this SDK, the CLI invocation), each schema, the error catalog (`The generated SDK surfaces a
  non-success status as its typed error, …`) and authentication. Its `Operations`, `Operation
  Documentation` and `Schemas` tables are gone; it links only `README.md`, and a diagnostic is
  printed under its operation, or under the index section when it names none. The API title is
  printed as itself in both files, with any Markdown syntax in it escaped. Writing these files now
  builds the docs model, so with docs on (the default) an SDK target fails generation on what
  `StaticDocs` fails on — `CoreError::InvalidExample` for an invalid declared example,
  `CoreError::DocsGen` for a blank API title or group name or prose that breaks `reference.md`'s
  structure — and refuses an `OpenApiSchemaPatch` that changes a field fact `reference.md` prints
  (see the next entry). `.without_docs()` writes neither file. Tools that parse either file must
  follow the new layout.
- **An existing `OpenApi31` schema patch that sets a documented field fact now fails generation**
  in any pipeline with an SDK target that writes its docs (the default) or a `StaticDocs` target: a
  constraint (`multipleOf` and `uniqueItems` included), enum, description, default or example set
  by an `OpenApiFieldPatch` is a configuration error naming the docs output, the target, the field
  and the facts, because the docs and their samples read the graph and would disagree with the
  published spec. Set the fact in the source or with a `Transform` that edits the field, or declare
  each SDK `.without_docs()`. A patch that only adds `x-*` extensions is unaffected.
- **`gnr8 verify` checks the samples an SDK's `README.md` and `reference.md` print**, whether or
  not the pipeline declares `StaticDocs`: an SDK target that writes docs and has a package manifest
  gains a docs suite (`<Language> docs samples`), which compiles and runs each sample and fails when
  either file no longer prints it. A target with neither contract tests nor docs leaves `verify`
  nothing to check, as before. With nothing to check, `verify` now says `no SDK contract tests or
  generated CLI help checks to run, and no docs samples — add an SDK, CLI or StaticDocs target to
  .gnr8/src/main.rs`, and a run in which every suite skipped says `no checks executed: every
  generated check was skipped`.
- **Declared examples are the sample, and an invalid one stops generation.** A field's `example`,
  a parameter's `example`, and an operation's first request or response `MediaExample` for the JSON
  media type the sample uses, are now the values the docs pages and the contract tests send and
  reply with. A body or reply that declares an example is that example, and is not built from its
  fields. Each declared example is checked against its input before anything is sampled, whether a
  sample uses it or not: its type (an integer within its type's width and sign, a `uint64` above
  `i64::MAX` included, a float32 within the float32 range), the required fields, fields the schema does not declare, nullability and
  every constraint except `pattern`. An integral number is an integer: a declared `5.0` is accepted
  for an integer input and stated as `5`. A field example is read as a value of the field's type,
  so it can state only a scalar: `example:"a,b"` on a `[]string` field is not a list, and an
  imported array, object or `null` property example is reported as a diagnostic and not imported.
  An example that breaks its input fails generation with `CoreError::InvalidExample`, which names
  the file and place the example is declared in and the type, range or constraint it breaks
  (`example: -300` on a `uint8` is outside the range of an unsigned 8-bit integer). This happens in
  any pipeline that samples: one with `StaticDocs`, or with an SDK target that has contract tests
  or writes its docs — both on by default. gnr8 does not check a declared value against `pattern`;
  the author's example is taken as matching it, and it is the only way a pattern-bound input gets a
  sample on a page. A valid example that no call can state prints `No sample call: …` and names
  the value: a `null` in a request, an integer beyond ±(2^53 − 1) (which a TypeScript `number`
  does not carry exactly), a request free-form value other than `{}`, a whole number in a float
  field, a request float that Go, Python and TypeScript would print differently (held to the
  32-bit narrowing only in a `float32` field), or a request date-time — an example or an enum
  member — not spelled the way Go sends it (`…05.120Z`, `+00:00`). A reply example is decoded,
  never spelled by a generated language, so its floats and date-times may be spelled any way; its
  integers beyond ±(2^53 − 1) are refused as a request's are. An operation page prints a declared example's value once, in the
  Example section; where the example is declared, the page keeps its name and prose. An example an
  imported OpenAPI document declares is checked the same way, so a document whose example breaks
  its schema now fails generation.
- **An SDK target refuses a path parameter that is not one scalar segment.** A path parameter
  that is an array, map, object or free-form value, or that declares the `label` or `matrix` style,
  is now a generation error naming it. The three SDKs sent three different segments for a list
  (Go `[a b]`, Python `['a', 'b']`, TypeScript `a%2Cb`), and sent `label` and `matrix` as `simple`.
  Send a list in the query instead.
- **A generated SDK method whose success reply has a schema but a non-JSON media type changes its
  return type**: a `text/*` reply returns `string` / `str`, any other returns bytes, instead of the
  schema's model (see Fixed). A media range is classified by what it admits: `*/*` and
  `application/*` admit JSON and keep returning the model, and `text/*` returns text. A response
  that declares several media types answers in the first of them in sorted order, for the SDKs, the
  contract tests and the docs alike, so a reply declared as `application/cbor` and
  `application/json` now returns bytes. In Python and TypeScript a text return type is optional
  when the operation also declares a bodyless success; Go returns `string`. A returned text reply whose media type declares a charset other
  than UTF-8 is a generation error. Generated TypeScript `ResponseDecodeFailure` gains
  `"invalid_text"`, so a `switch` over it that is checked for exhaustiveness needs the new case.
  Code that used the model type there must use the new one.
- **New warnings can fail a `DiagnosticPolicy` that denies them.** An imported `$ref` parameter
  schema that does not resolve is now `request.parameter.unresolved`, two incompatible constraints
  on one parameter are `request.parameter.constraints.conflict`, and an imported server whose path
  cannot sit beside the base path, or whose path variable has no default, is
  `source.openapi.unrepresentable`. Each used to pass silently.

### Added

- **`StaticDocs::new().to(dir)`** writes a deterministic Markdown reference: `index.md`, a page per
  group, operation and schema, `errors.md` and `authentication.md` when there are errors or
  credentials to document, and `llms.txt`. Every page is
  rendered from one docs model built from the same final graph as `openapi.yaml` and the SDKs.
  A declaration with no directory, or whose directory equals, contains or lies inside a `GoSdk`,
  `PySdk` or `TsSdk` directory, is a configuration error naming both targets. Generation fails
  before writing anything on a missing page, a broken link, a page name that collides or cannot be
  written (no ASCII letter or digit, or a name Windows reserves such as `con`), an empty heading,
  or user prose that leaves a code fence or HTML block open over the sections after it, read in
  CommonMark's block grammar; the error names the prose's operation, group or the API description.
  Prose is printed verbatim and never rewritten. The API title and group names are names, printed
  as themselves with any Markdown syntax in them escaped.
  - An operation page carries its request line, group, tags and deprecation, its prose,
    authentication, parameter, request-body and response tables, declared examples, the
    **Example** section, pagination and diagnostics. A table prints only the columns some row
    fills. A parameter row prints its declared example and every constraint, as a field row does.
  - The **Example** section prints the HTTP exchange its sample produces — credentials as
    placeholders, named in a note that lists exactly the ones the exchange prints, and the reply
    in its declared media type's wire form (JSON, or the text itself for `text/*`) — then, per
    sibling SDK target, a section headed by the language. A target that emits package metadata
    names the package a consumer imports in the heading, and its section carries the call; a typed-error sample, when the operation declares a
    JSON error body, that handles its lowest such status, whose reply the exchange prints; and the
    SDK's pagination iterator, when the operation is paginated. A target with no package metadata
    prints a note that it has no published import name instead. The iterator leaves an optional
    cursor out, so it walks every item of every page; a required cursor, a page number or an
    offset is passed as sampled, under `Iterating over every item from the sampled page on:`. A
    generated CLI's invocation and declared examples follow, printed verbatim. Every call is
    spelled by the SDK's own call-site renderer, the one its contract test uses. A Go SDK whose
    package name collides with a name a sample binds is imported under an alias.
  - Every sample value satisfies every constraint declared on its input — enum, length, range,
    `multipleOf`, item and property counts — and a format gnr8 maps to a well-known scalar; a
    declared example is the value. A float sample prints alike in Go, Python and TypeScript, an
    integer sample stays within its type's range and ±(2^53 − 1), and a parameter's serialization
    is sampled only when it is its location's default, spelled out or not. `pattern` is never
    synthesized. A body with several representations prints the first that meets every
    constraint. An input or reply with no sample prints `No sample call: …` or `No sample response
    body: …` with the reason, for example an unmet `pattern` or `uniqueItems`, bounds no value meets (a bound
    beyond the type's range is named), a valid declared example no call can state, or a `text/*`
    reply whose sample is not a string.
  - `errors.md`, written when an operation declares an error response, names each declared SDK's
    own typed error; `authentication.md`, written when the graph declares a security scheme, shows
    how each SDK configures each scheme and which operations require it, together with which other
    schemes. `index.md` lists whichever of the two pages exist under `## Reference` and prints the
    diagnostics that name no operation.
- **A pipeline whose docs print field facts refuses an `OpenApiSchemaPatch` that changes one.** Docs
  print field facts wherever the docs model is rendered: a `StaticDocs` target, and an SDK target
  that writes its `README.md` and `reference.md` — the default, so a pipeline with any SDK target
  and no `StaticDocs` refuses these patches too. A patch edits only the OpenAPI document. Docs pages
  and their samples read the graph, so a patched constraint (`multipleOf` and `uniqueItems`
  included), enum, description, default or example would make the docs disagree with the published
  spec. The configuration error names the docs output, the target, the field and the facts. Set
  them in the source or with a `Transform` that edits the field, or declare the SDK
  `.without_docs()`. Patches that only add `x-*` extensions are unaffected.
- **`gnr8 verify` checks every docs sample against the SDK it documents.** Rung 2 compiles Go
  (`go vet`) and TypeScript (`tsc`, strict) samples and executes Python ones against a stub
  transport, and holds every block a sample relies on — its code, the HTTP request and the reply it
  is answered with — to its page, `reference.md` and the README quick start, byte for byte as
  whole lines, after post-processors. Rung 3 runs each call against a recording transport and
  compares the one request it sends with the page's exchange (an iterator's, without the cursor it
  leaves out), field by field and the query string as encoded text; the call must succeed on the
  printed reply, a typed-error sample must raise the typed error carrying the printed status and
  body, and an iterator must stop after one page. A missing toolchain (`go`, `python3`, `node`, or
  a `typescript` compiler), an SDK with no package metadata, or a suite whose every operation is
  refused is reported `skipped` with the reason. `--json` reports the suites in a new
  `docs_suites` array. A label two suites would share names the SDK directory, and the docs
  directory too when one SDK is checked against two `StaticDocs` targets.
- **Contract suites and docs suites count what they cannot sample.** Every refused sample — a
  required input, an optional body, a request representation, a success reply, a declared error
  model — is counted with its operation, scope and reason. Under a contract suite with any refused
  sample, `gnr8 verify` prints `N cases, M refused samples counted, not run`, and `--json` carries
  `refused` for contract and docs suites alike.

### Changed

- **Generated Go `client.go` carries the wire helpers `wireEscape`, `encodeWireQuery` and
  `wireNumber`**, and imports `math`, `net/url`, `sort` and `strings`. The shared wire helpers no
  longer define `encodeWireQuery` or `wireCookieEscape`. Go operation files format float
  parameters through `wireNumber`, and no longer import `net/url` for a templated path or
  `strconv` for a float query parameter; one that returns a text reply imports `fmt` and
  `unicode/utf8`.
- **Generated Python dataclass models are laid out as `ruff format` lays them out**: a blank line
  above `from_dict`, and a `from_dict` argument that would pass 88 columns split at its `if` /
  `else` clauses. With the `unset.py` docstring wrapped, a dataclass SDK of the FastAPI bookstore
  fixture passes `ruff check` and `ruff format --check`. A decode expression that is itself wider
  than 88 columns (a long comprehension) is not split further.
- **Generated TypeScript operation files define the wire helpers they call**: `wireEscape` when an
  operation has a path or query parameter or a query API key, and `wireQueryString` when it has a
  query parameter or a query API key. `client.ts` carries `_decodeText`.

### Fixed

- Contract-test sample values — request inputs and canned success replies — now satisfy declared
  `enum`, length, range, item-count and property-count constraints, and a string `format` gnr8 maps
  to a well-known scalar, except that an enum member is sent as declared even where it contradicts
  that format; other formats remain annotations. Enum-keyed map samples use an enum member as the
  key. Generated `contract_test.*` files change for operations whose inputs or responses declare
  constraints. A float sample is always a decimal every generated language prints alike (never a
  whole number), so a contract test no longer compares `1.0` with the `1` a Go or TypeScript client
  sends. A date-time sample carries a fraction (`2024-01-02T03:04:05.123Z`), so every contract test
  and docs page checks that sub-second precision survives the trip.
  A `pattern` is never synthesized: a case sends a sample drawn from the input's other
  constraints, which no generated SDK checks against the pattern, so a pattern costs no case. An
  integer sample stays inside its type's range and within ±(2^53 − 1), the range a TypeScript
  `number` carries exactly; bounds that admit no such integer are a refused sample, counted.
- **Parameters imported from an OpenAPI document keep their validation keywords as typed
  constraints** (`minimum`, `maxLength`, `pattern`, a non-string `enum`, …), held once: the graph's
  kept copy of the parameter's raw schema no longer repeats them, and `openapi.yaml` writes them
  back from the typed facts. Samples honour them, and a `Transform` that edits a parameter's
  constraints changes `openapi.yaml` exactly as it changes the docs and the samples. OpenAPI 3.0 /
  Swagger 2 `exclusiveMinimum: true` / `exclusiveMaximum: true` import as the exclusive bound
  instead of the string `"true"` and are published in the 3.1 spelling (`exclusiveMinimum: 5`). The
  published parameter schemas change in two more ways: members of a non-string parameter enum that
  can never validate (another kind than the declared `type`, or `null`) are left out, while a
  string enum is published as declared; and a parameter whose schema is a `$ref` publishes the
  referenced schema's bounds beside the `$ref` (below).
- **The generated TypeScript contract test compiles under `--strict` when the method may return
  `undefined`** (a JSON model beside a bodyless success, a redirect, or a reply the method does not
  return). A case that read a decoded field off the result failed with TS18048; it now asserts the
  reply decoded before reading it.
- A generated TypeScript SDK with bearer or basic authentication compiles under
  `exactOptionalPropertyTypes`.
- The operations a schema reaches now include those that reach it through an alternative request
  body or a response header, as the schema's own direction analysis already did.
- **Every generated client encodes a path segment and a query name and value, and the Go and Python
  clients a cookie, with the rule the docs page and the contract test spell them with**: every byte
  but an RFC 3986 unreserved one becomes `%XX`. The TypeScript client sends no cookie parameter;
  cookies are left to the fetch transport. Go used `url.PathEscape` (leaving `+ $ & = @ :`) and wrote a query space as
  `+`; TypeScript used `encodeURIComponent` (leaving `! ' ( ) *`) and `URLSearchParams.toString()`
  (a space as `+`, `*` bare). Generated Go and TypeScript operation files change for every operation
  with a path or query parameter.
- **A Go SDK with a `date-time` path parameter builds**: the segment is sent as RFC 3339, as a
  `date-time` query or header value already was, and the file imports `time`.
- **Go keeps sub-second precision in a `date-time` path, query, header or cookie value.** It
  formatted them with `time.RFC3339`, which drops the fraction, so `…05.123+02:00` went out as
  `…05+02:00` while Python and TypeScript sent the string as written. Every Go date-time wire value
  now uses `time.RFC3339Nano`, as its JSON bodies already did. Generated Go operation files change
  for every operation with a date-time parameter.
- **The Go contract test records the path as sent** (`URL.EscapedPath()`), which is what its expected
  path spells; a path value that needs escaping no longer fails it.
- **Go samples and contract tests compile for an optional enum, date-time or scalar body**: the call
  passes `sdk.Ptr[T](…)` instead of taking the address of a non-composite literal.
- **A number in a path, query, header or cookie parameter is the same text from every SDK**: the
  shortest decimal that reads back as the value, laid out as JavaScript's `Number#toString` lays it
  out. Go printed `1e+16` and `1.23456789e+08`, and Python printed `3.0` where TypeScript sent `3`.
  Go formats it with `wireNumber` (see Changed), and Python's `client.py` gains
  `Client._wire_number`.
- **A Python path parameter is sent as its wire value**: a named-enum argument went out as
  `Kind._1ST` and a boolean as `True`. Path segments now go through `Client._path_segment`, which
  converts the value as query, header and cookie values already were. Generated `client.py` changes
  for every operation with a path parameter, and so does each `OperationFileSplit` module, which
  imports `urllib.parse` only when it uses it.
- **Python dataclass models send their wire names and leave unset optional fields out.** Every
  generated dataclass owns a `to_dict`, and the client sends it instead of `dataclasses.asdict`, which
  sent `class_` for `class` and `null` for every unset optional. `to_dict` and `from_dict` follow
  one walk of each field's type, so each reads back what the other writes: `from_dict` now rebuilds
  a nested model in map values and nested lists too, where it used to stop at a model or a list of
  models, and both read a named alias as the type it names. A union field holds its JSON value both
  ways, because nothing in its type says which variant a JSON object is. An optional nullable field
  can still send `null` (see Breaking). Generated dataclass `models.py` changes for every object
  model.
- **A Python form body leaves a `None` field out**, as the Go and TypeScript clients do and as a
  multipart body already did. It sent the text `None` (`a=x&b=None`) for a nullable field holding
  `None`, required or optional, in both model styles; a `None` list item is left out too. Generated
  `client.py` gains `Client._form_fields`.
- **Form and multipart text values are spelled as every generated SDK spells a parameter value.**
  Python sent a boolean as `True` and a float as `3.0`, and Go sent a float with `fmt.Sprint`
  (`1e-06`); both now write `true` / `false` and the JavaScript `Number#toString` spelling (`3`,
  `0.000001`) the TypeScript client sends. Generated Python `client.py` and the Go shared helpers
  change.
- **A split-layout Python dataclass model decodes the models it holds.** With each model in its own
  module (`SdkFileLayout::split()`), a model imported the models its fields name only for type
  checkers, so its `from_dict` raised `NameError` at run time on the first nested model, and so did
  every call that decoded such a reply. `from_dict` now imports each model it rebuilds when it runs,
  which also lets two models that hold each other import. Generated split dataclass model modules
  change for every model whose fields name another model.
- **A Pydantic model's `to_dict` re-encodes a nested model reached through a named alias** (a field
  typed `Inners`, where `Inners` is a list of `Inner`). It stopped at the alias, so `model_dump`
  dropped a required nullable key inside each item, and the model's own `from_dict` rejected the
  result. Generated Pydantic `models.py` changes for every model with such a field.
- **A TypeScript JSON request body that is a string is sent JSON-encoded** (`"hello"`, not `hello`):
  each operation encodes its JSON body with `JSON.stringify`. Generated TypeScript operations with a
  JSON body change.
- **A generated client returns a `text/*` success reply as the text.** Go, Python and TypeScript
  decoded it as JSON, so a `text/plain` reply of `gnr8` failed the call (TypeScript refused the
  media type outright). The method now reads the body as UTF-8 text and returns `string` (Go,
  TypeScript) or `str` (Python), whatever schema describes the content; Python's `client.py` no
  longer imports that schema, and the generated CLI no longer reads a text reply as a list or page
  result. The decode is strict in all three: a body that is not valid UTF-8 fails the call with the
  SDK's decode error (a Go `error`, a Python `UnicodeDecodeError`, a TypeScript
  `ResponseDecodeError` with `failure: "invalid_text"`). A schema-backed reply in a media type that
  is neither JSON nor text (`application/xml`, say) was decoded as JSON too; it is now returned as
  bytes (`[]byte`, `bytes`, `Blob`), as a download is. One classification of a media type — JSON
  for `application/json`, `+json` and a range that admits JSON (`*/*`, `application/*`), text for
  `text/*`, anything else neither — now serves the SDKs, the contract tests and the docs page. A
  schema-backed reply under `*/*` or `application/*` still returns its model, as before, and the
  contract tests and the docs check send it as `application/json`. A text reply is the return type
  only when the operation declares no JSON model; beside one it is a status the method does not
  return, read from a response hook, and opaque bytes beside a text reply are too. Contract tests
  answer a text reply with the text under its declared media type (`content-type: text/plain`,
  body `gnr8`), and a text reply whose sample is not a string drives no case and is counted as a
  refused sample. Generated operations and `contract_test.*` files change for every operation with
  a non-JSON schema-backed success reply.
- An operation with several request representations no longer loses its body-selection cases when
  one representation cannot be sampled. Each representation with a sample gets its case, and each
  without one (a refused JSON body, or a representation that is not JSON) is counted as a refused
  sample naming its media type.
- **An imported example of any scalar JSON type is imported.** A property `example: 7` on an integer
  was dropped while `example: "7"` was kept; a string, number or boolean `example` is now read by one
  rule (its text, read back as a value of the field's type), and an array, object or `null` field
  example is reported as a diagnostic instead of vanishing. Every field example, whatever its
  source, is published in the JSON kind of its integer, number or boolean type (`example: 7`, not
  `'7'`), and so is one on a field typed by a named scalar alias (`example: 3` for a field typed
  `Size`, an integer).
- **A scalar parameter's `example` is its sample.** An imported scalar parameter's Parameter
  Object `example` moves into `Param::example` (an array or object parameter's stays as declared),
  and `openapi.yaml` writes it back. The sampler takes it as the parameter's value, so a patterned
  path parameter with an example gets a sample a docs page prints, and an example that breaks the
  parameter's type or constraints fails generation with `CoreError::InvalidExample`.
- **`multipleOf` and `uniqueItems` are typed constraints.** An imported field dropped both from
  `openapi.yaml`, and the sampler ignored them on a parameter, so a sample could break them. They
  are imported on fields and parameters, published from the typed fact, written by an
  `OpenApiFieldPatch` that sets them, and checked against declared examples. A patch whose
  `multipleOf` is not a number greater than 0, or that sets `uniqueItems` on a field that is not an
  array, is a configuration error naming the field. An integer or float
  sample is a multiple of its `multipleOf`, or a typed refusal when the bounds admit none; an
  integer under a decimal `multipleOf` is a multiple of the smallest positive integer the divisor
  divides (`3` for `1.5`, `1` for `0.5` or `0.00001`). A float `multipleOf: 1` admits only whole
  numbers, which the languages print differently. A sampled array repeats one item, so a
  `uniqueItems` array above one element records the constraint as unmet. The contract test still
  sends it, and the docs page refuses. Any other validation keyword left in an imported parameter's
  schema is recorded as unmet too, so the page refuses instead of printing a value that may break
  it. That covers keywords gnr8 does not model (`const`, `not`, …) and keywords it could not type
  (an enum with no scalar `type`).
- **A declared error response example is the typed-error case's body.** Contract tests built the
  error reply from the model even when the operation declared an example for that status, though
  the example was already checked against the model. An error reply now follows the rule every
  reply follows, and generated `contract_test.*` files change for operations that declare one.
- A declared error model with no sample (recursive, too deep, or holding an empty enum or union)
  skips its typed-error contract case and is counted as a refused sample. It used to be answered
  with the generic `contract_test_error` envelope, a body the model does not describe; that
  envelope now answers only a status that declares no body. A refused error model is counted only
  when no other operation supplies a case for that status.
- An imported document's base path is no longer stated twice. The first server's path (or Swagger
  2's `basePath`) becomes the graph's base path, which every generated path, the SDKs and the docs
  request line already carry; the imported servers now drop it (`https://api.example.com/v1` is
  published as `https://api.example.com`), so `openapi.yaml`, an SDK built with a listed server as
  its base URL, and the docs page no longer resolve to `/v1/v1/…`. A server with a different path
  cannot be represented beside that base path and is reported as a diagnostic. That includes a root
  server beside a base path that is not the root. A server's path is read with each server
  variable replaced by its declared `default`, so `https://api.example.com/{version}` with
  `version: {default: v1}` gives the base path `/v1` instead of a `/{version}` segment no
  operation declares. A path variable with no default is reported, and its server is not used for
  the base path. A server's `variables` are not carried into the graph, and `openapi.yaml`
  publishes the server URL without them. A version 1 artifact never held server variables, so the
  first `gnr8 changes` after upgrading a document whose first server's path is templated reports one
  `document.base_path.changed`, from `/{version}` to `/v1`.
- **An imported field that names a schema admitting null is nullable.** A field `{$ref: Color}`
  with `Color: {type: string, enum: [red, null]}` (or a `type` that lists `null`, or `nullable:
  true`) imported as non-nullable, though an inline enum listing `null` already made its field
  nullable. Such a field is now nullable, so its SDK type is optional and `openapi.yaml` publishes
  it as `oneOf: [{$ref: …}, {type: 'null'}]`.
- A non-string parameter enum (`type: integer, enum: [1, 2, 3]`) imports as a constraint, so samples
  and docs pick a member; a mixed enum keeps its members of the declared type instead of losing all
  of them. A string enum stays the parameter's type. That includes a `type: string` enum with
  members of another kind (`[a, 1, null, b]`), which is the enum of its string members. Before,
  such an enum imported as a plain string the first time and as an enum when its published form
  was imported again, so its SDK type changed between generations. The same rule applies to a
  schema field, which used to lose such an enum entirely.
- A `$ref`'d parameter schema keeps the referenced schema's bounds together with any keyword beside
  the `$ref` (the tighter bound wins), and a reference that does not resolve is a
  `request.parameter.unresolved` diagnostic instead of silently importing no constraints. A fact
  stated on both sides is combined by one rule, never won silently: an enum beside the `$ref` is a
  constraint whatever kind it takes from the referenced schema, and is intersected with that
  schema's enum, so `{$ref: Lvl, enum: [2, 3]}` with `Lvl: {enum: [1, 2]}` publishes `enum: [2]`
  instead of Lvl's wider `[1, 2]`. Two different patterns, two different `multipleOf`, or two enums
  with no member in common are a `request.parameter.constraints.conflict` diagnostic, and the
  keyword stated beside the `$ref` is the one carried. A parameter whose schema is a `$ref` to an
  array or map keeps the referenced items' constraints too, and `openapi.yaml` publishes them
  beside the `$ref` (`{$ref: IdList, maxItems: 4, items: {minimum: 0}}`).

## 0.18.0 — 2026-10-10

### Breaking

- **`CliTopic` gains `owned_commands`.** Older serialized configs remain readable because the field
  defaults to empty, but Rust code that constructs `CliTopic` with a struct literal, or matches it
  exhaustively, must account for it.
- **Generation refuses CLI configs that produced a broken CLI.** Two owned commands that call one
  Go function, an `OwnedCommand::function` the generated CLI already uses, and a `rename_error` that
  reaches a live command are now generation errors (see Fixed). A config that generated with any of
  them must change.

### Added

- **Hand-owned commands inside generated topics.** `CliTopic::owned_command` names a Go command
  under a declared topic whose implementation is hand-owned. The topic's dispatcher calls
  `run<Topic><Name>` (or `OwnedCommand::function`), and its help page and typo hints list it first.
  Generation refuses a topic with no generated command, a name equal to one of the topic's verbs or
  sub-nouns, and topic owned commands on `PySdk`. Configs without the new field emit identical
  output.

### Fixed

- **`OwnedCommand::function` must be an ASCII Go identifier.** The dispatcher emits the function
  name as Go source, so generation now refuses a value that is not an identifier, is a keyword, or
  uses non-ASCII letters (gnr8 emits ASCII identifiers only), at the root and under a topic.
- **`OwnedCommand::function` must not be a name the generated CLI already uses.** A declared name
  (`complete`, `Run`), an imported package (`strings`, `json`), a Go predeclared name (`len`,
  `string`), `_` or `init` called gnr8's own code, shadowed it, or was not callable, so `cli.go` did
  not compile; generation now refuses it.
- **Two owned commands may not call one Go function.** Root `db-types` and topic `db` command `types`
  both derive `runDbTypes`; generation now refuses that and an explicit shared function.
- **`rename_error` must not reach a live command.** A retired path is matched before dispatch, so a
  path that was a live command or a prefix of one (`books`, `help`) made that command unreachable, a
  flag token (`--help`) hid help or version output, and one that extended a command taking arguments
  captured them. Generation now refuses these, and a retired path that an earlier one already
  matches, in the Go and Python CLIs.

## 0.17.2 — 2026-10-10

### Added

- Generated Go CLI `--help` prints a Body section after Flags on every command that takes `--body`:
  one row per request-body field with its JSON type, `required`/`optional`, `one of:` values for an
  enum, and its description cut to 80 characters. Top-level objects and arrays of objects list their
  fields one level deep as `parent.child`/`parent[].child`, a repeated or recursive shape names the
  path that already lists it, and fields bound as flags through `body_fields` are left out.
- `help --json` carries `body: {schema, fields}` for each command that takes `--body`, in generated
  Go and Python CLIs.

## 0.17.1 — 2026-10-07

### Added

- `gnr8 verify` checks root, group, and every selected operation command's `--help` for generated
  Go and Python CLIs, with explicit skipped-tool reports.

### Fixed

- Go extraction carries supported validation bounds on named scalar and collection fields while
  preserving their schema references.
- OpenAPI YAML quotes the schema type name 'null', so nullable reference and union arms remain
  string-valued schema types when parsed.

## 0.17.0 — 2026-10-02

### Added

- **Parameter descriptions are a graph fact.** A bound parameter's prose is the field's own doc
  comment (plain prose, no tag grammar), the imported spec's `description`, or
  `DocumentOperation::parameter` when the source has neither. A collision is a hard error. Generated
  CLI `--help` prints that prose on the flag.
- **Generated CLI output format flags.** `--format human|ai-friendly|json|jsonl`, `--json` as the
  JSON shorthand, and `{PROG}_FORMAT`. A TTY defaults to `human`; anything else defaults to
  `ai-friendly`. `--fields`, `-o/--output`, `-q/--quiet`, `--debug`, `-y/--yes` and `--no-input`
  are reserved globals. Exit codes 0–6 name the caller's next action; transient HTTP statuses, a failed connection or a
  timeout are 6 ("retry later"), so a success body that does not decode or a failed `-o` write is 1.
  Python returns 130 on Ctrl-C. Errors print `error:` plus optional hints and a request id; under
  `--json` they are one object on stderr carrying the server's `slug`.
- **ai-friendly result envelopes.** Off-TTY default output is a bounded summary whose first line
  names a versioned envelope written under `.{program}/output/` (or `{PROG}_OUTPUT_DIR`): atomic
  0600 files, a `.gitignore`, a 100-file / 100 MB retention cap over envelopes and downloads that
  never deletes the files the current run wrote, and a preflight before the request. The summary
  reserves room for the next-page line and `jq` recipes; whether a result is a list is decided at
  generation time from the graph. `--json` prints the captured server body.
- **Go CLI library seam.** `Run(args, Options)` is the exported entry. `main.go` stamps
  `version`/`commit`/`date` as variables so `-ldflags -X` can overwrite them.
  `SdkCli::hand_owned_main()` skips that file; `SdkCli::owned_command` names a root command whose
  implementation is hand-owned and never generated. Python rejects both — they are a Go seam.
- **Declared CLI command spec.** `SdkCli::topic` names verbs, sub-nouns, positional identifiers,
  body-field flags, switch flags, `@vN`/`@latest` selectors, and confirmation severity.
  `rename_error` prints the replacement and exits 2 without sending a request. `view` names the
  preview fields for the rows of one schema, in declared order. Absent a spec, command names stay
  the kebab-case operation ids.
- **Paginated commands emit `--cursor` and merged page JSON.** `--limit` / `--all` collect items
  into `{itemsKey: […], "hasMore": …}` instead of a bare array, so `--json` is not the last page's
  body. `--page-size` is a rename error naming `--limit`. A `ConfigurePagination` cursor policy
  seeds `--cursor` onto the request.
- **Help layout and `help --json`.** A declared command spec prints Arguments, Examples, Output,
  See also, and Docs on `--help`. Generation fails when a spec command has no example.
  `help --json` prints the command spec, including each flag's type and enum members.
- **Human polish and shell completion.** `--color auto|always|never` (with `NO_COLOR` / `TERM=dumb`),
  width truncation, `{PROG}_PAGER`/`PAGER` paging of long human TTY output, and a stderr progress
  line on paginated walks. `completion bash|zsh|fish|powershell` prints a script; hidden
  `__complete` answers static candidates from the spec plus live identifiers (one list call, 1s
  timeout).

### Fixed

- CLI shell recipes quote paths and cursors as single arguments, including shell metacharacters.
- Repeated identical results keep separate envelopes. Failed atomic writes remove their temporary
  files, and binary downloads preserve their bytes and file envelopes.
- Switch flags dispatch in both languages, validate collisions and operation inputs before emission,
  and use the alternate operation's Go parameter type and result shape. Paginated switches honor
  limits, retain server metadata, request the remaining size, and preserve only boundary cursors.
- Each generated CLI ships its versioned result JSON Schema, checked against persisted envelopes.
- Human errors retain the request id within six lines, including when the server sends many hints
  or embedded line breaks.
- Machine help includes path, body, switch, and global flag types. JSON usage and authentication
  errors use the structured error renderer, and one large preview row cannot exceed the byte budget.
- `--fields` projects JSON items while preserving page metadata and large integer values; `-o -`
  prints the complete response without an envelope.

### Changed

- **Output is no longer unconditionally JSON.** `--format` and `--json` are reserved globals; a
  parameter named `json` or `format` is a generation error, and so is one named `q`, `o` or `y`
  (the short spellings of `--quiet`, `--output` and `--yes`).
- **Per-flag prose is emitted.** A parameter's description is the one graph fact `--help` prints for
  it. `SdkCli` is no longer a three-field type: it carries the program name, command scope, host,
  library seam, and the declared command spec.

## 0.16.3 — 2026-09-30

### Changed

- **Engineering invariants live in `AGENTS.md` only.** The Claude-named copy is gone, and
  `AGENTS.md` is the real file rather than a symlink. Claude Code now reads `AGENTS.md`
  natively, so the repository keeps one invariants document.

### Fixed

- **An OpenAPI document now round-trips field metadata beside a `$ref`.** A property whose type is
  a named schema lost everything it said about itself — `description`, `example`, `default`,
  `format`, constraints such as `minItems`, and vendor extensions — because lowering attached
  field-owned keywords only to properties that were not a bare `$ref`, and both writers emitted the
  `$ref` key alone. The importer already read those keywords beside a `$ref`, so importing a document
  and writing it straight back out dropped facts nobody edited. gnr8 emits OpenAPI 3.1, whose schemas
  are JSON Schema 2020-12: `$ref` is an ordinary keyword and its siblings apply alongside it (the
  rule that ignored them was OpenAPI 3.0's). The keywords are now emitted as `$ref` siblings in both
  YAML and JSON. A nullable reference is unchanged: it stays `oneOf: [{$ref}, {type: null}]`, with
  the field's metadata on the `oneOf` once and its members bare. The OpenAPI document changes for
  every named-type property that carries field metadata, from any source language, including its
  `description` and `default`, so anything that reads that document sees them. gnr8's own SDKs are
  generated from the graph rather than from the document and do not change.

## 0.16.2 — 2026-09-16

### Added

- **`.gnr8/cache/emission.memo` — a record of what the built-in targets last emitted.** A warm
  no-op run re-emitted every file the project has and then discovered, one file at a time, that each
  already held exactly those bytes. The built-in target block — every built-in target plus the graph
  artifact — is a pure function of the frozen graph and the declarations, so a generation records
  its whole product under a key naming that graph, every built-in declaration in plan order, the
  content hash of the `gnr8` executable whose own code those targets are, and, when Go is emitted,
  the `gofmt` binary that would have formatted it. A run with the same key reads the record back
  instead of emitting again. It is one file per checkout, the size of one generation, overwritten
  every generation and covered by the `/cache/` rule `gnr8 init` writes into `.gnr8/.gitignore`; a
  plan whose targets include `StaticFiles`, which copies files out of the project, takes no key at
  all and emits. Nothing downstream can tell: the post-processors still run over the restored set,
  and the write plan still reads the real files on disk and compares real bytes.
- **One `gofmt` call's answers are shared through the machine store.** A fresh checkout has no
  `.gnr8/cache`, so it had no record of what `gofmt` already answered for a split Go SDK it emits
  byte for byte identically. The store gains a third namespace, keyed by the resolved `gofmt`'s
  content hash and the SET of source digests one call asked about; a record proves that it
  reproduces that key and names this formatter before anything is read out of it, and a store hit is
  folded into the project's own memo, so the checkout ends the run where a local `gofmt` would
  have left it.
- **`Patched::resolve_taking` and `GraphPatch::resolve_taking`.** A receiver always replaces what it
  holds with what a patch rebuilds, so the vector a patch is measured against is dead the moment it
  resolves; taking it by value moves every reused element into the rebuilt vector instead of copying
  it out of one about to be dropped. The wire is unchanged and `capability_digest` does not move, so
  a worker built against an earlier `gnr8` talks to this host exactly as before.

### Changed

- **Warm `gnr8 check` and `gnr8 generate` are ~1.6x faster on large consumers, and repo-cold runs
  1.3–1.4x.** Measured on a 5,165-artifact / 16.4 MB repository, block-interleaved against 0.16.1,
  medians of 9 (warm) and 3 (cold): warm `check` 1066 ms → 655 ms, warm `generate` 1186 ms → 746 ms,
  cold `check` 1060 ms → 827 ms, cold `generate` 1161 ms → 813 ms. An ice-cold run — no project
  cache and no store — is unchanged (25.7 s → 24.4 s), because it is dominated by `cargo`,
  `go build` and `go/types`. Output is byte-identical: the same tree digest across 0.16.1, a forced
  re-emission and a record hit.
- **A generated Go SDK's three `gofmt` runs share one record.** `GoSdk` formats the SDK bundle, the
  contract test and the generated CLI, and each call used to rewrite `.gnr8/cache/gofmt.memo` with
  only its own entries, so the last writer won and the other two's answers were dropped. Every warm
  run then re-formatted the whole split SDK. The memo now belongs to the target, so it records
  everything one generation used.

## 0.16.1 — 2026-09-14

### Breaking

- **The public graph carries group documentation, and `GroupOperations` carries the entries that
  set it.** `ApiGraph` gains `group_docs` and `GroupOperations` gains `docs`. Older serialized
  graphs remain readable because the new field defaults to empty, but Rust code that constructs
  either struct with a literal and no `..Default::default()`, or matches one exhaustively, must
  account for them.

### Added

- **A generated CLI's help is now an index, a page per group, and a named suggestion for a typo.**
  Each command in `--help` carries the prose its own handler states, groups carry the one line
  `GroupOperations::describe` gives them, and a group answers `--help`, a bare invocation, and an
  unknown command with its own commands instead of the whole program's. An unrecognized name prints
  the closest one it could have meant. A required flag now says `required` in `--help` rather than
  only at the moment a command refuses to run.
- **`GroupOperations::describe(group, summary)` states in one line what a group is for.** Grouping
  already decides which operations sit together; this states what sitting together means, for the
  generated CLI's index and its per-group page. The prose lands on the graph as `group_docs`, so it
  is one fact both CLI emitters read. Describing a group no operation belongs to, or describing one
  twice, fails generation instead of printing nothing or silently picking a winner.
- **An imported document's `tags[].description` becomes that group's prose.** An imported
  operation's group is its first tag, so the tag object that names the group is where the document
  already says what it is for. Config and the spec remain one source between them: a `describe` that
  targets a group the spec already described is a hard error, never an override.


## 0.16.0 — 2026-09-13

### Breaking

- **The public request graph now carries parameter constraints and request-body reference
  provenance.** `Param` / `ParamFact` gain `constraints` and `item_constraints`, while `SchemaRef`
  gains `provenance` and `TypeRef` gains `span`. Older serialized graphs remain readable because the
  new fields default to empty or absent, but Rust code constructing or exhaustively matching these
  public structs must account for them.
- **Generated multipart and raw-binary inputs now use byte-capable values.** Python multipart file
  fields take the exported `MultipartFile(filename, content)` value instead of anonymous `bytes`,
  while TypeScript raw-binary bodies and multipart file fields take
  `Blob | ArrayBuffer | Uint8Array` instead of text. Python and TypeScript callers of those generated
  methods must update their arguments; JSON byte fields retain their textual wire representation.

### Added

- **Native Gin binding and body flow now carry the request facts the application actually
  enforces.** Query, URI, and header structs retain scalar widths, pointer optionality, defaults,
  named string enums, UUID/time formats, CSV array serialization, scalar bounds, collection
  cardinality, and one layer of `dive` item constraints in the graph and OpenAPI output. Direct and
  shared `encoding/json.Decoder` calls resolve a statically typed target even when a helper accepts
  it as `any`, and bounded generic and wrapper calls preserve the same result at their operation call
  sites. `GetRawData` and `io.ReadAll(Request.Body)` resolve a named JSON body only through a typed
  `json.Unmarshal`; unchanged bytes passed to an application boundary resolve as binary and retain
  every statically proven accepted request media type. Dynamic media values, untyped decode targets,
  and transformed or otherwise ambiguous raw bytes remain diagnosed instead of acquiring guessed
  facts.
- **`gnr8 changes` reports a parameter's validation bounds.** A tightened or loosened bound on a
  bound query, URI, or header parameter is a `request.parameter.constraints.changed` breaking
  finding, the counterpart of `request.property.constraints.changed` for a schema field.

### Fixed

- **Generated SDKs keep binary, multipart, and JSON representations in their correct positions.**
  Go byte aliases remain `[]byte`; TypeScript aliases reachable from JSON remain strings; and Python
  multipart models serialize non-file enum fields by their wire values while preserving supplied
  filenames and file bytes. Python model names that collide with language keywords or emitted
  annotation names now receive deterministic safe identifiers without changing their wire aliases.

## 0.15.0 — 2026-09-13

### Breaking

- **The host/worker protocol is now version 8.** `WorkerMessage::ArtifactChanges` carries the
  diagnostics a run raised alongside the artifacts it changed, which is how a warning from a stage
  in your `.gnr8/` crate reaches the user at all. Both sides refuse to proceed on a version
  mismatch, so a `.gnr8/` crate pinned to an older `gnr8` fails the handshake with an actionable
  error instead of decoding a frame it does not understand; move the pin. Custom Rust that matches
  `WorkerMessage::ArtifactChanges` exhaustively must bind or ignore the new field.

### Added

- **`PySdk::cli("bookstore")` emits a generated argparse CLI beside the Python SDK.** Opt-in: a
  `<sdk dir>/cli/` subpackage derived from the same API graph as the client, plus a
  `[project.scripts]` entry so `pipx install` / `uv tool install` put the program on PATH. One module
  per concern — `config`, `credentials`, `output`, `body`, `parser`, `main`, and
  `commands/<group>.py` per command group, each registering its own subparsers. The generated program
  is the user's API client, not gnr8's own `gnr8 init` / `generate` / `watch` surface. Credentials
  come from one env var per scheme or one helper command; JSON on stdout; exit codes 0/1/2. See
  [Generated CLI](docs/cli/generated-cli.md).
- **`GoSdk::cli("bookstore")` emits a generated stdlib CLI project at `<sdk dir>/cmd/<program>/`.**
  `main.go` is a `package main` that calls `cli.Run`; everything else is an `internal/cli` package
  beside it, which Go's own visibility rule keeps importable from that program and nowhere else. The
  same graph, naming, credentials, exit codes, and JSON-on-stdout contract as the Python CLI. Unlike
  Python, `.cli()` does not require package metadata: `go build ./cmd/<program>` compiles the binary
  from that tree. See [Generated CLI](docs/cli/generated-cli.md).
- **`SdkCli::commands(selector)` chooses which operations become commands.** Scope is a fact about
  the program, not about the API: an operation left out is still in `openapi.yaml` and still a method
  on the generated client. It takes the same `OperationSelector` every selector-taking transform
  uses, now with `OperationSelector::not(...)` for exclusion. Name and flag collision checks run over
  the selected operations only, so an operation that is not a command can no longer fail generation
  for a flag it never emits. A selector that matches nothing — or a scope that leaves no commands —
  is a configuration error.
- **`SdkCli::base_url(url)` sets the host a generated CLI talks to by default.** `--base-url`
  overrides it per invocation. Without it the program has no default and the flag is required.
- **`Error` is in `gnr8::sdk::prelude`.** Every stage trait returns `Result<_, Error>`, so writing
  the first custom stage needed a second import to name the type the trait already mentions.
- **Changing generated output is documented.** [Generated CLI](docs/cli/generated-cli.md) gains a
  "Changing what is emitted" section: adding your own file beside the generated ones (gnr8 owns the
  paths it wrote and nothing else, so yours survives `generate`, `check`, and `--force` alike), and
  replacing an emitted file with a `PostProcess` using `Artifacts::overlay` — which keeps the file
  gnr8-owned, `gnr8 check`-able, and byte-identical run over run, with your text in it. The
  mechanism already shipped; it had no documentation, and `grep` for it across the docs returned
  nothing.

### Fixed

- **A streaming operation no longer makes `.cli(...)` unusable for a whole API.** The refusal of a
  `text/event-stream` success now considers only the operations the program wraps, and its remedy is
  `SdkCli::commands(...)` rather than "drop it from the graph with a `Transform`" — which would also
  have removed the operation from `openapi.yaml` and from every SDK and reported
  `operation.removed` as a breaking change. The two verbatim copies of the check are now one helper.
  [Response overrides](docs/pipeline/transforms.md) now say which targets consume `event_stream`:
  the OpenAPI targets do, SDK targets reject a typed event schema, and a CLI cannot print a stream.
- **A generated CLI that could not start is now a generation error.** Two parameters of one
  operation whose names differ only in casing style (`page_size` beside `pageSize`) mapped to one
  flag, and so did a parameter named `no_verified` beside a boolean `verified` whose negation is
  already `--no-verified`. Go's `flag` panics on a name already in use and `argparse` raises while
  building the parser, so the emitted program failed on every invocation including `--help`, while
  `gnr8 generate` reported success. This is now the fourth collision class, naming the operation,
  both subjects, the flag, and which side is a negation.
- **A generated CLI no longer sends a parameter default the user did not type.** Both emitters bound
  a source default as the flag's value and then transmitted it, so `bookstore list-books` sent
  `limit=10` where `client.list_books()` sent nothing — two artifacts of one graph making different
  requests, with the CLI pinned to the server's default as of generation time. The default is now
  shown in `--help` (`help="default: 10"` in Python, `flag.PrintDefaults` in Go) and sent only when
  the flag is supplied, which is what OpenAPI and JSON Schema say the keyword means. A required
  parameter with a default must still be supplied.
- **Reserved CLI flags are computed per command from what that command binds.** The flat list
  rejected a parameter named `json`, `limit`, `all`, `body`, `body-file` or `version` on any
  operation, and the only remedy was renaming a wire parameter — a breaking API change to satisfy a
  flag spelling. `--help` and `--base-url` are reserved on every command; `--body`/`--body-file`
  only where the operation has a request body; `--limit`/`--all` only where a `PaginationPolicy`
  names it; plus `--no-<flag>` for each boolean. `--version` is bound on the root parser, which is
  not a command, and `--json` is bound by neither emitter, so neither is reserved.
- **A generated CLI no longer guesses the host it talks to.** It derived the default from the
  OpenAPI document's `servers` and fell back to `http://localhost:8000`, so a fact about the program
  depended on a fact about the document: pointing a CLI at production meant publishing a deployment
  URL in the API description, and an API that declares no `servers` shipped a client aimed at
  localhost. `SdkCli::base_url(url)` is now the one source; without it the program has no default
  and `--base-url` is required. `openapi_metadata.servers` and the localhost constant are no longer
  consulted.

- **A `PostProcess` whose `rewrite` changed nothing now says so.** `Artifacts::rewrite` takes an
  opaque closure and cannot tell a deliberate no-op from a pattern that stopped matching because the
  emitted text moved underneath it — both return the text unchanged, both reported success, and the
  result is still a valid file, so a customization could silently stop applying with no error and no
  suspicious diff. It now raises an `artifact.rewrite_no_op` WARN naming the file and the stage.
  `overlay` already failed loudly on a path it could not find; this closes the asymmetry.

### Changed

- **`PySdk::cli` / `GoSdk::cli` take an `SdkCli` as well as a program name.** Every existing
  `.cli("name")` call keeps compiling — a name converts into an `SdkCli`.
- A generated CLI without `SdkCli::base_url` now requires `--base-url` on every invocation, where it
  previously defaulted to the document's first server or to `http://localhost:8000`.

## 0.14.1 — 2026-09-11

### Fixed

- **A cookie helper that wraps its read error still proves the caller's rejection.** Requiredness
  through an error-returning cookie helper was proved only when the helper returned that error bare,
  so the idiomatic `return "", fmt.Errorf("read cookie: %w", err)` published an optional parameter
  and a `request.parameter.unresolved` diagnostic where `return "", err` published a required one.
  Building a new error out of the read's failure now preserves a caller's non-nil check, for
  `fmt.Errorf` and for a composite literal such as `&apiError{cause: err}`. A `%w` wrapper also
  preserves the `http.ErrNoCookie` identity a caller tests with `errors.Is`; construction that only
  proves non-nilness stays unresolved for that sentinel check. An arbitrary call over the error also
  stays unresolved, because a helper that maps `http.ErrNoCookie` back to `nil` means the caller may
  never see a failure at all.

## 0.14.0 — 2026-09-09

### Breaking

- **A cookie read reached through a helper now states requiredness from the operation caller's own
  absence branch, while a header read keeps requiredness in its own frame; the helper-signature
  heuristic that used to answer both is gone.**
  A cookie read inside a helper returning `(T, error)` was required for every operation that called
  it, whatever those operations did with the failure. Each call site now answers for itself: a caller
  that returns a known 4xx is required, one that substitutes a value or answers 2xx is optional, and
  one that discards the error states nothing and stays optional. What the caller does once the cookie
  is present — a later not-found answer, a delegated render — belongs to the other path and does not
  change the verdict, so moving a read into a helper gives the same answer as writing it inline.

  The branch is read in either spelling Go offers for it, `value, err := read(c)` followed by the
  check or the read in the `if`'s own initializer, and in either spelling of the test, `err != nil` or
  `errors.Is(err, http.ErrNoCookie)`. Book-keeping between the read and its check is stepped over; a
  statement that answers the request or reassigns the error is not. The proof applies only when the
  helper actually forwards that read's error: one that handles `ErrNoCookie` into a successful
  default, or that fails for a reason of its own, is not judged by its caller's rejection. A header
  read is judged only in its own frame, because `GetHeader` answers an absent header with an empty
  string and an enclosing helper's error therefore reports some other failure unless that helper
  converts the empty read itself.

  `required` decides the generated parameter's shape, so this moves existing surfaces in both
  directions: a Go field between `string` and `*string`, a Python argument between positional and
  keyword-with-default, a TypeScript property between `name: string` and `name?: string`. A read
  whose absence branch proves neither result stays optional and is reported as
  `request.parameter.unresolved` rather than claiming a requiredness the source does not state.

### Added

- **`gnr8 verify` runs generated SDK contract tests.** Every configured Go, Python and TypeScript SDK
  target now emits a contract test beside its sources — `contract_test.go`, `contract_test.py`,
  `contract.test.ts` — derived from the same API graph the SDK was generated from, and one command
  generates the artifacts and runs each with that language's own test tool:

  ```text
  $ gnr8 verify
  Go SDK          passed
  Python SDK      passed
  TypeScript SDK  passed
  ```

  The cases drive the client through a fake transport installed on the seam it already exposes (a Go
  `http.RoundTripper`, a Python `urllib` opener, a TypeScript `fetch` closure) and assert the request
  method, path, query encoding and headers, the serialized request body and its media type, response
  decoding including an omitted optional field, typed errors, authentication, and that a redirect is
  surfaced rather than followed. Nothing opens a socket, so a suite runs in milliseconds.

  Cases are sampled per wire-shape class rather than per operation — one representative per distinct
  request shape, success model, error status and security scheme, capped at 24 per target — so a
  large API still emits a suite that runs quickly. The file is a generated artifact like any other:
  the ownership manifest records it, `gnr8 check` reports it when it drifts, and it is removed when
  the operations it covered disappear. `without_contract_tests()` on a target stops it being
  emitted. `--json` reports a `verified` verdict and one entry per suite.

### Fixed

- **A Go extraction no longer fails with `invalid GOTOOLCHAIN "1"` when `GOTOOLCHAIN` is unset.**
  gnr8 pins the `goextract` helper build to the toolchain the analyzed module selects, reading it
  from `go env GOVERSION GOOS GOARCH GOFLAGS CGO_ENABLED GOTOOLCHAIN`. That reading was interpreted
  positionally — first line the version, last line the selection — but `go env` prints an EMPTY line
  for an unset setting, so on any machine that leaves `GOTOOLCHAIN` unset the last line was
  `CGO_ENABLED`'s default `1`, and the helper build was pinned to `GOTOOLCHAIN=1`, which `go build`
  rejects outright. Every value is now matched to the setting that produced it by order, an unset
  `GOTOOLCHAIN` reads as Go's own documented `auto` default (so the build pin still preserves the
  caller's switching policy), and a reading that cannot be matched to the requested settings is a
  typed error rather than a guess.
- **`gnr8 verify` runs against a copy of the real output tree, so a Python package that ships
  hand-owned modules beside its generated files still imports.** `verify` materializes the fresh
  generated artifacts over a copy of the target's output directory (caches, virtualenvs and
  `node_modules` are skipped, symlinks are not followed, nothing is written back to the project),
  then runs its suites there. Found on a real Go/Gin project whose generated `__init__.py` imports
  a hand-written exceptions module: the suite died with `ModuleNotFoundError` before any test ran.

- **A Python SDK operation whose success response is a named union, array, map or scalar can be
  called again.** Those schemas are emitted as type aliases, which have no `model_validate` or
  `from_dict`, so decoding one raised `AttributeError` at runtime: the SDK compiled and the operation
  was unusable. The decoded JSON is now the value, which is what the TypeScript target already


- **A size rule on a collection or string publishes the keyword its own type states.** Field-scope
  `min`/`max` on a slice or array now publish `minItems`/`maxItems`, and on a map
  `minProperties`/`maxProperties`, where they were previously dropped as unreadable. `gte`/`lte`/`gt`
  and `lt` state the same rule — go-playground reads all six as bounds on `len()` once the field is a
  collection — so they publish those same keywords instead of the numeric `minimum`/`maximum` that
  no validator reads on an array or object, and on a string they publish `minLength`/`maxLength`. A
  strict bound is exact as an inclusive one on a discrete size, so `gt=0` is `minItems: 1`; `lt=0`
  demands a negative size and is reported rather than invented. `OpenApiFieldPatch` gained
  `min_items`, `max_items`, `min_properties`, and `max_properties` to state the same facts by hand.

## 0.13.1 — 2026-09-08

### Fixed

- **Go/Gin route extraction covers the framework's exact single-operation registration forms.**
  `Handle` now resolves constant standard methods (including `TRACE`), and a `Match` containing one
  constant standard method is equivalent to its named-verb form. `Any`, multi-method `Match`,
  dynamic methods, and methods such as `CONNECT` are reported as `source.route.unresolved` instead
  of silently disappearing: they cannot be expanded without assigning several operations the one
  handler-derived operation identity or emitting a method OpenAPI cannot represent. Gin's `Static*`
  registrations are likewise diagnosed because their GET/HEAD handlers are framework-generated and
  have no source handler identity.
- **Go/Gin request extraction keeps Gin shortcuts, explicit binders, and the underlying request in
  one contract.** `ShouldBindBodyWithJSON`, the `ShouldBindWith`/`BindWith`/`MustBindWith` forms, and
  `ShouldBindBodyWith(..., binding.JSON)` now produce the same JSON body as `ShouldBindJSON`,
  including typed generic helpers and optional-body guards. Explicit `binding.Query` and `binding.Header`
  produce parameters rather than malformed bodies. Binder identity is resolved from Gin's own
  package, and XML, YAML, TOML, plain-text, dynamic, or unsupported binders are diagnosed rather
  than publishing a JSON-shaped schema under an unproved wire format. A cookie read through
  `c.Request.Cookie` now matches `c.Cookie`, including bounded Gin-context helpers. `GetRawData` is
  explicitly unresolved when nothing else states the body; raw bytes that reach `encoding/json`
  keep resolving into the free-form JSON body they always did.
- **A response header is proved from the writer it was written to, not from its type.** The writer
  and its header map now answer one dataflow rule with the routed Gin context itself: a local holds
  one only when every assignment to it holds it. A second or reassigned `*gin.Context`, writer, or
  header map contributes no request or response facts, while a proved alias still contributes the
  facts it states. Helper parameters use their caller argument as the initial value, and a nested
  helper cannot restore provenance that an outer helper lost through reassignment or address escape.
- **Go/Gin response extraction covers additional statically knowable context and writer
  surfaces.** `AbortWithStatusPureJSON`, `AbortWithError`, `BSON`, and `FileFromFS` now preserve
  their response facts. Constant response arguments passed through bounded helpers are propagated
  only while the parameter remains unmodified; reassignment, increment/decrement, or address escape
  makes the argument unresolved rather than retaining a stale caller value. `c.Writer.WriteHeader`
  (including a module-owned `http.ResponseWriter` helper reached from
  that writer, and a local `w := c.Writer` alias or an alias of it) records the same status and
  requiredness evidence as `c.Status`. Response-writer provenance follows the value rather than the
  type, so an unrelated `http.ResponseWriter` contributes no facts. `SetCookie`, `SetCookieData`,
  and `http.SetCookie(c.Writer, ...)` preserve the `Set-Cookie` response header; runtime-selected
  `Render` and `Negotiate` calls now carry an explicit unresolved diagnostic.
- **Go/Gin JSONP responses preserve both runtime branches.** `c.JSONP` now records
  `application/json` when Gin's implicit `callback` query parameter is absent and
  `application/javascript` when it is present, and exposes that optional parameter through direct
  and bounded-helper calls.
- **Gin renderer arguments no longer become impossible HTTP bodies.** Informational, `204`, and
  `304` statuses are recorded as bodyless even when the handler calls a JSON, XML, or opaque

## 0.13.0 — 2026-09-08

### Breaking

- **A direct `c.Query("name")` read now states requiredness from the handler's own control flow, and
  the helper-name heuristics that used to answer it are gone.** The parameter is required when every
  path taken for an absent value answers a known 4xx, and optional when every such path answers a
  known 2xx/3xx after an explicit empty/non-empty check. The proof reads the whole `gin.Context`
  response surface, so `c.String(400, …)`, `c.XML(400, …)` and `c.AbortWithError(400, …)` reject as
  plainly as `c.JSON`, and it follows simple aliases, repeated reads of one name, nested `if`/`else`,
  `if value := c.Query("name"); value == ""` initializers, and `len(value) == 0`.

  `required` decides the generated parameter's shape, so this moves existing surfaces in both
  directions: a Go field between `string` and `*string`, a Python argument between positional and
  keyword-with-default, a TypeScript property between `name: string` and `name?: string`. Wrapping a
  read in `strings.TrimSpace(…)`, or handing it to a helper that returns `(T, error)`, no longer
  implies required on its own — that was a guess about identifier spelling and return shape rather
  than a fact the source stated (rule 3). Write the rejection you mean and the proof reads it; use
  `value, ok := c.GetQuery("name")` to state an optional presence read outright.

  What the proof cannot establish is diagnosed rather than assumed. Helper predicates, response-writing
  helpers, reassigned aliases, values whose address is taken or that a function literal assigns, loops,
  switches, selects, jumps, dynamic response statuses, a bare `c.Abort()` that states no status, and a
  rejection written straight to `c.Writer` all keep `request.parameter.unresolved`. A typed query
  binding remains the source for non-string types, defaults, enums, and serialization, and it composes
  with the proof: the binding states the schema, the control flow states requiredness.

- **A header, cookie, or form read is required by the same rejections a query read is.** Requiredness
  reads the one shared `gin.Context` response classification instead of its own shorter list, so an
  absent value rejected with `c.AbortWithError(400, …)`, `c.Data(400, …)`, `c.String(400, …)`, or any
  other recognized renderer now makes the read required exactly as `c.JSON(400, …)` already did. Like
  the query change above, this moves a generated parameter between optional and required.

- **A generated SDK method returns the operation's declared JSON model, and every other success
  status answers the empty value.** One rule now decides a method's return type across Go, Python,
  and TypeScript: an operation declaring a JSON success model returns that model, and a bodyless
  2xx, a declared redirect, or a success answering opaque bytes beside the typed one returns
  `nil`/`None`/`undefined` and is read through the client's response hook. The statuses that narrowing
  applies to are named in the generated method's own doc comment.

  This replaces a hard generation error. An operation mixing a typed and an opaque success used to
  abort the whole run — including the OpenAPI document, which represents both responses perfectly
  well — and the only remedy was a `ResponseOverride` that rewrote the graph, so the document had to
  misstate the response for the SDK to build. Operations that already generated are unaffected except
  that an opaque success beside a typed one no longer changes the return type to raw bytes. Two
  body-bearing successes pointing at different JSON models remain an error.

  Python response hooks expose the buffered bytes as `HookContext.response_body`, so an opaque
  success named by this rule remains readable just as it is through the native response object in
  the Go and TypeScript hooks.

### Fixed

- **Go/Gin extraction recognizes a multipart file read through `c.Request.FormFile`.** A file part
  reached through the context's `net/http` request now contributes the same required binary field as
  `c.FormFile`, composes with `PostForm` parts and typed bindings, and resolves its field name by the
  same rules on both access paths. A `FormFile` call on an unrelated `http.Request` still contributes
  nothing, and a dynamic field name is reported as `request.body.unresolved` rather than guessed.
- **Go/Gin extraction preserves form collections and optional query maps.** `PostFormArray` and
  `GetPostFormArray` now contribute repeated string fields to synthesized form bodies, while
  `GetQueryMap` contributes the same deep-object query parameter as `QueryMap`. `PostFormMap` and
  `GetPostFormMap` collect the parts named `field[key]`, which a form body field cannot state, so
  they are reported as `request.body.unresolved` instead. Direct and bounded helper calls follow the
  same rules.
- **Go/Gin renderers no longer leave operations without responses.** `String` and `HTML` record
  opaque `text/plain` and `text/html` responses; `IndentedJSON`, `PureJSON`, and `AsciiJSON` retain
  typed JSON schemas; and `SecureJSON`, `JSONP`, `XML`, `YAML`, `TOML`, and `ProtoBuf` record honest
  opaque responses with their Gin media types. YAML follows the selected module version:
  `application/x-yaml` through Gin v1.9 and `application/yaml` from v1.10. An unrecognized version,
  like `Render` or `Negotiate` selecting a serializer at runtime, remains unresolved instead of
  receiving a guessed media type. Direct and bounded helper calls follow the same rules.

  A handler that answers JSON on one 2xx and bytes on another — `c.JSON(200, …)` beside
  `c.String(202, …)` — now states both, which the OpenAPI document represents in full. See the SDK
  entry below for what the generated clients do with it.
- **Go/Gin extraction preserves `AbortWithStatusJSON` error responses.** Direct and bounded
  helper calls now contribute their status, typed JSON body, media type, and response headers
  instead of leaving the operation with a missing response.
- **Go/Gin URI bindings preserve typed path parameters.** `ShouldBindUri` and `BindUri`, including
  calls in bounded module-owned helpers, now read runtime `uri` names and Go field types, preserve
  required path semantics, and lower enforced `uuid` and `uri` string formats. Matching `Param`
  evidence is enriched instead of duplicated, while conflicting typed schemas remain diagnostic.
- **Go/Gin extraction recognizes the aborting `BindQuery` and `BindHeader` methods.** Their typed
  query and header structs now contribute the same parameters as the corresponding `ShouldBind*`
  methods, including through bounded module-owned helpers.
- **Go/Gin extraction resolves `c.Request.Header.Get` names like `c.GetHeader`.** A header name
  returned by a zero-argument module-owned constant helper now contributes the same parameter
  through either access path instead of being dropped with `request.parameter.unresolved`.

## 0.12.2 — 2026-09-06

### Added

- **The GitHub Action supports native advisory API reports.** `fail-on-breaking: "false"` preserves
  Markdown and JSON reports, summaries, artifacts, pull-request comments, and annotations while
  turning status-1 protected breaks into a successful Action result and warning annotations. Analysis
  and configuration failures still fail. Report paths, digests, finding counts, and the report artifact
  name are available as Action outputs.
- **`gnr8 changes --gate-operation "METHOD /path"` limits enforcement to explicitly selected
  operations without filtering the report.** Selectors use the effective route printed in reports,
  match either graph side, protect transitive schema changes, fail when unmatched, and compose
  deterministically with `--exempt-tag` by applying tag exemptions after include selection. Omitting
  selectors preserves the all-operation gate.

### Changed

- **API change reports distinguish all breaking findings from protected-surface, advisory, exempt,
  additive, and documentation-only findings.** JSON adds the sorted operation policy and per-side
  protected-selection state without changing its versioned envelope.

## 0.12.1 — 2026-09-05

### Added

- API change workflow annotations for current source locations, enabled by `annotate-api-changes`
  when reporting is on. Gating breaks are errors, exempt breaks warnings, and additions notices;
  gnr8 caps them at 50 per project. Requires `python3`; documentation-only findings stay in reports.
- PR comment keys shared with artifact names, separating jobs and project inputs. Unchanged report
  bodies avoid API writes, and fork PR notices name the report artifact.
- `schema_version: 1` in the documented JSON change report artifact.
- Markdown change reports show stable `Code:` identifiers and counted groups for gating breaks,
  exempt breaks, additions, and documentation-only findings.

### Fixed

- Non-bot tokens now upsert PR comments by marker; existing duplicates converge on the oldest
  comment and the old bare gnr8 marker is adopted for one release.
- Completed project reports remain in summaries and artifacts when a later project fails.
- Step summaries stop at whole project blocks within a 900 KiB budget and identify the full
  artifact. Comments over gnr8's 60 KiB budget skip publication with a specific warning.

## 0.12.0 — 2026-09-04

### Breaking

- **`OperationSelector` adds the `SourcePrefix` variant.** Custom Rust code that exhaustively matches
  this public enum must handle the new source-file selector. The host/worker protocol is now version
  7 so a worker and CLI cannot silently disagree about the stage-plan shape.
- **`RenameOperation` now controls generated SDK method names in every built-in SDK target.** The
  transform already changed the canonical graph id and operation file names; Go, Python, and
  TypeScript emitters now use that same id instead of retaining the original handler symbol.
- **Execution and configuration failures now exit with status 2.** Status 1 is reserved for a
  command's domain gate: generated drift, actionable doctor findings, or checked breaking API
  changes. This aligns the executable with the documented distinction between gate and command
  failure.
- **Every successful pipeline emits the versioned `generated/gnr8.graph.json` artifact.** It is the
  sole historical source `gnr8 changes` compares against, so it uses the ordinary generated-output
  lifecycle and must be committed with the OpenAPI and SDK artifacts. Because the file is new to
  every project, existing projects must run `gnr8 generate` and commit before `gnr8 check` passes.
- **`sdk/reference.md` documents an operation's effective tags.** The operation documentation
  section previously printed only tags a `DocumentOperation` policy set, so an operation that
  inherits its tags from its group carried none; it now prints the same effective tags OpenAPI and
  the change gate use, and an operation whose only documented fact is those tags gains a section.
  Existing projects must run `gnr8 generate` and commit before `gnr8 check` passes.

### Added

- **`gnr8 changes --base <ref> [--exempt-tag <name>]...` classifies committed API changes.** It
  compares the current projected graph with `generated/gnr8.graph.json` at the base commit, reports
  breaking, additive, and documentation-only findings in human or JSON form, and exits 1 only when a
  checked breaking finding exists. The human report is the three-column kind/operation/message
  layout; a current `file:line` is appended when the finding has one. Exact standard operation tags
  can exempt a finding only when every extant side is exempt; schema scope follows all transitive
  consumers independently on both graphs.
- **`gnr8 changes --markdown` prints the report as Markdown.** It carries the base revision, the
  exempt-tag policy, the summary counts, and every finding with its affected SDK operations and
  source location, ready for a job summary or a pull-request comment. It selects the report format,
  so it cannot be combined with `--json`.
- **The GitHub Action can publish API-change reports.** `report-api-changes`, `base-ref`, and
  `exempt-tags` add Markdown/JSON artifacts, a job summary, a marker-owned pull-request comment when
  permitted, and a final checked-breaking gate.

### Changed

- **The GitHub Action's in-repo API-change reporting exercise now compares against `origin/main`.**
  The bookstore job used `HEAD` until main carried the committed graph artifact; that base is now
  the same default the action documents for callers.

### Fixed

- **Change-taxonomy tests now pin request-body presence and requiredness, security-scheme removal
  and shape change, and schema rename.** The codes `request.body.added`, `request.body.removed`,
  `request.body.required.added`, `request.body.required.removed`, `security.scheme.removed`,
  `security.scheme.changed`, and `schema.name.changed` already classified those diffs; the tests
  record their kind, message, and span.

## 0.11.0 — 2026-09-04

### Breaking

- **Operations with more than one request representation now require an explicit typed body selection in generated SDKs.** Go uses `{Operation}Body` wrappers, TypeScript uses a `contentType` union, and Python uses `(Literal[content_type], Model)` tuples.
- **Generated clients no longer follow redirects by default.** Callers opt in per request with `WithFollowRedirects(true)` in Go, `{ followRedirects: true }` in TypeScript, or `RequestOptions(follow_redirects=True)` in Python.
- **The public graph gained request-body variant and response-header fields.** Rust code using exhaustive graph patterns or struct literals must account for them; existing serialized graphs remain readable because both collections default to empty.
- **The host-worker protocol is now version 6.** A stale worker is rejected instead of reading the expanded graph incorrectly; a normal generation run rebuilds it, while `--no-build` requires it to have been rebuilt already.

### Fixed

- **Go/Gin extraction preserves JSON and multipart request representations on the same operation instead of reporting conflicting body evidence.**
- **Literal multipart file-map access such as `form.File["files"]`, including access reached through nested generic helpers, becomes an optional repeated binary field; computed keys remain diagnosed because they do not define a bounded request shape.**
- **Multipart string parts explicitly rejected when empty are required in OpenAPI and every generated SDK.**
- **Optional numeric query helpers may return zero without making their parameter required, while helpers that reject absence remain required.**
- **Direct and bounded-helper header or cookie reads are optional observations unless the handler rejects an absent value.**
- **Constant Gin and `net/http` redirects, including statuses passed through bounded helpers, now reach the graph and OpenAPI document.**
- **Supported response header writes now preserve `Location`, `Content-Disposition`, `Content-Length`, `Content-Type`, and static custom headers only on the response statuses whose control-flow paths write them.**
- **Reading `Authorization` now emits an actionable security diagnostic until native security configuration covers the operation instead of silently losing the requirement or emitting a normal header parameter.**
- **OpenAPI request bodies now retain a separate schema for every media type, including documents imported through the `OpenApi` source.**
- **Go, TypeScript, and Python SDKs encode JSON, JSON-suffix, form, multipart, text, and binary request choices through one shared media classification.**
- **Multipart SDK encoding omits absent values and emits zero, one, or many binary values as zero, one, or many repeated parts.**
- **Declared 3xx responses are accepted operation outcomes and expose their status and headers to response hooks instead of being reported as API errors.**
- **TypeScript treats browser `opaqueredirect` results as opaque success only for declared redirect operations while preserving real 3xx metadata in server runtimes.**
- **Python enforces redirect policy for injected openers and strips authorization, cookie, proxy authorization, and configured header API-key credentials case-insensitively on cross-origin redirects.**
- **A response header written under a name that is not a constant is reported as `response.header.unresolved` instead of being silently omitted.**
- **Response headers are read only from the response writer's own header map, so mutating `c.Request.Header` or a local `http.Header` no longer states an outbound header the handler never sends.**
- **Named constant keys in a `DataFromReader` response-header map resolve exactly like their declared string values.**
- **SDK planning now carries all request choices and response headers and classifies declared redirects consistently across targets.**
- **Graph projection and direction analysis now traverse every request-body alternative and response-header schema.**
- **Regression drivers run on Python 3.9, snapshots avoid line-number churn, parallel TypeScript tests use collision-free temporary directories, and TypeScript toolchain restoration no longer waits on an unrelated npm audit request.**

## 0.10.2 — 2026-09-02

### Changed

- **Ownership references now name `oaiz-io`.** The repository moved to the OAIZ
  organisation. `scripts/install.sh` defaults to `GNR8_REPO=oaiz-io/gnr8`, so piping the
  installer no longer reaches the old owner through a redirect, and the crate metadata
  crates.io renders points at the new repository.
- Documentation matches the OAIZ Labs baseline: a security policy with a private
  reporting route, a conduct section in the contribution guide, and issue and pull
  request templates.

## 0.10.1 — 2026-08-29

### Added

- **A machine-global cache, on by default, so a fresh checkout does not repeat work this machine has
  already done.** A worker's build fingerprint and a Go source analysis's cache key both name their
  complete input surface and no path, so two checkouts of one project ask the same question. gnr8 now
  keeps those answers in one content-addressed store — `$XDG_CACHE_HOME/gnr8/store` (`~/.cache/...`),
  `~/Library/Caches/gnr8/store` on macOS, `%LOCALAPPDATA%\gnr8\store` on Windows — and a checkout
  with nothing of its own restores from it instead of compiling and extracting again.

  Measured on an 8-core Linux machine against a 4,836-artifact / 251-source-file Go project, median
  of repeated runs, every run reporting `0 written, 4836 unchanged` with a clean `git status`:

  | first `generate` in a fresh worktree | before | now | |
  |---|---:|---:|---:|
  | sources this machine has already analyzed | 22.5 s | 0.86 s | **26x** |
  | a different commit, same `.gnr8/` — worker restored, analysis recomputed | 22.5 s | 5.6 s | **4.0x** |
  | nothing in the store yet | 22.5 s | 21.4 s | unchanged |
  | `GNR8_CACHE_STORE=off` | 22.5 s | 21.5 s | unchanged |

  A warm run never reaches the store — the checkout's own stamp and cache still answer first — and
  measures the same as before (0.617 s → 0.611 s over eight interleaved samples each, noise).

  `GNR8_CACHE_STORE` is the whole configuration surface: an absolute path names the store, `off`
  (or `disabled`/`none`) turns sharing off and leaves each checkout with only its own `.gnr8/cache`,
  and anything gnr8 cannot resolve as a location simply means no sharing for that run.

  Sharing is safe for one reason: an entry is filed under the key the derivation already computes and
  records that key inside itself, so it can only ever be returned for the exact question it answered —
  a different gnr8 version, `.gnr8/Cargo.lock`, Go toolchain, or source byte is a different key and a
  miss. A derivation whose key cannot name everything it read is never shared at all: a `.gnr8/` crate
  that depends on a directory by a path written RELATIVE to it compiles bytes the fingerprint never
  hashes, and different ones in every checkout, so it is built and stamped in that checkout exactly as
  before and nothing is published.

  A restored worker binary is additionally re-hashed against the length and digest its entry
  recorded before it is moved into place; a mismatch deletes the entry and builds. Only those two
  artifacts are shared: the ownership manifest and the `gofmt` memo describe one checkout rather than
  an answer, and stay in `.gnr8/cache`.

  The store is user-owned local state at the trust level of `~/.cargo/registry`, created private to
  the invoking user (`0700` on Unix). Nothing about it can fail a run: a store that is missing,
  unwritable, full, or holding an unreadable entry is a miss. Deleting it is always safe.

- **`gnr8 generate -v` and `--json` report `worker: restored`** alongside `built` and `reused`, which
  is the third and only other way a run can obtain a worker binary.

### Changed

- **`gnr8 generate` and `gnr8 check` are 10-35x faster on an unchanged project, and generation from
  scratch is faster on a large one.** Nothing about what gets generated changed: every committed
  example is byte-identical, and both benchmark projects report `0 written` with a clean working
  tree after a warm run.

  Measured on an 8-core machine (Linux, `GOTOOLCHAIN=go1.27.0`), median of repeated runs, against
  the released 0.10.0 host:

  | project | run | 0.10.0 | now | |
  |---|---|---:|---:|---:|
  | 332 artifacts, 77 source files | cold generate | 15.04 s | 18.44 s | 0.82x |
  | | warm generate | 2.42 s | 0.22 s | **11.0x** |
  | | warm check | 2.17 s | 0.21 s | **10.1x** |
  | 4,836 artifacts, 251 source files | cold generate | 35.28 s | 19.96 s | **1.77x** |
  | | warm generate | 20.94 s | 0.59 s | **35.5x** |
  | | warm check | 9.40 s | 0.52 s | **18.3x** |

  Where the time went, in order of what it was worth: the host now runs every built-in stage itself
  and asks the worker only for the user's own stages, one request per consecutive run of them; the
  graph and the artifact set cross that boundary as what CHANGED rather than whole, with a generated
  file's text carried beside the JSON rather than escaped into it; SDK emission, input hashing,
  artifact reads and output-path inspection are spread across the cores; a warm run answers with the
  paths it touched and publishes a manifest only when one changed; and the built-in targets are
  produced while the worker works.

  The one regression is generation from scratch on a SMALL project, and it is a deliberate trade:
  the worker and its dependencies are now compiled optimized, which costs 4.7 s of first build and
  is worth 1.5-1.8x on every warm run after it.


## 0.10.0 — 2026-08-28

### Breaking

- **A project's `.gnr8/` crate no longer links the gnr8 engine.** The published `gnr8` crate is now a
  thin code-as-config SDK — the API graph, the four stage traits, `Pipeline`, the built-in stage
  declarations, and the host/worker frame protocol — whose entire dependency list is `serde`,
  `serde_json`, `blake3` and `thiserror`. Source extraction, OpenAPI lowering, the Go/Python/
  TypeScript emitters, the ownership manifest and the filesystem writer moved to `gnr8-engine`, which
  ships inside the installed CLI and is not published.

  The old boundary was a JSON document handed between two processes that linked the *same* 53k-line
  library: `gnr8 generate` ran `cargo run --manifest-path .gnr8/Cargo.toml -- __emit` and parsed an
  `ArtifactBundle` from the child's stdout. Every project compiled the whole generator, and every
  gnr8 upgrade recompiled it.

  Measured on one machine (Linux, warm crates.io cache, `--offline`, dev profile), for the
  `examples/bookstore` project:

  | | before | after |
  |---|---|---|
  | cold `.gnr8` build | 19.4 s, 60 compile units, 561 MB target dir | 9.8 s, 23 units, 212 MB |
  | cold `gnr8 generate` | 33.0 s | 12.0 s |
  | warm `gnr8 generate` | 0.27–0.31 s | 0.054–0.069 s |
  | warm `gnr8 check` | 0.28 s | 0.049–0.051 s |
  | `.gnr8/Cargo.lock` | 59 packages | 23 packages |

- **`gnr8 generate` no longer invokes `cargo` for an unchanged project.** The host builds `.gnr8/`
  with `cargo build --target-dir .gnr8/target`, then executes the resulting binary directly.
  `.gnr8/cache/worker.json` records a fingerprint over every file under `.gnr8/` (excluding `target/`
  and `cache/`), the host executable's own content hash, and the protocol constants, plus the built
  binary's hash. When all of that matches, that binary *is* the build output of those inputs and the
  build step is skipped outright. `gnr8 generate -v` reports `worker: reused` or `worker: built`.

- **The host↔child JSON bundle is replaced by a framed host↔worker protocol.**
  `b"GN8F" | len:u32be | BLAKE3(payload):32 | payload:JSON`, bounded at 64 MiB and digest-checked on
  both sides. The worker's first frame is its **stage plan**; the host then runs the pipeline itself,
  executing every built-in natively and sending a frame only for a stage the user wrote. A pipeline
  with no custom stages exchanges exactly two frames. Worker stderr is captured to 1 MiB and then
  truncated with a marker; a session has a 300 s budget (`GNR8_WORKER_TIMEOUT_SECS`).
  `gnr8::runner::{run, ArtifactBundle, PROTOCOL_VERSION}` and the
  `GNR8_HOST_PROTOCOL_VERSION`/`GNR8_HOST_CLI_VERSION`/`GNR8_HOST_CAPABILITY_FINGERPRINT` environment
  handshake are removed.

- **Migrating a `.gnr8/` crate.** `gnr8 init --upgrade` repoints `.gnr8/Cargo.toml` at this gnr8's SDK
  — preserving your own dependencies and comments — and deletes the stale `Cargo.lock` and worker
  stamp. It never edits your Rust; it prints the three edits to make in `.gnr8/src/main.rs`:

  1. `gnr8::runner::run(` → `gnr8::worker::run(`;
  2. wrap each of your own stages in `Custom(...)`, e.g. `.transform(Custom(MyTransform))` —
     built-in stages are still passed bare, and the wrapper is what makes the host/worker split
     visible in the pipeline;
  3. `gnr8::CoreError` → `gnr8::Error` in your stage signatures.

  A manifest that still pins a pre-0.9 `gnr8`, or that depends on `gnr8-engine`/`gnr8-core`, is
  refused **before** anything is compiled, with those instructions in the error. There is no
  compatibility mode and no fallback path. `--upgrade` adds a `[dependencies]` table when the
  manifest has none, and refuses — with the exact line to write — a manifest that states the
  dependency as a `[dependencies.gnr8]` table, which its line-based rewrite will not touch.

- **`gnr8` gained `--no-build` and `--no-execute`.** Building and running `.gnr8/` compiles and
  executes Rust from the repository — build scripts, proc macros, and the pipeline's `main()` — with
  the invoking user's privileges, and is **not sandboxed**. `--no-build` refuses to invoke cargo and
  requires an already-matching worker; `--no-execute` refuses to build *or* run. `gnr8 inspect routes
  <path>` still analyzes a source tree without touching `.gnr8/`. Honest limitation: on timeout only
  the direct worker process is killed — the workspace forbids `unsafe`, so gnr8 cannot create a
  process group, and a process one of your own stages spawned is not tracked.

- **Removed: two unreachable cache subsystems.** `runner::PRE_CHILD_NOOP_SUPPORTED` and
  `sdk::ARTIFACT_CACHE_SUPPORTED` were both `false`, so the pre-child verified-no-op stamps and the
  artifact cache never ran. Their inputs were child-emitted bundle fields that no longer exist, so
  they are deleted rather than revived: `sdk::{load_artifact_cache_files, load_artifact_cache_metadata,
  discard_artifact_cache, cache_config_input_paths, stamp_project_paths…}`, the
  `Source::cache_input_roots` / `Target::{cache_input_files, verified_noop_input_*}` /
  `PostProcess::{cache_key_fragment, verified_noop_input_*}` trait hooks, and
  `lifecycle::{plan_only_cached, regenerate_cached_with_anchors, plan_metadata_writes,
  recover_cached_output_transactions}`.

- **`SdkModel` left the prelude.** It is the SDK emitters' internal model and needs the generation
  projection, which is host-only. Custom targets read `ApiGraph` directly.

- **`Pipeline` no longer runs itself, and `validate_openapi_artifact` is host-only.**
  `Pipeline::{run, build_ir, output_anchors, readiness_targets}` and
  `sdk::validate_openapi_artifact` needed the engine, so they moved to it as
  `gnr8_engine::pipeline::{run_in_process, build_ir_in_process, output_anchors, readiness_targets}`
  and `gnr8_engine::sdk::validate_openapi_artifact`. A `.gnr8/` worker never called them — it hands
  its `Pipeline` to `gnr8::worker::run` — so this affects only tooling that linked the old crate as a
  library. Composing, and every custom `Source`/`Transform`/`Target`/`PostProcess`, is unchanged.

- **`gnr8 generate --json` / `check --json` renamed `cache_mode` to `worker`** (`"built"` or
  `"reused"`), and `timings_ms` lost `hot_noop` (the subsystem it measured is gone) — `pipeline`,
  `write` and `total` are now plain numbers rather than nullable. `source_files` now counts the files
  that contributed a fact to the graph rather than every file under the source root.

### Fixed

- **Named string-enum request parameters now compile in generated Go SDKs.** Query, header, and
  cookie parameters serialize through their underlying string value, including through named-schema
  alias chains, while preserving the named enum type in the public params struct.

## 0.8.0 — 2026-08-24

### Breaking

- **`CoreError` has a new variant, `GoToolchainSkew`.** The enum is not `#[non_exhaustive]`, so an
  exhaustive `match` on `CoreError` in downstream Rust no longer compiles; add an arm or a wildcard.
  Nothing else in the public Rust API moved. This is the only reason the release moves the minor
  version — Cargo treats `0.x.y → 0.x.(y+1)` as a compatible upgrade, so shipping it as a patch would
  hand the change to every consumer who wrote `gnr8 = "0.7"` without warning.

### Fixed

- **A Go toolchain that cannot read your source now fails the run, instead of writing its own error
  text into your documentation.** gnr8 treated "I could not read the source" as the same kind of
  fact as "I read it, but one detail is lossy": a `go/packages` load failure became an ordinary
  diagnostic, so it rode the graph, was published into the generated SDK `reference.md`, did not
  fail generation, and was cached. A user analyzing a module that declares a newer Go than the
  compiled extractor could read got a `reference.md` with hundreds of lines of
  `ERROR: go/packages load error: package requires newer Go version go1.27 (application built with
  go1.26)` — carrying absolute paths into `/Users/<name>/go/pkg/mod/...` — and `gnr8 generate`
  exited 0 (#67).

  `goextract` now reports the toolchain it was compiled with, and the driver compares it against the
  toolchain the analyzed module selects before it accepts any facts. `go/types` admits only the
  language version the application was built with, so a helper behind the module cannot type-check
  it, and the loader reports the whole module as per-package errors rather than failing. That is now
  a typed error naming both versions, the `GOTOOLCHAIN` in force, and the helper to rebuild — so
  nothing is written, cached, or committed from such a run. The check is one-directional: a helper
  ahead of the module is fine, because Go is forward compatible. A toolchain name gnr8 cannot read
  never raises it — gnr8 refuses an extraction it can prove is degraded, never one it suspects.

- **The Go source cache no longer keys on a prediction of the extractor.** It hashed
  `go env GOVERSION GOOS GOARCH GOFLAGS`, read inside the analyzed module. Under `GOTOOLCHAIN=auto`
  that reading reports the version the module SELECTS, which is byte-identical whether the `go` on
  `PATH` is that version or an older one auto-switching to it. So the key did not move when a user
  corrected their `PATH`, and `gnr8 check` answered `up to date` against a cached graph of load
  errors — the CI failure in #67 was a locally-committed document that only a manual diff explained.

  The key now covers the **content hash of the compiled `goextract` binary**, which names the
  artifact whose behaviour is being cached rather than predicting it, plus the module's own `go env`
  reading (now including `GOTOOLCHAIN`, so the two rival definitions of "the toolchain identity"
  become one). Both are resolved once and used for the key AND the run, so a key can never describe
  a different helper than the one that produced the facts. A run that hits the source cache with no
  compiled helper on disk now builds one first: that build is what proves the entry belongs to this
  environment, which is exactly the guarantee a restored CI cache was missing.

- **Generated documents no longer carry machine-dependent paths.** A generated SDK `reference.md`
  now publishes a diagnostic only when its location names a file inside the analyzed module AND it
  describes the API rather than whether the source could be read at all. A location outside the
  module — a dependency, the standard library, a downloaded toolchain in the module cache — holds the
  reader's home directory, so two developers with byte-identical source produced different committed
  bytes and `gnr8 check` reported drift with no source change behind it. And a `source.load.failed`
  leaves no API surface to describe while carrying the package loader's own text, which can quote a
  filesystem path wherever the loader chose to; excluding the class removes that exposure without
  gnr8 ever reading a diagnostic's message to decide. Those diagnostics still travel with the graph
  and still reach `inspect`, `doctor`, and `-v` output, which are reports rather than committed
  artifacts. **No committed example output changes.**

### Changed

- **`gnr8 check` now prints pipeline diagnostics, as `gnr8 generate` always has.** `check` is the CI
  gate, so it is the run whose diagnostics a reader most needs; it printed none, which left a failing
  gate reporting a count of stale paths and nothing about why the outputs changed.

- **The one-line diagnostic summary names error-severity diagnostics.** It said
  `warning: 240 pipeline diagnostics` whether those were 240 lossy-pattern notes or 240 packages that
  did not load, so a run that described nothing read exactly like a healthy one. It now reads
  `error: 240 pipeline diagnostics, 240 of them ERROR — extraction is incomplete`, and points at
  `gnr8 doctor`, which already exits non-zero on them.

- **A `source.load.failed` diagnostic names the loader stage that produced it** (`list`, `parse`,
  `type`, or `unknown`), taken from `packages.Error.Kind`, which the extractor previously discarded.
  Which stage failed decides what the reader has to fix. The code is now documented in
  [the diagnostics reference](docs/diagnostics/reference.md), which listed only
  `source.load.unresolved` — so the code a user actually hit could not be denied from the docs.

## 0.7.0 — 2026-08-22

### Breaking

- **Presence and nullability are now modeled independently for input and output payloads.** The
  extraction contract records serializer omission, deserializer absence/null acceptance, serializer
  null emission, and validator presence/null rejection as separate facts. OpenAPI, Go, Python, and
  TypeScript generation all derive their field shape from the payload direction instead of treating
  null as permission to omit a key.

  Consequently, a response field whose serializer always writes the key is required even when its
  value can be null (`field: T | null`, not `field?: T | null`). A field with a JSON omission option
  is optional on output and, for ordinary pointer/slice/map values, non-null when present. Required
  request slices reject null; `json.RawMessage` keeps its distinct ability to hold literal JSON null.
  On input, `encoding/json` accepts explicit null for ordinary value fields as well as nilable ones by
  leaving a non-nilable destination unchanged; a field-level required validator may then reject the
  resulting zero value.

  When one source type is used in both directions and those contracts differ, generation now emits
  distinct `TypeInput` and `TypeOutput` schemas/models and rewrites transitive references. Non-HTTP
  payloads can declare their direction with `register_input_schema` or `register_output_schema`, and
  checked `force_nullable` / `force_non_nullable` overrides take an explicit `SchemaUse`.

  Go SDK optional value fields now use pointers with `omitempty`, preserving both absence and an
  explicit zero value; required nullable value fields remain pointers without an omission tag. A
  field that is both optional and nullable uses one additional pointer layer, so callers can choose
  omitted, explicit null, or a concrete value. Python `to_dict()` retains null for required-nullable
  keys, and routes a nested model through that model's own `to_dict()`, so its output stays decodable
  at every level.

  **Upgrade note for 0.6.x consumers:** regenerate committed SDKs and review constructor call sites,
  component names, and schema assertions. In particular, nullable response fields that 0.6.1 made
  omittable become required again, while omitted ordinary container fields no longer advertise null.
  An `OpenApiSchemaPatch` is keyed by the public component name, so one aimed at a type that now
  splits fails with the two names it became — retarget it at `TypeInput` or `TypeOutput`, whichever
  direction the change belongs to.

### Fixed

- **Upgrading the Go toolchain no longer leaves a stale `goextract` binary behind.** The compiled
  helper was cached under a key covering only its own source, so a user who upgraded Go kept running
  the binary their PREVIOUS toolchain built. `go/types` admits only the language version the
  application was built with, so that binary then reported every dependency file gated on the new
  release as a `source.load.failed` load error — on Go 1.27 a stock Gin project fails this way through
  `golang.org/x/text`, which ships `//go:build go1.27` tables. Nothing in the project changed, and no
  amount of re-running fixed it; only clearing a temp directory nobody knows about did.

  The cache key now covers the toolchain identity as well as the source. This is the same fact
  `sdk::builtins::go_toolchain_identity` already folds into the extracted-facts cache key, for the
  same reason: the selected toolchain decides which build constraints pick which files and what
  stdlib type information the extractor sees, which makes it an extraction input like any source
  file. The binary cache was the one place that had not accounted for it.

  Both now read that identity from the **analyzed module**, and the `goextract` build is pinned to it.
  `go/packages` runs `go list` inside the target, so a service whose `go.mod` asks for a newer Go than
  the machine's `PATH` carries is type-checked by that newer release — and building the helper from
  its own directory, where `goextract/go.mod` selects the toolchain, produced exactly the same
  too-old-`go/types` failure by a second route. The pin preserves the caller's selection policy:
  `auto` may resolve upward, `path` remains download-free, and `local` or an exact selection remains
  fixed.

## 0.6.1 — 2026-08-20

### Fixed

- **A generated model no longer demands a key whose value it lets you leave null.** 0.6.0 made a bare
  Go pointer and a nil slice/map/interface what they are on the `encoding/json` wire — a key the
  serializer always writes, holding a value that may be `null` — and generated models read the presence
  axis straight, so every one of those fields became mandatory at construction while still being hinted
  `Optional[...]` / `T | null`. `PySdk` emitted `user_uuid: Optional[str] = Field(..., alias="userUuid")`
  and `TsSdk` emitted `userUuid: string | null`, where 0.5.3 had emitted a default and a `?`. Callers
  who never wrote `userUuid=None, namespaceId=None, uniqueKey=None` got a `ValidationError` counting
  every null-valued key they had left implicit.

  The demand bought the reading side nothing. A nullable key's hint carries the absent case either way
  and the value a reader ends up with is `None`/`null` either way, so presence changed nothing about
  reading it and only added a value the writing side had to spell — one `PySdk`'s own `to_dict` then
  dropped, since `exclude_none` omits exactly the null-valued keys such a declaration demanded back. A
  model could not decode its own output: `DtoEvent.from_dict(event.to_dict())` raised.

  A nullable field is now omittable in a generated model wherever no validation rule demands its key,
  which is every position the model is not the inbound side of — reached from a response, or from no
  operation at all — and the both-directions position for a field no `binding:`/`validate:` rule
  covers. Where such a rule does cover it, the key stays demanded in every position the model is
  inbound from: that demand is a fact about what the server rejects a request for lacking, not about
  what the model can express, and dropping it there would reopen the request-side defect 0.6.0 fixed.

  **This changes `PySdk` and `TsSdk` output for Go sources**, and restores 0.5.3's construction
  behavior for nullable fields while keeping 0.6.0's for non-nullable ones: a non-nullable key the
  server writes on every response stays required
  (`event_type_identifier: str = Field(..., alias="eventTypeIdentifier")`), and a nullable one regains
  its default (`user_uuid: Optional[str] = Field(default=None, alias="userUuid")`,
  `userUuid?: string | null`). In this repository that reaches three committed models —
  `ListBooksResponse.nextCursor` in the FastAPI and NestJS examples and `OrderConfirmation.message`
  in the Flask one. **`GoSdk` output and emitted documents are unchanged.** Go has no spelling for "may
  be left out" and the direction may only ever take `,omitempty` away, which this rule never does; and
  `required` describes the payload, where a bare pointer's key genuinely is written every time.

## 0.6.0 — 2026-08-20

### Fixed

- **A `oneof` on a bound Go parameter now lands on the value its scope names.** The parameter reader
  took the first `oneof=` in a `binding:`/`validate:` tag regardless of scope and placed it on the
  array element, which happened to be right for a `[]string` and destroyed a map: `Filters
  map[string]string` tagged `binding:"dive,oneof=red green"` was published as a bare string enum
  rather than a map, and writing the rule without the `dive` did not avoid it, because there was no
  destination for an enum on a map at either scope. It was the last reader of these tags that did not
  go through the scope-aware tokenizer added in 0.5.3 (#55).

  Each scope now has exactly one destination. Field scope lands on a scalar parameter's own schema,
  and on a container it lowers to what the container holds — a `facts.Type` array or map has no room
  for an enum beside it, so the members can only be describing the values. `dive` lands on an array's
  element or a map's **values**, leaving the key the plain string OpenAPI requires. A scope that
  reaches no schema is dropped in silence, as it already is on a schema field: that covers a `dive` on
  a scalar, and also `keys`…`endkeys`, since an OpenAPI object key is always an unconstrained string
  and the lowering rejects any map key that is not one — applying an enum there would abort a whole
  document over a single well-formed struct tag.

  **Two rules landing on the same value are now a `request.parameter.ambiguous` ERROR** naming each
  rule with the tag key that carries it, and neither is applied. That covers
  `binding:"oneof=a b,dive,oneof=c d"` on a `[]string`, and it also covers the
  same enum restated under a second tag key — `binding:` and `validate:` are read as peers now, where
  `binding:` used to win in silence, and the `enums:`/`enum:` tag is a peer of both rather than a
  fallback consulted only when no `oneof` was found. Restating a fact identically is reported too:
  choosing between two statements would be a precedence rule, and gnr8 has no winner to pick.

  **This changes emitted documents** for map parameters (previously replaced by an enum, now a map
  whose values carry it) and for any parameter whose enum was stated twice (previously the first
  spelling won, now no enum is applied and an ERROR is raised). The ERROR is reported, not fatal —
  deny `request.parameter.ambiguous` with a `DiagnosticPolicy` to fail the build on it.

- **Generated Python dataclass models no longer crash on a `null` they document.** `from_dict`
  decoded every non-optional field unconditionally, so a required-but-nullable field whose decode
  dereferences the value — a list of nested models, or a nested model — raised
  `TypeError: 'NoneType' object is not iterable` (or failed inside `from_dict(None)`) when the
  server sent the `null` the document permits. The model's own hint said `Optional[...]`, so the SDK
  promised a tolerance it did not implement.

  The decode is now guarded the way the optional branch already was. The guard tests the **value**,
  not presence: a missing key still raises `KeyError`, because that is a real protocol error for a
  field the document requires. A passthrough decode is left alone — it already yields `None` — so
  nullable scalars gain no noise.

  Pydantic models (the default) and the TypeScript SDK were already correct. This defect predates
  the field-derivation fix below, but that fix makes required-but-nullable the common shape for
  every bare slice, map, and interface, so it is what turns a latent crash into a likely one.

- **Go field presence and nullability now say what `encoding/json` actually does.** Both axes were
  derived partly from the declared type, which is evidence for neither. A field was marked optional
  when it was a pointer and nullable only when it was a pointer, so three shapes came out wrong:

  - A **nil slice, map, or interface** marshals to `null`, but only a pointer was published as
    nullable. A generated Python model hinted `list[X]` with no `| None`, and a documented response
    containing `"logs": null` was rejected by `model_validate` before user code saw it. This is the
    same failure as the `,omitzero` defect fixed in 0.5.2, reached through the value axis instead of
    the presence axis.
  - A **bare pointer** (`*T json:"k"`, no omission option) keeps its key — `encoding/json` writes
    `"k":null`. It was published as optional, so every SDK let the key be absent when it never is.
  - **`,omitempty` is a no-op on a struct, a `time.Time`, and a non-zero-length array.** The option
    omits only `false`, `0`, `""`, a nil pointer/interface, and a zero-length array/slice/map, so on
    those types the key is always written. The field was published as optional anyway. gnr8 now
    publishes it as always-present and raises `schema.omit_option.ineffective` (`INFO`) naming the
    field and pointing at `,omitzero`, which does omit the zero value of any type.

  On the `encoding/json` wire each axis now has exactly one source: presence from the tag's omission
  option, nullability from the declared type. A `form:`-tagged field keeps its own presence rule —
  that binder is not `encoding/json` and this change does not speak for it — but loses the value
  axis, because a multipart part is present or absent and there is no `null` to write.

  Nullability is applied whatever omission option the field carries, and that takes the **inbound**
  direction to justify rather than "what the marshaller writes": an omission-tagged field never
  marshals `null`, because a nil value is dropped before it can be written, but `json.Unmarshal`
  accepts an explicit `null` into a pointer, slice, map, or interface whatever the tag says. So the
  axis is exactly right for a request body and wider than a response body can produce. That is the
  safe side of the failure this release fixes — tolerating a `null` that never arrives costs
  nothing, while rejecting one that does breaks user code — but narrowing it means knowing which
  direction a schema is reached from. The entry below establishes that direction where the document
  is written; the extractor that decides this axis is upstream of it and still cannot see it, so
  narrowing the value axis by direction is a separate change this release does not make.

  **This changes emitted documents and all three generated SDKs.** Every slice, map, and interface
  field gains `"null"` in its document type and `| None` / `| null` in generated Python and
  TypeScript models — nullability comes from the declared type alone, so this reaches the field
  whether it carries `,omitempty`, `,omitzero`, or no option at all. The Go SDK is unchanged by that
  half, since a nil slice already round-trips `null`. Bare pointer fields and ineffectively-tagged
  struct/`time.Time` fields stop being optional everywhere, which does reach the Go SDK: `*T
  json:"k"` now emits `json:"k"` where it previously emitted `json:"k,omitempty"`. All of these are
  corrections, but a client generated from the new document accepts responses the old one rejected
  and requires keys the old one did not, so review the regenerated output before publishing.

  The document and the SDKs used to answer "must this field be present?" from different axes
  (`required` from `binding`/`validate`, presence from the `json` tag). That was a
  request-versus-response direction question rather than one about what the marshaller writes, and
  the entry below answers it.

- **A response schema's `required` array is no longer derived from request validation tags.**
  `required` was always the set of fields carrying a `binding:`/`validate:` `required` rule — a fact
  about what the server rejects a *request* for lacking. Nothing in a validation tag describes a
  response, so on a response schema that array carried almost no information: in this repo's own
  fixture, `ListGoalsOutput` published no `required` at all, though three of its four keys are
  written on every response and only `nextCursor` is genuinely omittable. The answer was already on
  the graph one field over — the presence axis the entry above made exact — and unused.

  `required` is now answered from the direction the schema is reached from. The lowering walks the
  graph from each operation's request body and parameters on one side and its response bodies on the
  other, following `$ref`s so a nested type is on whichever side the type carrying it is on:

  - reached from **requests only** → the validation rules, unchanged;
  - reached from **responses only** → every field the serializer writes unconditionally;
  - reached from **both** → only the fields that satisfy both, because one component has to describe
    both payloads and can promise only what holds in each;
  - reached from **no operation** → the validation rules, there being no position to read it from.

  This is one answer per position, not a preference between two candidates, so there is no setting
  for it and no precedence to configure. A struct shared between a request body and a response body
  — `Publisher` in `examples/bookstore`, reached from `Book` and from `CreateBookRequest` — gets the
  narrower answer; splitting it into a type per direction is what makes both questions separately
  answerable.

  **This changes emitted documents for Go sources.** Response schemas gain the keys they always
  contain (`GoalResponse` gains `analyticsQuery` and `createdAt`; `ListGoalsOutput` gains `goals`,
  `pageSize`, and `total`), and a response field that carried a stray `binding:"required"` next to an
  omission option leaves the array — the case where the document demanded a key the SDKs let you
  omit. Python, TypeScript, and OpenAPI-imported sources state presence once and record it on both
  axes, so their documents are byte-identical either way. Generated SDKs are untouched by this
  entry — they read the presence axis, which has not moved here; the entry below moves them onto the
  same walk.

- **`ApiOverrides::force_required` / `force_optional` now state presence instead of correcting one
  axis of it.** Both wrote the graph's `required` field and nothing else. That was already half a
  correction — generated models read the presence axis, so no Go, Python, or TypeScript model had
  ever seen either override, against `ApiOverrides`' own promise that "OpenAPI and every SDK target
  read the same corrected API facts". The entry above would have made it less than half:
  on a schema reached only from responses the document reads the presence axis too, so both
  overrides would have become silent no-ops there — `force_required("Book", "subtitle")` against
  `examples/bookstore`, where `Book` is only ever a response body, would have left `Book.required`
  untouched and reported success.

  Each override now states the fact outright — `force_required` means "this key is always present",
  `force_optional` means "this key may be absent" — and writes both axes, which is how every non-Go
  source already records presence. One statement, the same answer in every direction and in every
  artifact, with nothing left to be dropped on the side that was not written.

  **This changes generated SDKs for pipelines that use either override.** A `force_optional` field
  becomes omittable in the generated models (`,omitempty` in Go, `?` in TypeScript, a default in
  Python) and a `force_required` field stops being omittable. The one model-adjacent surface that
  already read both axes — a TypeScript multipart body's inline part type — is unchanged in meaning,
  since the two axes now agree by construction. Emitted documents change only for schemas reached
  from responses, where the overrides now take effect rather than being discarded.

- **A generated request model no longer lets a caller omit a key the server rejects the request for
  lacking.** `GoSdk`, `PySdk`, and `TsSdk` each read the presence axis unconditionally, so a request
  DTO written the ordinary Go way — a field tagged `json:"name,omitempty"` alongside
  `binding:"required"` — emitted `json:"name,omitempty"`, `name: Optional[str] = None`, and
  `name?: string`. The document said the key was required and every SDK said it was not; in Go the
  caller did not even have to try, since setting the field to its zero value explicitly still sent
  nothing. This is the mirror of the entry above: that one was the document being right for requests
  and wrong for responses, this one is the SDK being right for responses and wrong for requests, and
  both came of answering a directional question with a non-directional fact.

  Models now read the same walk the document reads, which moved out of the lowering so there is one
  implementation of it rather than two:

  - a schema reached from **requests only** → the validation rules. An omission option governs
    marshalling and a server unmarshals a request DTO rather than marshalling one, so the tag
    describes nothing about what a client may leave out; the `binding:`/`validate:` rules state
    exactly what the server demands, and they are the only fact in the source that does.
  - a schema reached from **responses only, from both, or from no operation** → the presence axis,
    unchanged. There the model is, or may be, the decode side, and demanding a key the serializer may
    drop fails on a payload the server is entitled to send.

  The **both** arm is a deliberate choice rather than the document's rule carried over. A document
  publishes the weakest true claim, which is always safe; a model *behaves*, and its optionality is a
  permission on the way out and a tolerance on the way in, so weakest is not safest. Where one type
  carries both contracts and a field is validated *and* omittable, no marking is safe, and the model
  keeps the response answer: the residual failure is then a request the caller can see rejected and
  fix by passing the value, rather than a legal response the SDK cannot decode — the over-required
  response model the presence-axis entry above exists to prevent. Applying the document's
  intersection instead would also have marked optional every field of a both-ways type that carries
  no validation rule at all, which is most of them.

  **In Go the direction may only take an omission option away, never add one.** `?:` and `= None` say
  "the caller may leave this key out" and nothing else, so they read the direction straight.
  `encoding/json` has no such spelling: `,omitempty` says "drop this key when the value is the zero
  value", which only coincides with may-omit where the source already chose it. Writing it where the
  source did not would cost a caller `"price": 0` and `"tags": []` without buying absence — Go needs a
  pointer for that, and gnr8 spends pointers on the nullable axis — and on a struct, a `time.Time`, or
  a non-zero-length array it does nothing at all, which is the tag gnr8 reads in user source as
  `schema.omit_option.ineffective`. So the Go tag omits what the source's own tag omits, narrowed by
  the direction: a `binding:"required"` field tagged `,omitempty` loses the option, and nothing gains
  one.

  **This changes generated SDKs for Go sources**, in one direction for `GoSdk` and both for the other
  two. A validated field carrying an omission option stops being omittable everywhere — a compile
  error for a Python or TypeScript caller who was omitting it, where the call it replaces was a 4xx.
  For `PySdk` and `TsSdk` a request-only field that carries no validation rule additionally becomes
  omittable, matching what the document already published; `GoSdk` leaves those alone for the reason
  above, so a request-only schema's Go model is exactly what it was and its Python and TypeScript
  twins are laxer than before. One shape needs a closer look before publishing:
  `PySdk::dataclasses()` orders defaulted fields last, so a field changing sides moves in the
  constructor's positional order; keyword construction is unaffected. FastAPI, Flask, NestJS, and
  OpenAPI-imported sources state presence once, so their SDKs are byte-identical either way — as is
  every artifact committed in this repository, whose fixtures and examples contain no field carrying
  both a validation rule and an omission option.

### Breaking

`TsSdk` generation now fails for a map query parameter that carries an enum rule. A TypeScript query
parameter has a defined wire encoding only for scalars and one-dimensional scalar arrays, so `TsSdk`
has always rejected a map-shaped one. The enum used to replace the parameter's whole schema, leaving a
scalar that slipped past that check and emitted a `string` parameter for an API that takes a map; the
corrected map reaches the check and raises `SdkGen`. The client was wrong before rather than right,
but the failure is new and there is nothing to fall back on — a map query parameter has no TypeScript
encoding at all, so the parameter's shape has to change. `GoSdk` (`map[string]string`) and `PySdk`
(`dict[str, Literal[…]]`) are unaffected.

## 0.5.3 — 2026-08-18

### Fixed

- **Go validation rules that apply *inside* a collection no longer bind the field.** The Go
  extractor read a `binding:`/`validate:` tag as a flat token list, so everything after a `dive`
  — or between `keys` and `endkeys` — was attributed to the field itself. A field tagged
  `binding:"omitempty,dive,keys,required,endkeys,required"` was published as a required property
  even though the tag only forbids empty map keys and values, and a per-element `min`/`max`
  behind a `dive` was offered to the container's constraints. The same blind spot made a bound
  query, header, or form parameter required when only its entries were. Schema fields,
  constraints, and request parameters now read tags through one scope-aware tokenizer
  (`goextract/internal/tags`), so they cannot answer the question differently. `keys` and
  `endkeys` are recognized as scope markers rather than parsed as constraints, which also
  removes the spurious `schema.metadata.unresolved` warnings they produced.

  Scope decides where a rule applies; it does not decide whether gnr8 reports one it cannot
  read. A rule gnr8 lowers is dropped in silence when it belongs to an element the graph has
  nowhere to carry, but an unrecognized rule such as `validate:"dive,email"` — or a recognized
  one whose value is missing or malformed, such as `validate:"dive,gte=abc"` — still raises
  `schema.metadata.unresolved`, the same diagnostic each has always raised without the `dive`.

  **This changes emitted documents.** A field whose only `required` sits behind a `dive` leaves
  the schema's `required` array, and a parameter of that shape stops being a required parameter.
  Both are corrections — the tag never said what gnr8 read it to say — but a client generated
  from the new document will accept requests the old one rejected, so review the regenerated
  document before publishing. The affected fields are the ones whose only `required` sits behind
  a `dive` or between `keys` and `endkeys`.

## 0.5.2 — 2026-08-17

### Fixed

- **Go fields tagged `json:",omitzero"` are now source-optional.** The Go extractor previously
  recognized only `omitempty`, so SDK targets could require JSON keys that `encoding/json`
  intentionally omits. `omitzero` now carries the same key-presence meaning while remaining
  independent from nullability.

## 0.5.1 — 2026-08-16

### Fixed

- **`gnr8 check` no longer reports false drift from a warm project cache.** The Go source-analysis
  cache keyed only on the configured input directory, but `go/packages` type-checks the input
  packages together with everything they import — a type defined in a sibling package reaches the
  extracted schemas. An edit to such a package left the key unchanged, so a restored cache answered
  with a stale graph and `check` reported drift against artifacts that were in fact up to date. The
  key now covers the whole enclosing Go module (the nearest `go.mod` at or above the input dir,
  resolved no higher than the project root), plus the input dir itself, the goextract sidecar hash,
  and the Go toolchain identity — `go/packages` type-checks with whatever `go` is on PATH, so the
  selected toolchain decides the stdlib type information and the build constraints that pick which
  files compile. When the module root sits above the project root, a Go workspace (`go.work` /
  `GOWORK`) puts other modules in scope, or the module tree cannot be enumerated exactly, there is no
  cache at all — slower, never wrong. Projects in those shapes will see `check` and `generate` re-run
  Go extraction every time.
- **A restored cache entry can no longer decide a verdict.** Each stored analysis now records the key
  it was computed under. An entry whose recording does not match the current run is discarded and the
  analysis is recomputed, so a cache directory restored from another commit only ever costs time.
- **`gnr8 check -v` now prints the stale and drifted paths** its failure message promises. They
  previously appeared only at `-vv`, which left a failing CI gate with a count and no paths.

### Changed

- The **`gnr8 check` action** now honors a repository-root `rust-toolchain.toml` (or `rust-toolchain`)
  pin by default, so CI compiles the `.gnr8` crate with the same `rustc` as developer machines. The
  new `rust-toolchain: auto` default resolves the pin and uses `stable` when there is none; passing
  any other value overrides the repository pin as before.
- The action's cache `restore-keys` no longer include a prefix-only fallback. Every fallback keeps the
  `.gnr8` crate hash, so a restored entry cannot come from an unrelated pipeline crate.

## 0.5.0 — 2026-08-10

### Added

**Operation prose from handler doc comments.** `summary` and `description` are now read from the
routed handler's own documentation comment — a Go doc comment, a Python docstring, or a TypeScript
JSDoc leading description — as plain prose. The first sentence becomes the `summary`; the remainder
becomes the `description`. The same rule applies in all three languages.

Adding an endpoint no longer requires a `.gnr8/` edit to document it.

- There is **no directive syntax, no marker prefix, and no key/value grammar** inside the comment —
  not `@Summary`, not `gnr8:summary`, not anything. A comment adds words and nothing else; method,
  path, params, body, responses, status codes, tags, security, and operationId remain code-inferred
  and a comment can neither state nor override them.
- Only **routed** handlers are read, so an internal helper's doc comment cannot reach the API surface.
- Go strips a leading `funcName ` and capitalizes the remainder, matching Go's own doc convention.
  TypeScript reads the JSDoc leading description only, so JSDoc **tags are excluded by the compiler**
  and an `@openapi`/`@param` block is invisible to gnr8.
- The prose reaches the OpenAPI document **and** the generated SDKs: Go method comments, Python
  docstrings, and TypeScript JSDoc. An IDE now shows the same words as the spec.
- New opt-in transform **`RequireOperationDocs`** fails generation when any remaining operation has
  no summary, naming its id, method, path, and handler. Off by default. It is a pipeline stage, not
  a source-level check, so place it after your own public-surface filters.

### Fixed

- The OpenAPI YAML writer emitted multi-line strings as plain scalars, putting continuation lines at
  column 0 and producing an invalid document. Multi-line values are now JSON-escaped. Latent before
  this release; multi-line operation descriptions make it reachable.
- `gnr8 generate` now reconstructs its disposable local ownership manifest after cache loss by
  adopting byte-identical emitted files without rewriting them. Divergent files remain protected and
  make generation exit non-zero instead of reporting false success. `generate`, `check`, `doctor`, and
  `watch` now use the same classification rule, and verified no-op state cannot bypass ownership.
- Ownership-manifest updates now atomically replace the prior manifest on Windows as well as Unix, so
  a second generation can publish its reconciled ownership state on every supported platform.
- `--force` now acts only on exact emitted or manifest-owned paths. It no longer recursively deletes
  unrelated files that happen to share an output directory.

### Breaking

`gnr8 generate --accept-generated-baseline` and the `baseline_adopted` JSON field were removed. No
replacement flag is needed: byte-identical output adoption is normal generation behavior, while
`--force` remains the explicit way to overwrite divergent emitted files.

The generated-SDK surface and the code-as-config API are now purely native. Everything whose
purpose was to make gnr8's output resemble another generator's is gone, permanently — see rule 0
in [`AGENTS.md`](AGENTS.md), enforced by `make invariants`.

`DocumentOperation::summary()` / `::description()` now **error** when they target an operation that
already has prose from its source (its handler's doc comment, or an imported spec). An operation's
prose has exactly one source; two ways to state one fact is the defect, and picking a winner between
them is the same defect with extra steps (rule 3). They remain the supported path for operations that
have no source prose. `OperationDocsPolicy` no longer carries `summary`/`description` — prose lives on
`Operation`, so duplication is structurally impossible rather than merely discouraged.

Removed public API (no replacement; these were compatibility surface):

- Modules `gnr8::sdk::go`, `gnr8::sdk::openapi_compat`, `gnr8::sdk::profile`, `gnr8::sdk::surface`,
  `gnr8::sdk::typescript`.
- `SdkProfile`, `SdkTypeAliases`, `SdkOperationAliases`, `OpenApiSchemaAliases`, `QueryParam`.
- Go target controls `RequiredPointerConstructorPolicy`, `QueryTimeFormat`, `GoRequestBuilderScope`,
  `GoRequestBuilderAliases`, `GoRequestBuilderOperationAliases`, `GoQuerySetterArgumentPolicy`,
  `GoExecuteCompatibility`.
- TypeScript target controls `TsModelPropertyPolicy`, `TsNullablePolicy`, `TsResponsePolicy`,
  `TsBarrelExports`.
- Builder methods `.aliases()`, `.profile()`, `.type_alias()`, `.error_model()`,
  `.schema_aliases()`, `.request_body_param_name()`, `.init_override_function()` on the SDK and
  OpenAPI targets, and `ApiOverrides::query_param()`.
- `DiagnosticCategory::Compatibility`, `runner::BUNDLE_VERSION`, the deprecated `Artifacts::write`,
  and `Pipeline::post_write`.

Migration: use `RenameOperation` / `RenameType` to choose one canonical public name,
`SdkFileLayout` / `OperationFileSplit` / `SdkPackageMetadata` for shape, `RequestParameter` +
`ParameterOverride` in place of `QueryParam`, and `Artifacts::create` / `overlay` / `rewrite` in
place of `Artifacts::write`. Preserving a previous generator's exact SDK surface is a non-goal.

Behaviour changes in generated SDKs:

- **TS: optional query positionals → single params object.** A TypeScript operation no longer
  expands its query and header parameters into a positional argument list. Path parameters stay
  positional and come first, the typed request body stays its own argument, and every other request
  parameter arrives as one exported `{OperationId}Params` object, with `RequestOptions` last. The
  params object is optional (`params?: FooParams`) when every parameter is optional and required
  (`params: FooParams`) when any one of them is. An operation with no such parameters is unchanged
  and gains no empty argument. Query wire names, styles, `explode`, and the emitted query string are
  identical; Go and Python are untouched.

  Updating call sites: pass the arguments you were passing by name instead of by position, and drop
  the `undefined` placeholders.

  ```ts
  // before
  await client.getItemsPaginated(undefined, cursor, undefined, undefined, 50);
  // after
  await client.getItemsPaginated({ cursor, pageSize: 50 });

  // before
  await client.getItem(itemId, true);
  // after
  await client.getItem(itemId, { verbose: true });
  ```

  Each params type is re-exported from the package root (`import type { GetItemsPaginatedParams }
  from "@acme/sdk"`), so a caller can name the object it builds.
- Operations whose security cannot be satisfied now fail before the request is built
  (`AuthConfigurationError` in all three languages) instead of silently sending an unauthenticated
  request. Clients that supply credentials from the transport (a signing round-tripper, an
  authenticating proxy, a request hook) opt out with `WithTransportAuth()` (Go),
  `auth_transport=True` (Python), or `authMode: "transport"` (TypeScript).
- Go no longer emits the duplicate suffix-style enum constants (`FictionGenre`); only the prefix
  form (`GenreFiction`) remains.
- **Go: a pluralized initialism keeps its capitals.** `stepUuids` emitted `StepUuids` while the
  singular `uuid` correctly emitted `UUID`. Every exported Go identifier gnr8 derives — model
  fields, `*Params` struct fields, method names — now spells the `ID`/`UUID`/`URL`/`API` families
  full caps when pluralized: `StepUUIDs`, `LabelIDs`, `SiteURLs`, `PublicAPIs`. This changes the Go
  identifier ONLY. Json tags, query wire names, path templates, and OpenAPI property names are
  untouched, and TypeScript (`stepUuids`) and Python (`step_uuids`) keep their own language-native
  spelling. Use `RenameType` / `RenameOperation` if you want a different canonical name.
- TypeScript enums are emitted as a runtime const object plus a derived type, so the name is now a
  value export rather than a type-only export.
- `204` responses are treated as bodyless.

Wire format: `Artifact::producer` is required in the artifact bundle; bundles written by older
versions no longer deserialize.

### Fixed

- A plural initialism in the MIDDLE of an identifier tokenized one letter short, so `userUUIDsList`
  split into `UUI` + `Ds` and produced `uui_ds` file stems, `UserUUIDsList`-by-accident Go names,
  and `userUuiDsList` TypeScript identifiers. The pluralizing `s` now stays with its acronym
  wherever the acronym sits, in all three languages.
- A generated TypeScript cursor-pagination generator bound the page's item list without reading it,
  so the SDK did not compile under `--noUnusedLocals`. The list is now bound only where the loop
  uses it (empty-page termination and the offset advance).
- The split-layout TypeScript SDK was not Prettier-clean: every operation body was written at the
  class-method depth even though a split operation is a module-level function, leaving each line
  two columns too far right. The Prettier gate now covers the split layout as well as the compact
  one, the way the Python gate already covered both.
- A TypeScript path parameter named `path`, `headers`, or `res` silently emitted a method that could
  not compile, because each shadows or redeclares a local the body binds. Those names now raise the
  same typed error `body` already did.
- **TypeScript SDKs were unusable in browsers.** The global `fetch` was captured unbound and then
  invoked as a method, so the receiver was the client and every call threw `Illegal invocation`.
- **Retry waits were unbounded and uninterruptible** in all three languages. Total time spent
  waiting between retries is now capped at 60s across the whole retry sequence — a longer
  `Retry-After` is honoured only up to that cap — and the wait observes cancellation in Go and
  TypeScript. Transport-error retries back off exponentially instead of reconnecting instantly.
  Note that `timeout` bounds the whole call in Go but each individual attempt in Python and
  TypeScript; each generated README now states which.
- TypeScript did not release discarded retry response bodies, holding sockets out of the pool.
- Python matched response headers case-sensitively, so a server sending `X-Request-Id` or
  `Retry-after` — both common — was silently missed. Header lookups are case-insensitive now, as
  HTTP requires. Go and TypeScript were already correct.
- The `ApiError` handed to error hooks carried no request id in Python and TypeScript, while the
  error thrown to the caller did, so one failure looked different depending on how it was observed.
- A `204` response that declared a body was silently dropped by the SDK emitters while the OpenAPI
  lowering kept it, so one graph produced two artifacts describing different contracts. The
  contradiction is now rejected with a typed error.
- The anonymous security alternative could not survive lowering: an empty group produced no rows,
  so the emitted document claimed authentication was mandatory while the SDKs treated it as
  optional.
- Optional security (`security: [{}, {Scheme: []}]`) silently sent no credentials, because the
  always-satisfiable anonymous alternative shadowed every credentialed one.
- Security alternatives were reordered alphabetically, discarding the author's preference order.
- Generated Python referenced credential attributes that were never assigned, raised
  `OverflowError` for very large `max_retries`, omitted `AuthConfigurationError` from the package
  barrel, emitted path parameters without type annotations, and tripped `RET503`.
- Generated TypeScript failed `tsc --noUnusedLocals`, `--exactOptionalPropertyTypes`, and
  `--noUncheckedIndexedAccess`; all three are now gated in CI.
- Go: the request context was cancelled before the caller could read the response body; non-string
  path parameters did not compile; multipart parts now carry real filenames.
- Go middleware is now resolved in statement order, so a `Use(...)` registered after a route no
  longer secures it retroactively, and middleware propagates through helper functions that take a
  `*gin.RouterGroup`.
- The Go extractor no longer reads the `swaggertype` struct tag; a source type's real Go type is
  the only source of truth.
- Failed subprocesses report the actionable end of their output instead of only the first line.
