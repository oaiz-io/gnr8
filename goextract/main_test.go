package main

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"go/build"
	"go/token"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"runtime"
	"strings"
	"testing"
	"time"

	"github.com/gnr8/goextract/internal/diag"
	"github.com/gnr8/goextract/internal/facts"
	"github.com/gnr8/goextract/internal/handlers"
	"github.com/gnr8/goextract/internal/load"
	"github.com/gnr8/goextract/internal/routes"
	"golang.org/x/tools/go/packages"
)

func TestParseScopesRequiresNamedFlags(t *testing.T) {
	scopes, err := parseScopes([]string{
		"--route-package",
		"./internal/http/...",
		"--schema-package",
		"./internal/dto/...",
		"--compact",
		"--include-loaded-modules",
		"--goroot",
		"/usr/local/go",
		"--gomodcache",
		"/tmp/gomodcache",
	})
	if err != nil {
		t.Fatalf("parse named scopes: %v", err)
	}
	if !reflect.DeepEqual(scopes.routePatterns, []string{"./internal/http/..."}) {
		t.Fatalf("route patterns: %+v", scopes.routePatterns)
	}
	if !reflect.DeepEqual(scopes.schemaPatterns, []string{"./internal/dto/..."}) {
		t.Fatalf("schema patterns: %+v", scopes.schemaPatterns)
	}
	if !scopes.compact {
		t.Fatal("expected --compact to set compact=true")
	}
	if !scopes.includeLoadedModules {
		t.Fatal("expected --include-loaded-modules to set includeLoadedModules=true")
	}
	if scopes.goroot != "/usr/local/go" {
		t.Fatalf("goroot: %q", scopes.goroot)
	}
	if scopes.gomodcache != "/tmp/gomodcache" {
		t.Fatalf("gomodcache: %q", scopes.gomodcache)
	}

	if _, err := parseScopes([]string{"--goroot"}); err == nil {
		t.Fatal("--goroot without directory must be rejected")
	}
	if _, err := parseScopes([]string{"--gomodcache"}); err == nil {
		t.Fatal("--gomodcache without directory must be rejected")
	}
	if _, err := parseScopes([]string{"./internal/http/..."}); err == nil {
		t.Fatal("positional package scope must be rejected")
	}
}

func TestGinContractRegressionFacts(t *testing.T) {
	dir, err := filepath.Abs("../fixtures/gin-contract-regression")
	if err != nil {
		t.Fatalf("fixture path: %v", err)
	}
	tmp, err := os.CreateTemp("", "gnr8-gin-contract-*.json")
	if err != nil {
		t.Fatalf("temp facts file: %v", err)
	}
	defer os.Remove(tmp.Name())
	defer tmp.Close()

	if err := run(dir, packageScopes{}, tmp); err != nil {
		t.Fatalf("run goextract: %v", err)
	}
	if _, err := tmp.Seek(0, 0); err != nil {
		t.Fatalf("rewind facts file: %v", err)
	}
	var doc facts.GoFacts
	if err := json.NewDecoder(tmp).Decode(&doc); err != nil {
		t.Fatalf("decode facts: %v", err)
	}
	wantDiagnostics := map[string]bool{
		"response.missing\x00GET /v1/items/raw-stream":                        true,
		"response.header.unresolved\x00GET /v1/files/{fileId}/dynamic-header": true,
		"request.parameter.unresolved\x00POST /v1/files/dynamic-upload":       true,
		"request.parameter.unresolved\x00GET /v1/items/cookie-unresolved":     true,
		"request.body.unresolved\x00POST /v1/files/dynamic-upload":            true,
		"request.body.unresolved\x00POST /v1/files/form-file/request-dynamic": true,
		"request.body.unresolved\x00POST /v1/items/raw-ambiguous":             true,
		"security.requirement.missing\x00GET /v1/items/request-observations":  true,
		// Keyed by schema and field rather than operation. The sidecar raises one for every field
		// whose null code it does not read decides; the host drops DecodedReply's, which only a
		// response reaches.
		"schema.nullability.unresolved\x00ValidatedRequest.raw":           true,
		"schema.nullability.unresolved\x00MoveFolderParent.folderId":      true,
		"schema.nullability.unresolved\x00MoveFolderRequest.note":         true,
		"schema.nullability.unresolved\x00MoveFolderRequest.parentFolder": true,
		"schema.nullability.unresolved\x00RenameFolderRequest.name":       true,
		"schema.nullability.unresolved\x00RenameFolderRequest.proof":      true,
		"schema.nullability.unresolved\x00DecodedReply.label":             true,
	}
	if len(doc.Diagnostics) != len(wantDiagnostics) {
		t.Fatalf("gin contract fixture diagnostics: got %+v", doc.Diagnostics)
	}
	for _, diagnostic := range doc.Diagnostics {
		identity := diagnostic.Operation
		if identity == "" {
			identity = diagnostic.Schema + "." + diagnostic.Subject
		}
		if !wantDiagnostics[diagnostic.Code+"\x00"+identity] {
			t.Fatalf("unexpected diagnostic: %+v", diagnostic)
		}
	}

	login := routeByHandler(t, doc, "login")
	assertResponseBodyRef(t, login, 200, "LoginResponse")

	getChild := routeByHandler(t, doc, "getChild")
	assertPathParam(t, getChild, "itemId")
	assertPathParam(t, getChild, "childId")

	update := routeByHandler(t, doc, "updateItem")
	if update.Method != "PATCH" {
		t.Fatalf("updateItem method: want PATCH got %s", update.Method)
	}

	assertBodylessStatus(t, routeByHandler(t, doc, "logout"), 204)
	assertBodylessStatus(t, routeByHandler(t, doc, "deleteItem"), 204)

	list := routeByHandler(t, doc, "listSavedViews")
	if list.Responses[0].Body == nil || list.Responses[0].Body.RefID != "__synthetic.ListSavedViews200Response" {
		t.Fatalf("listSavedViews response should use synthetic array schema, got %+v", list.Responses)
	}
	if schemaByID(t, doc, "__synthetic.ListSavedViews200Response").Body.Type != facts.TypeArray {
		t.Fatalf("listSavedViews synthetic schema should be array")
	}

	job := routeByHandler(t, doc, "createJob")
	if job.Responses[0].Body == nil || job.Responses[0].Body.RefID == "github.com/gin-gonic/gin.H" {
		t.Fatalf("createJob must not reference gin.H, got %+v", job.Responses)
	}
	if schemaByID(t, doc, "__synthetic.CreateJob202Response").Body.Type != facts.TypeObject {
		t.Fatalf("createJob synthetic schema should be object")
	}

	download := routeByHandler(t, doc, "downloadFile")
	if download.Responses[0].BodyKind != "binary" || download.Responses[0].ContentType != "application/octet-stream" {
		t.Fatalf("downloadFile should be binary octet-stream, got %+v", download.Responses)
	}
	stream := routeByHandler(t, doc, "streamFile")
	if stream.Responses[0].BodyKind != "binary" || stream.Responses[0].ContentType != "application/pdf" {
		t.Fatalf("streamFile should be binary application/pdf, got %+v", stream.Responses)
	}
	reader := routeByHandler(t, doc, "readFile")
	if reader.Responses[0].BodyKind != "binary" || reader.Responses[0].ContentType != "application/pdf" {
		t.Fatalf("readFile should be binary application/pdf, got %+v", reader.Responses)
	}
	for _, name := range []string{"Content-Disposition", "Content-Length", "Content-Type", "X-Session-ID"} {
		assertResponseHeader(t, reader, 200, name)
		assertNoResponseHeader(t, reader, 404, name)
	}
	dynamicHeader := routeByHandler(t, doc, "dynamicHeaderFile")
	assertBodylessStatus(t, dynamicHeader, 204)
	for _, response := range dynamicHeader.Responses {
		if len(response.Headers) != 0 {
			t.Fatalf("a dynamic response header name must be diagnosed, never guessed: %+v", response.Headers)
		}
	}
	redirect := routeByHandler(t, doc, "redirectFile")
	assertBodylessStatus(t, redirect, 307)
	assertResponseHeader(t, redirect, 307, "Location")
	assertResponseHeader(t, redirect, 307, "X-Session-ID")
	// The same handler mutates a REQUEST header. Only what it sends is a response fact.
	assertNoResponseHeader(t, redirect, 307, "X-Forwarded-Trace")
	helperRedirect := routeByHandler(t, doc, "helperRedirectFile")
	assertBodylessStatus(t, helperRedirect, 302)
	assertResponseHeader(t, helperRedirect, 302, "Location")

	upload := routeByHandler(t, doc, "uploadFile")
	if upload.RequestBody == nil || upload.RequestBody.RefID != "CreateUploadRequest" || upload.RequestBodyContentType != "application/json" {
		t.Fatalf("upload JSON request body mismatch: %+v", upload)
	}
	if len(upload.RequestBodyVariants) != 1 || upload.RequestBodyVariants[0].ContentType != "multipart/form-data" {
		t.Fatalf("upload multipart request variant mismatch: %+v", upload.RequestBodyVariants)
	}
	uploadForm := schemaByID(t, doc, upload.RequestBodyVariants[0].Body.RefID)
	encodedUploadFields, err := json.Marshal(uploadForm.Body.Of)
	if err != nil {
		t.Fatalf("encode upload multipart schema: %v", err)
	}
	var uploadFields []facts.FieldFact
	if err := json.Unmarshal(encodedUploadFields, &uploadFields); err != nil {
		t.Fatalf("upload multipart schema should be an object: %+v", uploadForm)
	}
	fieldByName := map[string]facts.FieldFact{}
	for _, field := range uploadFields {
		fieldByName[field.JSONName] = field
	}
	if fieldByName["request"].Schema.Type != facts.TypePrimitive || !fieldByName["request"].ValidatorRequiresPresence {
		t.Fatalf("upload JSON string part mismatch: %+v", fieldByName["request"])
	}
	files := fieldByName["files"]
	filesSchema, err := json.Marshal(files.Schema)
	if err != nil {
		t.Fatalf("encode upload file schema: %v", err)
	}
	if !jsonEqual(t, filesSchema, []byte(`{"type":"array","of":{"type":"primitive","of":{"prim":"bytes"}}}`)) || files.ValidatorRequiresPresence {
		t.Fatalf("upload repeated file parts mismatch: %+v", files)
	}
	updateUpload := routeByHandler(t, doc, "updateUploadFile")
	if updateUpload.RequestBody == nil || updateUpload.RequestBody.RefID != "UpdateItemRequest" ||
		len(updateUpload.RequestBodyVariants) != 1 ||
		updateUpload.RequestBodyVariants[0].ContentType != "multipart/form-data" {
		t.Fatalf("second generic upload instantiation mismatch: %+v", updateUpload)
	}
	contextFormFile := routeByHandler(t, doc, "contextFormFile")
	requestFormFile := routeByHandler(t, doc, "requestFormFile")
	contextFields := multipartRequestFields(t, doc, contextFormFile)
	requestFields := multipartRequestFields(t, doc, requestFormFile)
	if !reflect.DeepEqual(contextFields, requestFields) {
		t.Fatalf("Gin and net/http FormFile access must produce the same fields: gin=%+v request=%+v", contextFields, requestFields)
	}
	if field := requestFields["asset"]; primName(field.Schema) != facts.PrimBytes || !field.ValidatorRequiresPresence {
		t.Fatalf("Request.FormFile asset should be required bytes under its exact source name: %+v", field)
	}
	requestFiles := routeByHandler(t, doc, "requestFormFiles")
	requestFileFields := multipartRequestFields(t, doc, requestFiles)
	for _, name := range []string{"primaryImage", "supportingDocument"} {
		field := requestFileFields[name]
		if primName(field.Schema) != facts.PrimBytes || !field.ValidatorRequiresPresence {
			t.Fatalf("Request.FormFile %s should be required bytes: %+v", name, field)
		}
	}
	if field := requestFileFields["caption"]; primName(field.Schema) != facts.PrimString || field.ValidatorRequiresPresence {
		t.Fatalf("manual form fields must compose with Request.FormFile: %+v", requestFileFields)
	}
	assertPathParam(t, requestFiles, "collectionId")
	assertRequestParam(t, requestFiles, "header", "X-Upload-Trace", false)
	dynamicRequestFile := routeByHandler(t, doc, "dynamicRequestFormFile")
	if dynamicRequestFile.RequestBody != nil {
		t.Fatalf("a dynamic Request.FormFile name must be diagnosed without inventing a body: %+v", dynamicRequestFile)
	}
	events := routeByHandler(t, doc, "itemEvents")
	if events.Responses[0].BodyKind != "sse" || events.Responses[0].ContentType != "text/event-stream" {
		t.Fatalf("itemEvents should be SSE text/event-stream, got %+v", events.Responses)
	}
	rawStream := routeByHandler(t, doc, "rawStream")
	if len(rawStream.Responses) != 0 {
		t.Fatalf("rawStream should not be classified as SSE, got %+v", rawStream.Responses)
	}

	search := routeByHandler(t, doc, "searchItems")
	assertQueryParam(t, search, "q", false, `{"type":"primitive","of":{"prim":"string"}}`, "")
	assertQueryParam(t, search, "limit", false, `{"type":"primitive","of":{"prim":"int","bits":64,"signed":true}}`, "")
	assertQueryParam(t, search, "trimmedLimit", false, `{"type":"primitive","of":{"prim":"int","bits":64,"signed":true}}`, "")
	assertQueryParam(t, search, "wrappedLimit", false, `{"type":"primitive","of":{"prim":"int","bits":64,"signed":true}}`, "")
	assertQueryParamDefault(t, search, "sort", false, `{"type":"primitive","of":{"prim":"string"}}`, "string", "asc")
	assertQueryParamDefault(t, search, "cursor", false, `{"type":"primitive","of":{"prim":"string"}}`, "string", "first")
	assertQueryParam(t, search, "token", false, `{"type":"primitive","of":{"prim":"string"}}`, "")
	assertQueryParam(t, search, "offset", false, `{"type":"primitive","of":{"prim":"int","bits":64,"signed":false}}`, "")
	assertQueryParam(t, search, "page", true, `{"type":"primitive","of":{"prim":"int","bits":64,"signed":false}}`, "")

	queryRequired := routeByHandler(t, doc, "queryRequired")
	assertQueryParam(t, queryRequired, "term", true, `{"type":"primitive","of":{"prim":"string"}}`, "")
	queryOptional := routeByHandler(t, doc, "queryOptional")
	assertQueryParam(t, queryOptional, "view", false, `{"type":"primitive","of":{"prim":"string"}}`, "")

	observations := routeByHandler(t, doc, "requestObservations")
	assertRequestParam(t, observations, "header", "X-Observed", false)
	assertRequestParam(t, observations, "header", "X-Helper-Observed", false)
	assertRequestParam(t, observations, "header", "X-Required", true)
	assertRequestParam(t, observations, "cookie", "observed-cookie", false)
	assertRequestParam(t, observations, "cookie", "required-cookie", true)
	for _, param := range observations.Params {
		if param.Location == "header" && param.Name == "Authorization" {
			t.Fatalf("Authorization must be represented by security configuration, not an ordinary parameter: %+v", observations.Params)
		}
	}

	attendance := routeByHandler(t, doc, "attendance")
	assertQueryParam(t, attendance, "startDate", true, `{"type":"well_known","of":"date_time"}`, "")
	assertQueryParam(t, attendance, "days", false, `{"type":"primitive","of":{"prim":"int","bits":64,"signed":true}}`, "5")

	markRead := routeByHandler(t, doc, "markRead")
	if markRead.RequestBody == nil || markRead.RequestBodyRequired {
		t.Fatalf("markRead should have an optional request body, got body=%+v required=%v", markRead.RequestBody, markRead.RequestBodyRequired)
	}
	headerRead := routeByHandler(t, doc, "headerRead")
	if headerRead.RequestBody == nil || headerRead.RequestBodyRequired {
		t.Fatalf("headerRead should have an optional request body from direct Content-Length header guard, got body=%+v required=%v", headerRead.RequestBody, headerRead.RequestBodyRequired)
	}
	combinedHeaderRead := routeByHandler(t, doc, "combinedHeaderRead")
	if combinedHeaderRead.RequestBody == nil || !combinedHeaderRead.RequestBodyRequired {
		t.Fatalf("combinedHeaderRead should keep its request body required because another header can trigger binding, got body=%+v required=%v", combinedHeaderRead.RequestBody, combinedHeaderRead.RequestBodyRequired)
	}
	forceRead := routeByHandler(t, doc, "forceRead")
	if forceRead.RequestBody == nil || !forceRead.RequestBodyRequired {
		t.Fatalf("forceRead should keep its request body required because the OR guard can bind without a body, got body=%+v required=%v", forceRead.RequestBody, forceRead.RequestBodyRequired)
	}
	mixedRead := routeByHandler(t, doc, "mixedRead")
	if mixedRead.RequestBody == nil || !mixedRead.RequestBodyRequired {
		t.Fatalf("mixedRead should keep its request body required because not all binds are guarded, got body=%+v required=%v", mixedRead.RequestBody, mixedRead.RequestBodyRequired)
	}
	unrelatedLengthRead := routeByHandler(t, doc, "unrelatedLengthRead")
	if unrelatedLengthRead.RequestBody == nil || !unrelatedLengthRead.RequestBodyRequired {
		t.Fatalf("unrelatedLengthRead should keep its request body required because unrelated ContentLength is not a Gin request body guard, got body=%+v required=%v", unrelatedLengthRead.RequestBody, unrelatedLengthRead.RequestBodyRequired)
	}
}

func TestBuildRoutesKeepsRequiredBodyDefaultForMissingHandler(t *testing.T) {
	analyzer := handlers.NewAnalyzer(&load.Result{Fset: token.NewFileSet()}, "", diag.New())
	routeFacts, _ := buildRoutes(
		analyzer,
		[]routes.Route{
			{
				Method:  "GET",
				Path:    "/missing",
				Handler: "missingHandler",
				Span: facts.SourceSpan{
					File:      "routes.go",
					StartLine: 1,
					EndLine:   1,
				},
			},
		},
		diag.New(),
	)
	if len(routeFacts) != 1 {
		t.Fatalf("expected one route fact, got %d", len(routeFacts))
	}
	if !routeFacts[0].RequestBodyRequired {
		t.Fatalf("missing handler should preserve request_body_required default true, got %+v", routeFacts[0])
	}
}

// A loader error names the stage that produced it, so a reader can tell an environment
// failure (the go command could not describe the package) from the package's own source.
func TestAddLoadDiagnosticsNamesTheLoaderStage(t *testing.T) {
	diags := diag.New()
	addLoadDiagnostics(&load.Result{
		Errors: []load.LoadError{
			{Pkg: "example.com/app", Pos: "/tmp/app/main.go:1:1", Msg: "boom", Kind: "type"},
			{Pkg: "example.com/dep", Pos: "", Msg: "no go files", Kind: "list"},
		},
	}, diags)

	items := diags.Items()
	if len(items) != 2 {
		t.Fatalf("expected two diagnostics, got %d", len(items))
	}
	if items[0].Message != "go/packages type error: boom" {
		t.Fatalf("type-stage message: %q", items[0].Message)
	}
	if items[0].File != "/tmp/app/main.go" || items[0].Line != 1 {
		t.Fatalf("type-stage location: %q:%d", items[0].File, items[0].Line)
	}
	if items[1].Message != "go/packages list error: no go files" {
		t.Fatalf("list-stage message: %q", items[1].Message)
	}
	for _, item := range items {
		if item.Code != "source.load.failed" || item.Severity != "ERROR" {
			t.Fatalf("load failures keep their stable identity: %+v", item)
		}
	}
}

// The facts document names the toolchain the sidecar was BUILT with. The host compares it
// against the toolchain the analyzed module selects, because go/types admits only the
// language version the application was built with.
func TestRunReportsTheToolchainTheExtractorWasBuiltWith(t *testing.T) {
	dir, err := filepath.Abs("../fixtures/gin-contract-regression")
	if err != nil {
		t.Fatalf("fixture path: %v", err)
	}
	tmp, err := os.CreateTemp("", "gnr8-extractor-toolchain-*.json")
	if err != nil {
		t.Fatalf("temp facts file: %v", err)
	}
	defer os.Remove(tmp.Name())
	defer tmp.Close()

	if err := run(dir, packageScopes{}, tmp); err != nil {
		t.Fatalf("run goextract: %v", err)
	}
	if _, err := tmp.Seek(0, 0); err != nil {
		t.Fatalf("rewind facts file: %v", err)
	}
	var doc facts.GoFacts
	if err := json.NewDecoder(tmp).Decode(&doc); err != nil {
		t.Fatalf("decode facts: %v", err)
	}
	if doc.ExtractorToolchain != runtime.Version() {
		t.Fatalf("extractor_toolchain = %q, want %q", doc.ExtractorToolchain, runtime.Version())
	}
}

func routeByHandler(t *testing.T, doc facts.GoFacts, handler string) facts.RouteFact {
	t.Helper()
	for _, route := range doc.Routes {
		if route.Handler == handler {
			return route
		}
	}
	t.Fatalf("missing route for handler %s", handler)
	return facts.RouteFact{}
}

func schemaByID(t *testing.T, doc facts.GoFacts, id string) facts.SchemaFact {
	t.Helper()
	for _, schema := range doc.Schemas {
		if schema.ID == id {
			return schema
		}
	}
	t.Fatalf("missing schema %s", id)
	return facts.SchemaFact{}
}

func multipartRequestFields(t *testing.T, doc facts.GoFacts, route facts.RouteFact) map[string]facts.FieldFact {
	t.Helper()
	if route.RequestBody == nil || route.RequestBodyContentType != "multipart/form-data" || !route.RequestBodyRequired {
		t.Fatalf("%s should have a required multipart request body, got %+v", route.Handler, route)
	}
	schema := schemaByID(t, doc, route.RequestBody.RefID)
	encoded, err := json.Marshal(schema.Body.Of)
	if err != nil {
		t.Fatalf("encode %s multipart fields: %v", route.Handler, err)
	}
	var fields []facts.FieldFact
	if err := json.Unmarshal(encoded, &fields); err != nil {
		t.Fatalf("%s multipart schema should be an object: %+v", route.Handler, schema)
	}
	byName := make(map[string]facts.FieldFact, len(fields))
	for _, field := range fields {
		byName[field.JSONName] = field
	}
	return byName
}

func assertPathParam(t *testing.T, route facts.RouteFact, name string) {
	t.Helper()
	for _, param := range route.Params {
		if param.Location == "path" && param.Name == name && param.Required {
			return
		}
	}
	t.Fatalf("%s should have required path param %s, got %+v", route.Handler, name, route.Params)
}

func assertBodylessStatus(t *testing.T, route facts.RouteFact, status uint16) {
	t.Helper()
	if len(route.Responses) != 1 || route.Responses[0].Status != status || route.Responses[0].Body != nil {
		t.Fatalf("%s should have bodyless status %d, got %+v", route.Handler, status, route.Responses)
	}
}

func assertResponseBodyRef(t *testing.T, route facts.RouteFact, status uint16, refID string) {
	t.Helper()
	for _, response := range route.Responses {
		if response.Status != status {
			continue
		}
		if response.Body == nil || response.Body.RefID != refID {
			t.Fatalf("%s response %d should reference %s, got %+v", route.Handler, status, refID, response)
		}
		return
	}
	t.Fatalf("%s should have response %d, got %+v", route.Handler, status, route.Responses)
}

func assertResponseHeader(t *testing.T, route facts.RouteFact, status uint16, name string) {
	t.Helper()
	for _, response := range route.Responses {
		if response.Status != status {
			continue
		}
		for _, header := range response.Headers {
			if header.Name == name {
				return
			}
		}
		t.Fatalf("%s response %d should declare header %s, got %+v", route.Handler, status, name, response.Headers)
	}
	t.Fatalf("%s should have response %d, got %+v", route.Handler, status, route.Responses)
}

func assertNoResponseHeader(t *testing.T, route facts.RouteFact, status uint16, name string) {
	t.Helper()
	for _, response := range route.Responses {
		if response.Status != status {
			continue
		}
		for _, header := range response.Headers {
			if header.Name == name {
				t.Fatalf("%s response %d must not declare header %s, got %+v", route.Handler, status, name, response.Headers)
			}
		}
		return
	}
	t.Fatalf("%s should have response %d, got %+v", route.Handler, status, route.Responses)
}

func assertRequestParam(t *testing.T, route facts.RouteFact, location, name string, required bool) {
	t.Helper()
	for _, param := range route.Params {
		if param.Location == location && param.Name == name {
			if param.Required != required {
				t.Fatalf("%s %s %s required: got %v, want %v", route.Handler, location, name, param.Required, required)
			}
			return
		}
	}
	t.Fatalf("%s missing %s %s, got %+v", route.Handler, location, name, route.Params)
}

func assertQueryParam(t *testing.T, route facts.RouteFact, name string, required bool, schemaJSON string, defaultNumber string) {
	t.Helper()
	if defaultNumber == "" {
		assertQueryParamDefault(t, route, name, required, schemaJSON, "", nil)
		return
	}
	assertQueryParamDefault(t, route, name, required, schemaJSON, "number", defaultNumber)
}

func assertQueryParamDefault(t *testing.T, route facts.RouteFact, name string, required bool, schemaJSON string, defaultType string, defaultValue any) {
	t.Helper()
	for _, param := range route.Params {
		if param.Location != "query" || param.Name != name {
			continue
		}
		gotSchema, err := json.Marshal(param.Schema)
		if err != nil {
			t.Fatalf("%s query %s schema marshal: %v", route.Handler, name, err)
		}
		if param.Required != required || !jsonEqual(t, gotSchema, []byte(schemaJSON)) {
			t.Fatalf("%s query %s: want required=%v schema=%s, got required=%v schema=%s", route.Handler, name, required, schemaJSON, param.Required, gotSchema)
		}
		if defaultType == "" {
			if param.Default != nil {
				t.Fatalf("%s query %s should not have default, got %+v", route.Handler, name, param.Default)
			}
			return
		}
		if param.Default == nil || param.Default.Type != defaultType || param.Default.Value != defaultValue {
			t.Fatalf("%s query %s default: want %s %v, got %+v", route.Handler, name, defaultType, defaultValue, param.Default)
		}
		return
	}
	t.Fatalf("%s missing query param %s, got %+v", route.Handler, name, route.Params)
}

func jsonEqual(t *testing.T, left, right []byte) bool {
	t.Helper()
	var l, r any
	if err := json.Unmarshal(left, &l); err != nil {
		t.Fatalf("unmarshal left json: %v", err)
	}
	if err := json.Unmarshal(right, &r); err != nil {
		t.Fatalf("unmarshal right json: %v", err)
	}
	return reflect.DeepEqual(l, r)
}

func primName(ty facts.Type) string {
	if ty.Type != facts.TypePrimitive {
		return ""
	}
	switch primitive := ty.Of.(type) {
	case *facts.Prim:
		return primitive.Prim
	case map[string]any:
		name, _ := primitive["prim"].(string)
		return name
	default:
		return ""
	}
}

func TestCompactOutputMatchesPrettyAndIsDeterministic(t *testing.T) {
	fixture := filepath.Join("..", "fixtures", "goalservice")

	runRaw := func(scopes packageScopes) []byte {
		t.Helper()
		out, err := os.CreateTemp(t.TempDir(), "facts-*.json")
		if err != nil {
			t.Fatal(err)
		}
		defer out.Close()
		if err := run(fixture, scopes, out); err != nil {
			t.Fatalf("run(%+v): %v", scopes, err)
		}
		raw, err := os.ReadFile(out.Name())
		if err != nil {
			t.Fatal(err)
		}
		return raw
	}

	pretty1 := runRaw(packageScopes{})
	pretty2 := runRaw(packageScopes{})
	compact1 := runRaw(packageScopes{compact: true})
	compact2 := runRaw(packageScopes{compact: true})

	if string(pretty1) != string(pretty2) {
		t.Fatal("pretty output is not byte-identical across runs")
	}
	if string(compact1) != string(compact2) {
		t.Fatal("compact output is not byte-identical across runs")
	}
	if !jsonEqual(t, pretty1, compact1) {
		t.Fatal("compact JSON differs semantically from pretty JSON")
	}
	if len(compact1) >= len(pretty1) {
		t.Fatalf("expected compact JSON (%d bytes) to be smaller than pretty JSON (%d bytes)", len(compact1), len(pretty1))
	}
}

func TestGenericAliasBindingIsRaceFree(t *testing.T) {
	// Regression test for Go's unsynchronized lazy Alias.actual initialization inside
	// go/types.Unalias when multiple handlers bind an instantiated generic struct
	// containing a parameterized type alias (both ShouldBindQuery and ShouldBind).
	fixtureMod, err := os.ReadFile(filepath.Join("..", "fixtures", "goalservice", "go.mod"))
	if err != nil {
		t.Fatalf("read fixture go.mod: %v", err)
	}
	fixtureSum, err := os.ReadFile(filepath.Join("..", "fixtures", "goalservice", "go.sum"))
	if err != nil {
		t.Fatalf("read fixture go.sum: %v", err)
	}
	modContent := strings.Replace(string(fixtureMod), "github.com/gnr8/goalservice", "example.com/genericalias", 1)

	for _, tc := range []struct {
		name     string
		bindCall string
		method   string
	}{
		{name: "ShouldBindQuery", bindCall: "ShouldBindQuery", method: "GET"},
		{name: "ShouldBind", bindCall: "ShouldBind", method: "POST"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			dir := t.TempDir()
			if err := os.WriteFile(filepath.Join(dir, "go.mod"), []byte(modContent), 0o600); err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(filepath.Join(dir, "go.sum"), fixtureSum, 0o600); err != nil {
				t.Fatal(err)
			}
			var src strings.Builder
			src.WriteString(`package app

import (
	"net/http"
	"github.com/gin-gonic/gin"
)

type Values[T any] = []T
type Fields[T any] struct {
	X Values[T] ` + "`form:\"x\"`" + `
}
type Embedded[T any] struct{ Fields[T] }
type Query[T any] struct{ Embedded[T] }

type Resp struct {
	OK bool ` + "`json:\"ok\"`" + `
}

func Register(r *gin.Engine) {
`)
			for i := 0; i < 16; i++ {
				fmt.Fprintf(&src, "\tr.%s(\"/items-%d\", handle%d)\n", tc.method, i, i)
			}
			src.WriteString("}\n")
			for i := 0; i < 16; i++ {
				fmt.Fprintf(&src, `
func handle%d(c *gin.Context) {
	var q Query[string]
	if err := c.%s(&q); err != nil {
		return
	}
	c.JSON(http.StatusOK, Resp{OK: true})
}
`, i, tc.bindCall)
			}
			if err := os.WriteFile(filepath.Join(dir, "app.go"), []byte(src.String()), 0o600); err != nil {
				t.Fatal(err)
			}

			out, err := os.CreateTemp(t.TempDir(), "facts-*.json")
			if err != nil {
				t.Fatal(err)
			}
			defer out.Close()
			if err := run(dir, packageScopes{compact: true}, out); err != nil {
				t.Fatalf("run(%s): %v", tc.name, err)
			}
			raw, err := os.ReadFile(out.Name())
			if err != nil {
				t.Fatal(err)
			}
			var doc facts.GoFacts
			if err := json.Unmarshal(raw, &doc); err != nil {
				t.Fatalf("unmarshal: %v", err)
			}
			if len(doc.Routes) != 16 {
				t.Fatalf("expected 16 routes, got %d", len(doc.Routes))
			}
		})
	}
}

func TestIsPathUnderDir(t *testing.T) {
	root := t.TempDir()
	child := filepath.Join(root, "sub", "pkg")
	sibling := root + "2"
	dotDotPrefix := filepath.Join(root, "..notparent")
	fsRoot := string(filepath.Separator)
	if vol := filepath.VolumeName(root); vol != "" {
		fsRoot = vol + string(filepath.Separator)
	}

	if !isPathUnderDir(root, root) {
		t.Fatal("expected directory to be under itself")
	}
	if !isPathUnderDir(child, root) {
		t.Fatal("expected child to be under root")
	}
	if !isPathUnderDir(dotDotPrefix, root) {
		t.Fatal("expected ..notparent child to be under root")
	}
	if isPathUnderDir(sibling, root) {
		t.Fatal("sibling prefix must not match root")
	}
	if !isPathUnderDir(root, fsRoot) {
		t.Fatalf("expected %q to be under filesystem root %q", root, fsRoot)
	}
	if isPathUnderDir(root, "") {
		t.Fatal("empty root must return false")
	}
}

func TestLoadedModulesAreOptIn(t *testing.T) {
	dir, err := filepath.Abs("../fixtures/goalservice")
	if err != nil {
		t.Fatalf("fixture path: %v", err)
	}
	runJSON := func(scopes packageScopes) map[string]any {
		t.Helper()
		tmp, err := os.CreateTemp(t.TempDir(), "gnr8-loaded-mods-*.json")
		if err != nil {
			t.Fatalf("temp file: %v", err)
		}
		defer tmp.Close()
		if err := run(dir, scopes, tmp); err != nil {
			t.Fatalf("run(%+v): %v", scopes, err)
		}
		raw, err := os.ReadFile(tmp.Name())
		if err != nil {
			t.Fatalf("read output: %v", err)
		}
		var decoded map[string]any
		if err := json.Unmarshal(raw, &decoded); err != nil {
			t.Fatalf("unmarshal: %v", err)
		}
		return decoded
	}

	defaultDoc := runJSON(packageScopes{})
	if _, present := defaultDoc["loaded_modules"]; present {
		t.Fatalf("default standalone goextract output must omit loaded_modules, got %v", defaultDoc["loaded_modules"])
	}
	if _, present := defaultDoc["loaded_package_dirs"]; present {
		t.Fatalf("default standalone goextract output must omit loaded_package_dirs, got %v", defaultDoc["loaded_package_dirs"])
	}
	if _, present := defaultDoc["loaded_package_paths"]; present {
		t.Fatalf("default standalone goextract output must omit loaded_package_paths, got %v", defaultDoc["loaded_package_paths"])
	}

	optInDoc := runJSON(packageScopes{includeLoadedModules: true, compact: true})
	mods, ok := optInDoc["loaded_modules"].([]any)
	if !ok || len(mods) == 0 {
		t.Fatalf("expected non-empty loaded_modules when --include-loaded-modules is passed, got %#v", optInDoc["loaded_modules"])
	}
	dirs, ok := optInDoc["loaded_package_dirs"].([]any)
	if !ok || len(dirs) == 0 {
		t.Fatalf("expected non-empty loaded_package_dirs when --include-loaded-modules is passed, got %#v", optInDoc["loaded_package_dirs"])
	}
	pkgPaths, ok := optInDoc["loaded_package_paths"].([]any)
	if !ok || len(pkgPaths) == 0 {
		t.Fatalf("expected non-empty loaded_package_paths when --include-loaded-modules is passed, got %#v", optInDoc["loaded_package_paths"])
	}
}

func TestLoadedHasCgoDistinguishesStdlibFromDependencyCgo(t *testing.T) {
	gorootOut, err := exec.Command("go", "env", "GOROOT").Output()
	if err != nil {
		t.Fatalf("go env GOROOT: %v", err)
	}
	goroot := strings.TrimSpace(string(gorootOut))
	if goroot == "" {
		t.Fatalf("go env GOROOT returned empty string")
	}
	pureDir, err := filepath.Abs("../examples/bookstore")
	if err != nil {
		t.Fatalf("bookstore path: %v", err)
	}
	pureTmp, err := os.CreateTemp(t.TempDir(), "pure-cgo-*.json")
	if err != nil {
		t.Fatal(err)
	}
	defer pureTmp.Close()
	if err := run(pureDir, packageScopes{includeLoadedModules: true, compact: true, goroot: goroot}, pureTmp); err != nil {
		t.Fatalf("run pure bookstore: %v", err)
	}
	pureRaw, err := os.ReadFile(pureTmp.Name())
	if err != nil {
		t.Fatal(err)
	}
	var pureDoc facts.GoFacts
	if err := json.Unmarshal(pureRaw, &pureDoc); err != nil {
		t.Fatalf("unmarshal pure doc: %v", err)
	}
	if pureDoc.LoadedHasCgo {
		t.Fatalf("pure-Go bookstore importing net/http must report LoadedHasCgo=false")
	}

	// Build a pure-Go app importing a cgo dependency module; LoadedHasCgo must be true.
	// Establish CGO_ENABLED=1 explicitly so running `CGO_ENABLED=0 go test ./...` still exercises
	// cgo detection whenever a host C compiler is available, and skip only if none is installed.
	t.Run("cgo-dependency", func(t *testing.T) {
		ccCmd := exec.Command("go", "env", "CC")
		ccCmd.Env = append(os.Environ(), "CGO_ENABLED=1")
		ccOut, err := ccCmd.Output()
		if err != nil {
			t.Skipf("unable to query go env CC: %v", err)
		}
		ccFields := strings.Fields(string(ccOut))
		if len(ccFields) == 0 {
			t.Skip("go env CC is empty; skipping cgo dependency test")
		}
		if _, err := exec.LookPath(ccFields[0]); err != nil {
			t.Skipf("C compiler %q not available on PATH: %v", ccFields[0], err)
		}
		t.Setenv("CGO_ENABLED", "1")

		root := t.TempDir()
		depDir := filepath.Join(root, "dep")
		appDir := filepath.Join(root, "app")
		if err := os.MkdirAll(depDir, 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.MkdirAll(appDir, 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(depDir, "go.mod"), []byte("module example.org/cgodep\n\ngo 1.22\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(depDir, "dep.go"), []byte("package cgodep\n\n/*\n#define DEP_VAL 1\n*/\nimport \"C\"\n\nconst Val = int(C.DEP_VAL)\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(appDir, "go.mod"), []byte("module example.org/app\n\ngo 1.22\n\nrequire example.org/cgodep v0.0.0\n\nreplace example.org/cgodep => ../dep\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(appDir, "app.go"), []byte("package app\n\nimport \"example.org/cgodep\"\n\nvar _ = cgodep.Val\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		cgoTmp, err := os.CreateTemp(t.TempDir(), "dep-cgo-*.json")
		if err != nil {
			t.Fatal(err)
		}
		defer cgoTmp.Close()
		if err := run(appDir, packageScopes{includeLoadedModules: true, compact: true, goroot: goroot}, cgoTmp); err != nil {
			t.Fatalf("run app with cgo dep: %v", err)
		}
		cgoRaw, err := os.ReadFile(cgoTmp.Name())
		if err != nil {
			t.Fatal(err)
		}
		var cgoDoc facts.GoFacts
		if err := json.Unmarshal(cgoRaw, &cgoDoc); err != nil {
			t.Fatalf("unmarshal cgo doc: %v", err)
		}
		if !cgoDoc.LoadedHasCgo {
			t.Fatalf("app importing a cgo dependency must report LoadedHasCgo=true")
		}
	})
}

func TestLoadedHasCgoOfUnit(t *testing.T) {
	goroot := filepath.Join(t.TempDir(), "goroot")
	stdlibNet := &packages.Package{
		PkgPath:         "net",
		Dir:             filepath.Join(goroot, "src", "net"),
		GoFiles:         []string{filepath.Join(goroot, "src", "net", "net.go")},
		CompiledGoFiles: []string{"/gocache/cgo-net.go"},
		Imports:         map[string]*packages.Package{"runtime/cgo": {PkgPath: "runtime/cgo", Dir: filepath.Join(goroot, "src", "runtime", "cgo")}},
	}
	pureApp := &packages.Package{
		PkgPath:         "example.org/app",
		Dir:             "/work/app",
		GoFiles:         []string{"/work/app/app.go"},
		CompiledGoFiles: []string{"/work/app/app.go"},
		Imports:         map[string]*packages.Package{"net": stdlibNet},
	}
	if loadedHasCgoOf(goroot, &load.Result{Packages: []*packages.Package{pureApp}}) {
		t.Fatalf("pure-Go package importing GOROOT cgo stdlib must return false")
	}

	// Missing pkg.Dir must never fall back to GoFiles[0] to claim GOROOT exemption.
	unknownDir := &packages.Package{
		PkgPath:         "net",
		Dir:             "",
		GoFiles:         []string{filepath.Join(goroot, "src", "net", "net.go")},
		CompiledGoFiles: []string{"/gocache/cgo-net.go"},
	}
	if !loadedHasCgoOf(goroot, &load.Result{Packages: []*packages.Package{unknownDir}}) {
		t.Fatalf("empty pkg.Dir must be treated conservatively as non-GOROOT")
	}

	swigDep := &packages.Package{
		PkgPath:         "example.org/swigdep",
		Dir:             "/modcache/example.org/swigdep@v1.0.0",
		GoFiles:         []string{"/modcache/example.org/swigdep@v1.0.0/s.go"},
		CompiledGoFiles: []string{"/modcache/example.org/swigdep@v1.0.0/s.go"},
		OtherFiles:      []string{"/modcache/example.org/swigdep@v1.0.0/s.swigcxx"},
	}
	if !loadedHasCgoOf(goroot, &load.Result{Packages: []*packages.Package{swigDep}}) {
		t.Fatalf("non-GOROOT dependency with .swigcxx must return true")
	}
}

func TestLoadedHasAdjustedPositionsDetectsLineDirectives(t *testing.T) {
	gorootOut, err := exec.Command("go", "env", "GOROOT").Output()
	if err != nil {
		t.Fatalf("go env GOROOT: %v", err)
	}
	goroot := strings.TrimSpace(string(gorootOut))

	pureDir, err := filepath.Abs("../examples/bookstore")
	if err != nil {
		t.Fatalf("bookstore path: %v", err)
	}
	pureTmp, err := os.CreateTemp(t.TempDir(), "pure-line-*.json")
	if err != nil {
		t.Fatal(err)
	}
	defer pureTmp.Close()
	if err := run(pureDir, packageScopes{includeLoadedModules: true, compact: true, goroot: goroot}, pureTmp); err != nil {
		t.Fatalf("run pure bookstore: %v", err)
	}
	pureRaw, err := os.ReadFile(pureTmp.Name())
	if err != nil {
		t.Fatal(err)
	}
	var pureDoc facts.GoFacts
	if err := json.Unmarshal(pureRaw, &pureDoc); err != nil {
		t.Fatalf("unmarshal pure doc: %v", err)
	}
	if pureDoc.LoadedHasAdjustedPositions {
		t.Fatalf("pure-Go bookstore without //line directives must report LoadedHasAdjustedPositions=false")
	}

	// File containing a Go //line directive — even pointing to the exact same file, line, and
	// column — must report LoadedHasAdjustedPositions=true via go/token FileSet metadata.
	root := t.TempDir()
	aDir := filepath.Join(root, "a")
	if err := os.MkdirAll(aDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(aDir, "go.mod"), []byte("module example.org/lineapp\n\ngo 1.22\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(aDir, "api.go"), []byte("package lineapp\n//line ../a/api.go:3:1\ntype Item struct{ ID string `json:\"id\"` }\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	lineTmp, err := os.CreateTemp(t.TempDir(), "line-dir-*.json")
	if err != nil {
		t.Fatal(err)
	}
	defer lineTmp.Close()
	if err := run(aDir, packageScopes{includeLoadedModules: true, compact: true, goroot: goroot}, lineTmp); err != nil {
		t.Fatalf("run line-directive module: %v", err)
	}
	lineRaw, err := os.ReadFile(lineTmp.Name())
	if err != nil {
		t.Fatal(err)
	}
	var lineDoc facts.GoFacts
	if err := json.Unmarshal(lineRaw, &lineDoc); err != nil {
		t.Fatalf("unmarshal line doc: %v", err)
	}
	if !lineDoc.LoadedHasAdjustedPositions {
		t.Fatalf("module with //line directive must report LoadedHasAdjustedPositions=true")
	}
}

func TestLoadedExternalRootRelDirsOfTracksGorootAndGomodcache(t *testing.T) {
	goroot := filepath.Join(t.TempDir(), "goroot")
	modcache := filepath.Join(t.TempDir(), "modcache")
	fmtDir := filepath.Join(goroot, "src", "fmt")
	depModDir := filepath.Join(modcache, "example.org", "dep@v1.0.0")
	depSubDir := filepath.Join(depModDir, "sub")
	localDir := filepath.Join(t.TempDir(), "app")

	fmtPkg := &packages.Package{PkgPath: "fmt", Dir: fmtDir, GoFiles: []string{filepath.Join(fmtDir, "print.go")}}
	depPkg := &packages.Package{
		PkgPath: "example.org/dep/sub",
		Dir:     depSubDir,
		GoFiles: []string{filepath.Join(depSubDir, "sub.go")},
		Module:  &packages.Module{Path: "example.org/dep", Version: "v1.0.0", Dir: depModDir},
	}
	mainPkg := &packages.Package{
		PkgPath: "example.org/app",
		Dir:     localDir,
		Module:  &packages.Module{Path: "example.org/app", Main: true, Dir: localDir},
		Imports: map[string]*packages.Package{"fmt": fmtPkg, "example.org/dep/sub": depPkg},
	}

	gotGoroot, gotModcache, gotMeta := loadedExternalRootRelDirsOf(goroot, modcache, &load.Result{Packages: []*packages.Package{mainPkg}})
	if len(gotGoroot) != 1 || gotGoroot[0] != "src/fmt" {
		t.Fatalf("goroot rel dirs = %v, want [src/fmt]", gotGoroot)
	}
	wantMod := []string{"example.org/dep@v1.0.0", "example.org/dep@v1.0.0/sub"}
	if len(gotModcache) != len(wantMod) || gotModcache[0] != wantMod[0] || gotModcache[1] != wantMod[1] {
		t.Fatalf("gomodcache rel dirs = %v, want %v", gotModcache, wantMod)
	}
	wantMeta := []string{"cache/download/example.org/dep/@v/v1.0.0"}
	if len(gotMeta) != 1 || gotMeta[0] != wantMeta[0] {
		t.Fatalf("gomodcache meta = %v, want %v", gotMeta, wantMeta)
	}
	if got := escapeGoModCacheString("github.com/Azure/SDK"); got != "github.com/!azure/!s!d!k" {
		t.Fatalf("escapeGoModCacheString = %q", got)
	}
}

func TestLoadedImplicitUnsafeTrackedInPathsAndGoroot(t *testing.T) {
	goroot := filepath.Join(t.TempDir(), "goroot")
	unsafeDir := filepath.Join(goroot, "src", "unsafe")
	if err := os.MkdirAll(unsafeDir, 0o755); err != nil {
		t.Fatal(err)
	}
	localDir := filepath.Join(t.TempDir(), "app")
	mainPkg := &packages.Package{
		PkgPath: "example.org/app",
		Dir:     localDir,
		Module:  &packages.Module{Path: "example.org/app", Main: true, Dir: localDir},
	}
	res := &load.Result{Packages: []*packages.Package{mainPkg}}

	gotGoroot, _, _ := loadedExternalRootRelDirsOf(goroot, "", res)
	if len(gotGoroot) != 1 || gotGoroot[0] != "src/unsafe" {
		t.Fatalf("goroot rel dirs = %v, want [src/unsafe]", gotGoroot)
	}
	gotPaths := loadedPackagePathsOf(res)
	wantPaths := []string{"example.org/app", "unsafe"}
	if len(gotPaths) != len(wantPaths) || gotPaths[0] != wantPaths[0] || gotPaths[1] != wantPaths[1] {
		t.Fatalf("loadedPackagePathsOf = %v, want %v", gotPaths, wantPaths)
	}
}

func TestComputeExternalDepsDigestDetectsParsedHashMismatchMetaAndShadowing(t *testing.T) {
	root := t.TempDir()
	goroot := filepath.Join(root, "goroot")
	modcache := filepath.Join(root, "modcache")
	fmtDir := filepath.Join(goroot, "src", "fmt")
	depDir := filepath.Join(modcache, "example.org", "dep@v1.0.0")
	dlDir := filepath.Join(modcache, "cache", "download", "example.org", "dep", "@v")
	for _, d := range []string{fmtDir, depDir, dlDir} {
		if err := os.MkdirAll(d, 0o755); err != nil {
			t.Fatal(err)
		}
	}
	depSrc := []byte("package dep\n\ntype V string\n")
	if err := os.WriteFile(filepath.Join(fmtDir, "print.go"), []byte("package fmt\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	depFile := filepath.Join(depDir, "dep.go")
	if err := os.WriteFile(depFile, depSrc, 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dlDir, "v1.0.0.mod"), []byte("module example.org/dep\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dlDir, "v1.0.0.ziphash"), []byte("h1:test=\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	parsed := map[string][32]byte{filepath.Clean(depFile): sha256.Sum256(depSrc)}
	modBytes := []byte("module example.org/dep\n")
	zipBytes := []byte("h1:test=\n")
	integrity := &extDepsLoadIntegrity{
		parsedFileHashes: parsed,
		preLoadModMeta: map[string]preLoadMetaSnap{
			"cache/download/example.org/dep/@v/v1.0.0": {
				modState: metaFileState{kind: metaFileRegular, sum: sha256.Sum256(modBytes)},
				zipState: metaFileState{kind: metaFileRegular, sum: sha256.Sum256(zipBytes)},
			},
		},
		mustExistFiles: map[string]bool{filepath.Clean(depFile): true},
		knownListedByDir: map[string]map[string]bool{
			filepath.Clean(depDir): {"dep.go": true},
		},
	}
	d1 := computeExternalDepsDigest(
		goroot, []string{"src/fmt"},
		modcache, []string{"example.org/dep@v1.0.0"},
		[]string{"cache/download/example.org/dep/@v/v1.0.0"},
		[]string{"fmt", "localshadow"},
		[]string{"example.org/parent@v1.0.0/child"},
		integrity,
	)
	if d1 == "" {
		t.Fatal("expected non-empty baseline digest")
	}

	// Mutating dep.go after ParseFile must return "" because parsedFileHashes disagrees.
	if err := os.WriteFile(depFile, []byte("package dep\n\ntype V bool\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if got := computeExternalDepsDigest(
		goroot, []string{"src/fmt"},
		modcache, []string{"example.org/dep@v1.0.0"},
		[]string{"cache/download/example.org/dep/@v/v1.0.0"},
		[]string{"fmt", "localshadow"},
		[]string{"example.org/parent@v1.0.0/child"},
		integrity,
	); got != "" {
		t.Fatalf("parsedFileHashes mismatch must return empty digest, got %q", got)
	}

	// Deleting a parsed dependency before digesting must return "".
	if err := os.Remove(depFile); err != nil {
		t.Fatal(err)
	}
	if got := computeExternalDepsDigest(
		goroot, []string{"src/fmt"},
		modcache, []string{"example.org/dep@v1.0.0"},
		[]string{"cache/download/example.org/dep/@v/v1.0.0"},
		[]string{"fmt", "localshadow"},
		[]string{"example.org/parent@v1.0.0/child"},
		integrity,
	); got != "" {
		t.Fatalf("deleting parsed dependency must return empty digest, got %q", got)
	}
	if err := os.WriteFile(depFile, depSrc, 0o644); err != nil {
		t.Fatal(err)
	}

	// Adding an unlisted .go file to a loaded external package dir must return "".
	added := filepath.Join(depDir, "added.go")
	if err := os.WriteFile(added, []byte("package dep\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if got := computeExternalDepsDigest(
		goroot, []string{"src/fmt"},
		modcache, []string{"example.org/dep@v1.0.0"},
		[]string{"cache/download/example.org/dep/@v/v1.0.0"},
		[]string{"fmt", "localshadow"},
		[]string{"example.org/parent@v1.0.0/child"},
		integrity,
	); got != "" {
		t.Fatalf("adding unlisted .go file during load must return empty digest, got %q", got)
	}
	if err := os.Remove(added); err != nil {
		t.Fatal(err)
	}

	// Mutating .mod vs preLoadModMeta must return "".
	modFile := filepath.Join(dlDir, "v1.0.0.mod")
	if err := os.WriteFile(modFile, []byte("module example.org/dep\ngo 1.23\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if got := computeExternalDepsDigest(
		goroot, []string{"src/fmt"},
		modcache, []string{"example.org/dep@v1.0.0"},
		[]string{"cache/download/example.org/dep/@v/v1.0.0"},
		[]string{"fmt", "localshadow"},
		[]string{"example.org/parent@v1.0.0/child"},
		integrity,
	); got != "" {
		t.Fatalf("mutating .mod during load must return empty digest, got %q", got)
	}
	if err := os.WriteFile(modFile, modBytes, 0o644); err != nil {
		t.Fatal(err)
	}

	// Present .partial file must invalidate digest.
	partial := filepath.Join(dlDir, "v1.0.0.partial")
	if err := os.WriteFile(partial, nil, 0o644); err != nil {
		t.Fatal(err)
	}
	if got := computeExternalDepsDigest(
		goroot, []string{"src/fmt"},
		modcache, []string{"example.org/dep@v1.0.0"},
		[]string{"cache/download/example.org/dep/@v/v1.0.0"},
		[]string{"fmt", "localshadow"},
		[]string{"example.org/parent@v1.0.0/child"},
		integrity,
	); got != "" {
		t.Fatalf("present .partial must return empty digest, got %q", got)
	}
	if err := os.Remove(partial); err != nil {
		t.Fatal(err)
	}

	// Pre-existing empty GOROOT/src/localshadow dir vs non-empty must produce distinct digests.
	shadowDir := filepath.Join(goroot, "src", "localshadow")
	if err := os.MkdirAll(shadowDir, 0o755); err != nil {
		t.Fatal(err)
	}
	dEmpty := computeExternalDepsDigest(
		goroot, []string{"src/fmt"},
		modcache, []string{"example.org/dep@v1.0.0"},
		[]string{"cache/download/example.org/dep/@v/v1.0.0"},
		[]string{"fmt", "localshadow"},
		[]string{"example.org/parent@v1.0.0/child"},
		integrity,
	)
	if dEmpty == "" || dEmpty == d1 {
		t.Fatalf("empty shadow dir must differ from absent shadow dir: d1=%q dEmpty=%q", d1, dEmpty)
	}
	if err := os.WriteFile(filepath.Join(shadowDir, "s.go"), []byte("package localshadow\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	dFilled := computeExternalDepsDigest(
		goroot, []string{"src/fmt"},
		modcache, []string{"example.org/dep@v1.0.0"},
		[]string{"cache/download/example.org/dep/@v/v1.0.0"},
		[]string{"fmt", "localshadow"},
		[]string{"example.org/parent@v1.0.0/child"},
		integrity,
	)
	if dFilled == "" || dFilled == dEmpty {
		t.Fatalf("populating empty shadow dir must change digest: dEmpty=%q dFilled=%q", dEmpty, dFilled)
	}

	// Adding a competing package under an overlapping GOMODCACHE parent module must change digest.
	parentChild := filepath.Join(modcache, "example.org", "parent@v1.0.0", "child")
	if err := os.MkdirAll(parentChild, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(parentChild, "c.go"), []byte("package child\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	dOverlap := computeExternalDepsDigest(
		goroot, []string{"src/fmt"},
		modcache, []string{"example.org/dep@v1.0.0"},
		[]string{"cache/download/example.org/dep/@v/v1.0.0"},
		[]string{"fmt", "localshadow"},
		[]string{"example.org/parent@v1.0.0/child"},
		integrity,
	)
	if dOverlap == "" || dOverlap == dFilled {
		t.Fatalf("overlapping GOMODCACHE parent subpackage must change digest: dFilled=%q dOverlap=%q", dFilled, dOverlap)
	}
}

func TestComputeExternalDepsDigestRejectsTimestampPreservedIgnoredAndTestEdits(t *testing.T) {
	root := t.TempDir()
	goroot := filepath.Join(root, "goroot")
	modcache := filepath.Join(root, "modcache")
	depDir := filepath.Join(modcache, "example.org", "dep@v1.0.0")
	dlDir := filepath.Join(modcache, "cache", "download", "example.org", "dep", "@v")
	for _, d := range []string{filepath.Join(goroot, "src"), depDir, dlDir} {
		if err := os.MkdirAll(d, 0o755); err != nil {
			t.Fatal(err)
		}
	}
	depSrc := []byte("package dep\n\ntype V string\n")
	ignoredSrc := []byte("//go:build ignore\n\npackage dep\n\nvar _ = undefinedSym\n")
	testSrc := []byte("package dep\n")
	depFile := filepath.Join(depDir, "dep.go")
	ignoredFile := filepath.Join(depDir, "extra.go")
	testFile := filepath.Join(depDir, "dep_test.go")
	oldTime := time.Now().Add(-10 * time.Second).Truncate(time.Second)
	for path, data := range map[string][]byte{
		depFile:                            depSrc,
		ignoredFile:                        ignoredSrc,
		testFile:                           testSrc,
		filepath.Join(dlDir, "v1.0.0.mod"): []byte("module example.org/dep\n"),
	} {
		if err := os.WriteFile(path, data, 0o644); err != nil {
			t.Fatal(err)
		}
		if err := os.Chtimes(path, oldTime, oldTime); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.Chtimes(depDir, oldTime, oldTime); err != nil {
		t.Fatal(err)
	}
	if err := os.Chtimes(dlDir, oldTime, oldTime); err != nil {
		t.Fatal(err)
	}

	fakePkg := &packages.Package{
		ID:           "example.org/dep",
		Name:         "dep",
		PkgPath:      "example.org/dep",
		Dir:          depDir,
		GoFiles:      []string{depFile},
		IgnoredFiles: []string{ignoredFile},
	}
	integrity := &extDepsLoadIntegrity{
		preLoadTime:      time.Now(),
		parsedFileHashes: map[string][32]byte{filepath.Clean(depFile): sha256.Sum256(depSrc)},
		mustExistFiles: map[string]bool{
			filepath.Clean(depFile):     true,
			filepath.Clean(ignoredFile): true,
		},
		knownListedByDir: map[string]map[string]bool{
			filepath.Clean(depDir): {"dep.go": true, "extra.go": true},
		},
		buildCtx: build.Default,
		results:  []*load.Result{{Packages: []*packages.Package{fakePkg}}},
	}

	// Baseline with .mod-only (no .ziphash) must produce a valid non-empty digest.
	base := computeExternalDepsDigest(
		goroot, nil,
		modcache, []string{"example.org/dep@v1.0.0"},
		[]string{"cache/download/example.org/dep/@v/v1.0.0"},
		nil, nil, integrity,
	)
	if base == "" {
		t.Fatal("expected non-empty baseline digest for valid package with ignored and test files")
	}

	// Subcase 1: convert build-excluded file into active broken source while preserving mtime.
	if err := os.WriteFile(ignoredFile, []byte("package dep\n\nvar _ = undefinedSym\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.Chtimes(ignoredFile, oldTime, oldTime); err != nil {
		t.Fatal(err)
	}
	if got := computeExternalDepsDigest(
		goroot, nil,
		modcache, []string{"example.org/dep@v1.0.0"},
		[]string{"cache/download/example.org/dep/@v/v1.0.0"},
		nil, nil, integrity,
	); got != "" {
		t.Fatalf("timestamp-preserved ignored->active edit must decline caching, got %q", got)
	}
	if err := os.WriteFile(ignoredFile, ignoredSrc, 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.Chtimes(ignoredFile, oldTime, oldTime); err != nil {
		t.Fatal(err)
	}

	// Subcase 2: corrupt *_test.go package declaration while preserving mtime.
	if err := os.WriteFile(testFile, []byte("package wrong\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.Chtimes(testFile, oldTime, oldTime); err != nil {
		t.Fatal(err)
	}
	if got := computeExternalDepsDigest(
		goroot, nil,
		modcache, []string{"example.org/dep@v1.0.0"},
		[]string{"cache/download/example.org/dep/@v/v1.0.0"},
		nil, nil, integrity,
	); got != "" {
		t.Fatalf("timestamp-preserved test package mismatch must decline caching, got %q", got)
	}
}

func TestComputeExternalDepsDigestDetectsDeletedUnpackedGoModAndLoadedHasEmbed(t *testing.T) {
	root := t.TempDir()
	goroot := filepath.Join(root, "goroot")
	modcache := filepath.Join(root, "modcache")
	depDir := filepath.Join(modcache, "example.org", "dep@v1.0.0")
	dlDir := filepath.Join(modcache, "cache", "download", "example.org", "dep", "@v")
	for _, d := range []string{filepath.Join(goroot, "src"), depDir, dlDir} {
		if err := os.MkdirAll(d, 0o755); err != nil {
			t.Fatal(err)
		}
	}
	depSrc := []byte("package dep\n\ntype V string\n")
	unpackedModBytes := []byte("module example.org/dep\n\ngo 1.22\n")
	depFile := filepath.Join(depDir, "dep.go")
	unpackedMod := filepath.Join(depDir, "go.mod")
	oldTime := time.Now().Add(-10 * time.Second).Truncate(time.Second)
	for path, data := range map[string][]byte{
		depFile:                            depSrc,
		unpackedMod:                        unpackedModBytes,
		filepath.Join(dlDir, "v1.0.0.mod"): unpackedModBytes,
	} {
		if err := os.WriteFile(path, data, 0o644); err != nil {
			t.Fatal(err)
		}
		if err := os.Chtimes(path, oldTime, oldTime); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.Chtimes(depDir, oldTime, oldTime); err != nil {
		t.Fatal(err)
	}
	if err := os.Chtimes(dlDir, oldTime, oldTime); err != nil {
		t.Fatal(err)
	}

	fakePkg := &packages.Package{
		ID:      "example.org/dep",
		Name:    "dep",
		PkgPath: "example.org/dep",
		Dir:     depDir,
		GoFiles: []string{depFile},
		Module:  &packages.Module{Path: "example.org/dep", Version: "v1.0.0", Dir: depDir},
	}
	if loadedHasEmbedOf(&load.Result{Packages: []*packages.Package{fakePkg}}) {
		t.Fatalf("package without embed patterns or files must report loadedHasEmbedOf=false")
	}
	embedPkg := &packages.Package{
		ID:            "example.org/emb",
		Name:          "emb",
		PkgPath:       "example.org/emb",
		EmbedPatterns: []string{"*.txt"},
	}
	if !loadedHasEmbedOf(&load.Result{Packages: []*packages.Package{{Imports: map[string]*packages.Package{"example.org/emb": embedPkg}}}}) {
		t.Fatalf("transitive dependency with EmbedPatterns must report loadedHasEmbedOf=true")
	}

	integrity := &extDepsLoadIntegrity{
		preLoadTime:      time.Now(),
		parsedFileHashes: map[string][32]byte{filepath.Clean(depFile): sha256.Sum256(depSrc)},
		preLoadUnpackedMod: map[string]metaFileState{
			"example.org/dep@v1.0.0/go.mod": {kind: metaFileRegular, sum: sha256.Sum256(unpackedModBytes)},
		},
		mustExistFiles:   map[string]bool{filepath.Clean(depFile): true},
		knownListedByDir: map[string]map[string]bool{filepath.Clean(depDir): {"dep.go": true}},
		buildCtx:         build.Default,
		results:          []*load.Result{{Packages: []*packages.Package{fakePkg}}},
	}

	base := computeExternalDepsDigest(
		goroot, nil,
		modcache, []string{"example.org/dep@v1.0.0"},
		[]string{"cache/download/example.org/dep/@v/v1.0.0"},
		nil, nil, integrity,
	)
	if base == "" {
		t.Fatal("expected non-empty baseline digest with unpacked go.mod")
	}

	// Deleting previously snapshotted unpacked go.mod with restored dir mtime must decline caching.
	if err := os.Remove(unpackedMod); err != nil {
		t.Fatal(err)
	}
	if err := os.Chtimes(depDir, oldTime, oldTime); err != nil {
		t.Fatal(err)
	}
	if got := computeExternalDepsDigest(
		goroot, nil,
		modcache, []string{"example.org/dep@v1.0.0"},
		[]string{"cache/download/example.org/dep/@v/v1.0.0"},
		nil, nil, integrity,
	); got != "" {
		t.Fatalf("deleted unpacked go.mod must decline caching, got %q", got)
	}
}

func TestCollectPreLoadModuleGraphVendorWorkspaceMarkerAndReplacePrecedence(t *testing.T) {
	root := t.TempDir()
	modcache := filepath.Join(root, "modcache")

	// 1. Mismatched `## workspace` marker in a single-module vendor/modules.txt must NOT enable
	// automatic vendor mode (matching Go's setDefaultBuildMod).
	singleApp := filepath.Join(root, "single")
	if err := os.MkdirAll(filepath.Join(singleApp, "vendor"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(singleApp, "go.mod"), []byte("module example.org/single\n\ngo 1.16\n\nrequire example.org/rem v1.0.0\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(singleApp, "vendor", "modules.txt"), []byte("## workspace\n# example.org/rem v1.0.0\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	gSingle := collectPreLoadModuleGraph(singleApp, packageScopes{gomodcache: modcache, gowork: "off"})
	if gSingle.vendorMode {
		t.Fatalf("single module with `## workspace` modules.txt must NOT set vendorMode=true")
	}
	if len(gSingle.remoteModules) != 1 || gSingle.remoteModules[0].effPath != "example.org/rem" {
		t.Fatalf("expected eager remote module to be snapshotted, got %+v", gSingle.remoteModules)
	}

	// 2. Workspace exact local replace must win over a member's exact remote replace.
	wsRoot := filepath.Join(root, "ws")
	wsApp := filepath.Join(wsRoot, "app")
	wsLocal := filepath.Join(wsRoot, "local-dep")
	for _, d := range []string{wsApp, wsLocal} {
		if err := os.MkdirAll(d, 0o755); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.WriteFile(filepath.Join(wsRoot, "go.work"), []byte("go 1.22\n\nuse ./app\n\nreplace example.org/dep v1.0.0 => ./local-dep\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(wsApp, "go.mod"), []byte("module example.org/wsapp\n\ngo 1.22\n\nrequire example.org/dep v1.0.0\n\nreplace example.org/dep v1.0.0 => example.org/member-remote v1.9.0\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(wsLocal, "go.mod"), []byte("module example.org/dep\n\ngo 1.22\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	gWs := collectPreLoadModuleGraph(wsApp, packageScopes{gomodcache: modcache, gowork: filepath.Join(wsRoot, "go.work")})
	if len(gWs.remoteModules) != 0 {
		t.Fatalf("exact go.work local replace must beat member remote replace, got remoteModules=%+v", gWs.remoteModules)
	}
	if len(gWs.localReplacePaths) != 1 || gWs.localReplacePaths[0] != "example.org/dep" {
		t.Fatalf("expected example.org/dep in localReplacePaths, got %v", gWs.localReplacePaths)
	}
}

func TestZeroImportPackageMainIncludesImplicitRuntimeClosureAndLocalHashes(t *testing.T) {
	root := t.TempDir()
	appDir := filepath.Join(root, "app")
	if err := os.MkdirAll(appDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(appDir, "go.mod"), []byte("module example.org/mainonly\n\ngo 1.22\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	mainSrc := []byte("package main\n\nfunc main() {}\n")
	mainPath := filepath.Join(appDir, "main.go")
	if err := os.WriteFile(mainPath, mainSrc, 0o644); err != nil {
		t.Fatal(err)
	}
	ignSrc := []byte("//go:build ignore\n\npackage main\n\nfunc unused() {}\n")
	ignPath := filepath.Join(appDir, "ignored.go")
	if err := os.WriteFile(ignPath, ignSrc, 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(appDir, "ignored_test.go"), []byte("//go:build ignore\n\npackage main\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	gorootOut, err := exec.Command("go", "env", "GOROOT").Output()
	if err != nil {
		t.Fatalf("go env GOROOT: %v", err)
	}
	goroot := strings.TrimSpace(string(gorootOut))
	if goroot == "" {
		t.Fatalf("go env GOROOT returned empty string")
	}
	outFile, err := os.CreateTemp(root, "facts-*.json")
	if err != nil {
		t.Fatal(err)
	}
	defer outFile.Close()
	if err := run(appDir, packageScopes{
		includeLoadedModules: true,
		compact:              true,
		goroot:               goroot,
		gowork:               "off",
	}, outFile); err != nil {
		t.Fatalf("run: %v", err)
	}
	raw, err := os.ReadFile(outFile.Name())
	if err != nil {
		t.Fatal(err)
	}
	var doc facts.GoFacts
	if err := json.Unmarshal(raw, &doc); err != nil {
		t.Fatalf("unmarshal: %v", err)
	}
	if doc.LoadedExternalDepsDigest == "" {
		t.Fatalf("expected non-empty loaded_external_deps_digest for zero-import package main")
	}
	hasRuntimePath := false
	for _, p := range doc.LoadedPackagePaths {
		if p == "runtime" {
			hasRuntimePath = true
			break
		}
	}
	if !hasRuntimePath {
		t.Fatalf("expected implicit runtime in loaded_package_paths, got %v", doc.LoadedPackagePaths)
	}
	hasRuntimeDir := false
	for _, d := range doc.LoadedGorootRelDirs {
		if d == "src/runtime" {
			hasRuntimeDir = true
			break
		}
	}
	if !hasRuntimeDir {
		t.Fatalf("expected src/runtime in loaded_goroot_rel_dirs, got %v", doc.LoadedGorootRelDirs)
	}

	gotLocal := map[string]string{}
	for _, entry := range doc.LoadedParsedLocalFiles {
		gotLocal[filepath.Clean(entry.Path)] = entry.Sha256
	}
	mainSum := sha256.Sum256(mainSrc)
	ignSum := sha256.Sum256(ignSrc)
	if gotLocal[filepath.Clean(mainPath)] != hex.EncodeToString(mainSum[:]) {
		t.Fatalf("missing or mismatched main.go parsed digest: got %+v", gotLocal)
	}
	if gotLocal[filepath.Clean(ignPath)] != hex.EncodeToString(ignSum[:]) {
		t.Fatalf("missing or mismatched ignored.go verified digest: got %+v", gotLocal)
	}
	ignTestPath := filepath.Clean(filepath.Join(appDir, "ignored_test.go"))
	if _, ok := gotLocal[ignTestPath]; !ok {
		t.Fatalf("expected ignored_test.go digest to be verified in loaded_parsed_local_files: %v", gotLocal)
	}
	goModPath := filepath.Clean(filepath.Join(appDir, "go.mod"))
	if _, ok := gotLocal[goModPath]; !ok {
		t.Fatalf("expected go.mod manifest digest in loaded_parsed_local_files: %v", gotLocal)
	}
}

func TestZeroImportPackageMainTracksArmMathAndExternalLinkRuntimeCgo(t *testing.T) {
	root := t.TempDir()
	appDir := filepath.Join(root, "app")
	if err := os.MkdirAll(appDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(appDir, "go.mod"), []byte("module example.org/mainonly\n\ngo 1.22\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(appDir, "main.go"), []byte("package main\n\nfunc main() {}\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	gorootOut, err := exec.Command("go", "env", "GOROOT").Output()
	if err != nil {
		t.Fatalf("go env GOROOT: %v", err)
	}
	goroot := strings.TrimSpace(string(gorootOut))

	// 1. GOARCH=arm loads implicit `math` for soft-float.
	armOut, err := os.CreateTemp(root, "arm-*.json")
	if err != nil {
		t.Fatal(err)
	}
	defer armOut.Close()
	if err := run(appDir, packageScopes{
		includeLoadedModules: true,
		compact:              true,
		goroot:               goroot,
		hasGoRoot:            true,
		gowork:               "off",
		hasGoWork:            true,
		goos:                 "linux",
		hasGoOs:              true,
		goarch:               "arm",
		hasGoArch:            true,
		cgoEnabled:           "0",
		hasCgoEnabled:        true,
		goflags:              "",
		hasGoFlags:           true,
	}, armOut); err != nil {
		t.Fatalf("run arm: %v", err)
	}
	armRaw, err := os.ReadFile(armOut.Name())
	if err != nil {
		t.Fatal(err)
	}
	var armDoc facts.GoFacts
	if err := json.Unmarshal(armRaw, &armDoc); err != nil {
		t.Fatal(err)
	}
	if armDoc.LoadedExternalDepsDigest == "" {
		t.Fatalf("expected non-empty loaded_external_deps_digest on GOARCH=arm")
	}
	hasMath := false
	for _, d := range armDoc.LoadedGorootRelDirs {
		if d == "src/math" {
			hasMath = true
			break
		}
	}
	if !hasMath {
		t.Fatalf("expected src/math in loaded_goroot_rel_dirs on GOARCH=arm, got %v", armDoc.LoadedGorootRelDirs)
	}

	// 2. External linking loads implicit `runtime/cgo`.
	extOut, err := os.CreateTemp(root, "ext-*.json")
	if err != nil {
		t.Fatal(err)
	}
	defer extOut.Close()
	if err := run(appDir, packageScopes{
		includeLoadedModules: true,
		compact:              true,
		goroot:               goroot,
		hasGoRoot:            true,
		gowork:               "off",
		hasGoWork:            true,
		goos:                 runtime.GOOS,
		hasGoOs:              true,
		goarch:               runtime.GOARCH,
		hasGoArch:            true,
		cgoEnabled:           "1",
		hasCgoEnabled:        true,
		goflags:              "-ldflags=-linkmode=external",
		hasGoFlags:           true,
	}, extOut); err != nil {
		t.Fatalf("run extlink: %v", err)
	}
	extRaw, err := os.ReadFile(extOut.Name())
	if err != nil {
		t.Fatal(err)
	}
	var extDoc facts.GoFacts
	if err := json.Unmarshal(extRaw, &extDoc); err != nil {
		t.Fatal(err)
	}
	if extDoc.LoadedExternalDepsDigest == "" {
		t.Fatalf("expected non-empty loaded_external_deps_digest under external linking")
	}
	hasRtCgo := false
	for _, d := range extDoc.LoadedGorootRelDirs {
		if d == "src/runtime/cgo" {
			hasRtCgo = true
			break
		}
	}
	if !hasRtCgo {
		t.Fatalf("expected src/runtime/cgo in loaded_goroot_rel_dirs under external linking, got %v", extDoc.LoadedGorootRelDirs)
	}
}

func TestCollectPatternDirsPartialWildcardAndSeparateScopeVerification(t *testing.T) {
	root := t.TempDir()
	app := filepath.Join(root, "app")
	for _, sub := range []string{"pkg1", "pkg2", "other"} {
		if err := os.MkdirAll(filepath.Join(app, sub), 0o755); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.WriteFile(filepath.Join(app, "go.mod"), []byte("module example.org/app\n\ngo 1.22\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(app, "pkg1", "a.go"), []byte("package pkg1\n\ntype A struct{}\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(app, "pkg2", "b.go"), []byte("package pkg2\n\ntype B struct{}\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(app, "other", "c.go"), []byte("package other\n\ntype C struct{}\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	preGraph := collectPreLoadModuleGraph(app, packageScopes{gowork: "off", hasGoWork: true})
	relDirs := collectPatternDirs(app, []string{"./pkg..."}, preGraph)
	wantRel := []string{filepath.Join(app, "pkg1"), filepath.Join(app, "pkg2")}
	if !reflect.DeepEqual(relDirs, wantRel) {
		t.Fatalf("collectPatternDirs(./pkg...) = %v, want %v", relDirs, wantRel)
	}
	modDirs := collectPatternDirs(app, []string{"example.org/app/pkg..."}, preGraph)
	if !reflect.DeepEqual(modDirs, wantRel) {
		t.Fatalf("collectPatternDirs(example.org/app/pkg...) = %v, want %v", modDirs, wantRel)
	}

	// Verify overlapping separate route and schema scopes reject when schemaRes missed pkg2
	// even though routeRes loaded pkg2.
	gorootOut, err := exec.Command("go", "env", "GOROOT").Output()
	if err != nil {
		t.Fatal(err)
	}
	goroot := strings.TrimSpace(string(gorootOut))
	scopes := packageScopes{
		includeLoadedModules: true,
		goroot:               goroot,
		hasGoRoot:            true,
		gowork:               "off",
		hasGoWork:            true,
		routePatterns:        []string{"./pkg..."},
		schemaPatterns:       []string{"./pkg1", "./pkg2"},
	}
	effEnv := buildEffectiveGoEnv(scopes)
	buildCtx, err := load.QueryBuildContext(app, effEnv)
	if err != nil {
		t.Fatal(err)
	}
	routeRes, err := load.LoadWithEnv(app, effEnv, true, "./pkg...")
	if err != nil {
		t.Fatal(err)
	}
	// Simulate schemaRes having missed pkg2 while pkg2/b.go was temporarily deleted.
	schemaResMissingPkg2, err := load.LoadWithEnv(app, effEnv, true, "./pkg1")
	if err != nil {
		t.Fatal(err)
	}
	_, rawHashes, okMerge := mergeParsedFileHashes(routeRes, schemaResMissingPkg2)
	if !okMerge {
		t.Fatal("expected parsed hash merge ok")
	}
	if _, _, ok := collectVerifiedLocalFiles(
		app,
		goroot,
		"",
		effEnv,
		buildCtx,
		rawHashes,
		loadedPackagePathsOf([]*load.Result{routeRes, schemaResMissingPkg2}...),
		scopes,
		preGraph,
		routeRes,
		schemaResMissingPkg2,
		[]*load.Result{routeRes, schemaResMissingPkg2},
	); ok {
		t.Fatal("expected collectVerifiedLocalFiles to reject when schemaRes missed pattern-covered pkg2")
	}

	// Verify a valid non-cgo `.h` file is included in loaded_parsed_local_files and a freshly
	// added `.c` file after load causes verifyLocalPackageDir to reject.
	hPath := filepath.Join(app, "pkg1", "notes.h")
	if err := os.WriteFile(hPath, []byte("#define NOTE 1\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	fullRes, err := load.LoadWithEnv(app, effEnv, true, "./pkg...")
	if err != nil {
		t.Fatal(err)
	}
	_, rawFull, _ := mergeParsedFileHashes(fullRes)
	fullScopes := packageScopes{
		includeLoadedModules: true,
		goroot:               goroot,
		hasGoRoot:            true,
		gowork:               "off",
		hasGoWork:            true,
		routePatterns:        []string{"./pkg..."},
		schemaPatterns:       []string{"./pkg..."},
	}
	preFullGraph := collectPreLoadModuleGraph(app, fullScopes)
	files, _, ok := collectVerifiedLocalFiles(
		app,
		goroot,
		"",
		effEnv,
		buildCtx,
		rawFull,
		loadedPackagePathsOf([]*load.Result{fullRes}...),
		fullScopes,
		preFullGraph,
		fullRes,
		fullRes,
		[]*load.Result{fullRes},
	)
	if !ok {
		t.Fatal("expected valid package with notes.h to pass collectVerifiedLocalFiles")
	}
	sawH := false
	for _, entry := range files {
		if filepath.Clean(entry.Path) == filepath.Clean(hPath) {
			sawH = true
			break
		}
	}
	if !sawH {
		t.Fatalf("expected %s in loaded_parsed_local_files, got %v", hPath, files)
	}
	cPath := filepath.Join(app, "pkg1", "restored.c")
	if err := os.WriteFile(cPath, []byte("int x(void) { return 0; }\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if _, _, ok := collectVerifiedLocalFiles(
		app,
		goroot,
		"",
		effEnv,
		buildCtx,
		rawFull,
		loadedPackagePathsOf([]*load.Result{fullRes}...),
		packageScopes{
			includeLoadedModules: true,
			goroot:               goroot,
			hasGoRoot:            true,
			gowork:               "off",
			hasGoWork:            true,
			routePatterns:        []string{"./pkg..."},
			schemaPatterns:       []string{"./pkg..."},
		},
		preGraph,
		fullRes,
		fullRes,
		[]*load.Result{fullRes},
	); ok {
		t.Fatal("restored .c file after load must fail collectVerifiedLocalFiles")
	}
}

func TestExplicitEmptyGoWorkAndGoFlagsIgnoreAmbientEnv(t *testing.T) {
	root := t.TempDir()
	wsDir := filepath.Join(root, "ws")
	appDir := filepath.Join(wsDir, "app")
	if err := os.MkdirAll(appDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(wsDir, "go.work"), []byte("go 1.22\n\nuse ./app\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(appDir, "go.mod"), []byte("module example.org/app\n\ngo 1.22\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(appDir, "base.go"), []byte("package app\n\ntype Base struct { ID string `json:\"id\"` }\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(appDir, "preview.go"), []byte("//go:build preview\n\npackage app\n\ntype Preview struct { Flag bool `json:\"flag\"` }\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	t.Setenv("GOWORK", filepath.Join(wsDir, "go.work"))
	t.Setenv("GOFLAGS", "-tags=preview")

	scopes, err := parseScopes([]string{"--include-loaded-modules", "--gowork", "", "--goflags", ""})
	if err != nil {
		t.Fatalf("parseScopes empty flags: %v", err)
	}
	if scopes.gowork != "" || scopes.goflags != "" || !scopes.hasGoWork || !scopes.hasGoFlags {
		t.Fatalf("expected explicit empty scopes, got %+v", scopes)
	}
	// Empty explicit gowork/goflags must bind BOTH packages.Config.Env AND metadata to the single
	// explicit snapshot (ignoring ambient GOWORK and GOFLAGS=-tags=preview).
	g := collectPreLoadModuleGraph(appDir, scopes)
	if g.vendorMode {
		t.Fatalf("explicit empty --goflags must ignore ambient GOFLAGS")
	}
	if got := findGoWorkPath(appDir, scopes.gowork); got != "" {
		t.Fatalf("explicit empty --gowork must not discover workspace %q", got)
	}
	outFile, err := os.CreateTemp(root, "rule3-*.json")
	if err != nil {
		t.Fatal(err)
	}
	defer outFile.Close()
	if err := run(appDir, scopes, outFile); err != nil {
		t.Fatalf("run: %v", err)
	}
	raw, err := os.ReadFile(outFile.Name())
	if err != nil {
		t.Fatal(err)
	}
	var doc facts.GoFacts
	if err := json.Unmarshal(raw, &doc); err != nil {
		t.Fatal(err)
	}
	for _, s := range doc.Schemas {
		if s.Name == "Preview" {
			t.Fatalf("explicit empty --goflags must prevent ambient GOFLAGS=-tags=preview from activating Preview schema")
		}
	}
}

func TestR32OverlappingReplaceSubpackageSeparateScopesMissingGoDirectiveAndTestCollision(t *testing.T) {
	gorootOut, err := exec.Command("go", "env", "GOROOT").Output()
	if err != nil {
		t.Fatal(err)
	}
	goroot := strings.TrimSpace(string(gorootOut))

	// 1. Overlapping replacement under shadowed root: empty `core/sub` shadows `../ext` itself,
	//    NOT unshadowed `../ext/nested`; adding `core/sub/nested` shadows `../ext/nested`;
	//    adding `core/sub/go.mod` stops `core/sub` from shadowing `../ext`.
	{
		root := t.TempDir()
		core := filepath.Join(root, "core")
		ext := filepath.Join(root, "ext")
		for _, d := range []string{filepath.Join(core, "sub"), filepath.Join(ext, "nested")} {
			if err := os.MkdirAll(d, 0o755); err != nil {
				t.Fatal(err)
			}
		}
		if err := os.WriteFile(
			filepath.Join(core, "go.mod"),
			[]byte("module example.org/p\n\ngo 1.22\n\nrequire example.org/p/sub v0.0.0\n\nreplace example.org/p/sub => ../ext\n"),
			0o644,
		); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(core, "p.go"), []byte("package p\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(ext, "go.mod"), []byte("module example.org/p/sub\n\ngo 1.22\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(ext, "x.go"), []byte("package sub\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(ext, "nested", "y.go"), []byte("package nested\n"), 0o644); err != nil {
			t.Fatal(err)
		}

		preGraph := collectPreLoadModuleGraph(core, packageScopes{gowork: "off", hasGoWork: true})
		got := collectPatternDirs(core, []string{"example.org/p/..."}, preGraph)
		wantNested := filepath.Clean(filepath.Join(ext, "nested"))
		wantExt := filepath.Clean(ext)
		hasNested, hasExt := false, false
		for _, d := range got {
			if d == wantNested {
				hasNested = true
			}
			if d == wantExt {
				hasExt = true
			}
		}
		if !hasNested || hasExt {
			t.Fatalf("expected ../ext/nested covered and ../ext shadowed; got %v", got)
		}

		// Creating empty `core/sub/nested` shadows `../ext/nested` too.
		if err := os.MkdirAll(filepath.Join(core, "sub", "nested"), 0o755); err != nil {
			t.Fatal(err)
		}
		gotShadowed := collectPatternDirs(core, []string{"example.org/p/..."}, preGraph)
		for _, d := range gotShadowed {
			if d == wantNested || d == wantExt {
				t.Fatalf("expected both ../ext and ../ext/nested shadowed when core/sub/nested exists; got %v", gotShadowed)
			}
		}
		if err := os.Remove(filepath.Join(core, "sub", "nested")); err != nil {
			t.Fatal(err)
		}

		// Adding a nested `core/sub/go.mod` means `core/sub` is a separate submodule and does
		// NOT shadow `../ext` or `../ext/nested`.
		if err := os.WriteFile(filepath.Join(core, "sub", "go.mod"), []byte("module example.org/nested\n\ngo 1.22\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		gotUnshadowed := collectPatternDirs(core, []string{"example.org/p/..."}, preGraph)
		hasNested, hasExt = false, false
		for _, d := range gotUnshadowed {
			if d == wantNested {
				hasNested = true
			}
			if d == wantExt {
				hasExt = true
			}
		}
		if !hasNested || !hasExt {
			t.Fatalf("nested core/sub/go.mod must not shadow ../ext or ../ext/nested; got %v", gotUnshadowed)
		}
	}

	// 2. Separate scopes with transitive import of a symlinked package (`pkg1` imports `pkg2`):
	//    both Window A (symlink restored before verification) and Window B (still a symlink)
	//    must fail `collectVerifiedLocalFiles`.
	{
		root := t.TempDir()
		app := filepath.Join(root, "app")
		realPkg2 := filepath.Join(root, "real_pkg2")
		for _, d := range []string{filepath.Join(app, "pkg1"), realPkg2} {
			if err := os.MkdirAll(d, 0o755); err != nil {
				t.Fatal(err)
			}
		}
		if err := os.WriteFile(filepath.Join(app, "go.mod"), []byte("module example.org/app\n\ngo 1.22\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(app, "pkg1", "a.go"), []byte("package pkg1\n\nimport _ \"example.org/app/pkg2\"\n\ntype A struct{}\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		bSrc := []byte("package pkg2\n\ntype B struct{}\n")
		if err := os.WriteFile(filepath.Join(realPkg2, "b.go"), bSrc, 0o644); err != nil {
			t.Fatal(err)
		}
		pkg2Path := filepath.Join(app, "pkg2")
		if err := os.Symlink(realPkg2, pkg2Path); err != nil {
			t.Fatal(err)
		}

		scopes := packageScopes{
			includeLoadedModules: true,
			goroot:               goroot,
			hasGoRoot:            true,
			gowork:               "off",
			hasGoWork:            true,
			routePatterns:        []string{"./pkg1"},
			schemaPatterns:       []string{"./pkg..."},
		}
		effEnv := buildEffectiveGoEnv(scopes)
		buildCtx, err := load.QueryBuildContext(app, effEnv)
		if err != nil {
			t.Fatal(err)
		}
		preGraph := collectPreLoadModuleGraph(app, scopes)
		routeRes, err := load.LoadWithEnv(app, effEnv, true, "./pkg1")
		if err != nil {
			t.Fatal(err)
		}
		// schemaRes runs while pkg2 is a symlink: root packages=[pkg1], transitive imports=[pkg2].
		schemaRes, err := load.LoadWithEnv(app, effEnv, true, "./pkg...")
		if err != nil {
			t.Fatal(err)
		}
		if len(schemaRes.Packages) != 1 {
			t.Fatalf("expected symlink pkg2 to be excluded from ./pkg... roots, got %d", len(schemaRes.Packages))
		}
		_, rawHashes, okMerge := mergeParsedFileHashes(routeRes, schemaRes)
		if !okMerge {
			t.Fatal("mergeParsedFileHashes failed")
		}
		// Window B: pkg2 is still a symlink at verification time -> must decline caching.
		if _, _, ok := collectVerifiedLocalFiles(app, goroot, "", effEnv, buildCtx, rawHashes, loadedPackagePathsOf([]*load.Result{routeRes, schemaRes}...), scopes, preGraph, routeRes, schemaRes, []*load.Result{routeRes, schemaRes}); ok {
			t.Fatal("symlinked imported pkg2 must decline caching even before restoration (Window B)")
		}
		// Window A: restore pkg2 to a real directory before verification -> must decline caching.
		if err := os.Remove(pkg2Path); err != nil {
			t.Fatal(err)
		}
		if err := os.MkdirAll(pkg2Path, 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(pkg2Path, "b.go"), bSrc, 0o644); err != nil {
			t.Fatal(err)
		}
		if _, _, ok := collectVerifiedLocalFiles(app, goroot, "", effEnv, buildCtx, rawHashes, loadedPackagePathsOf([]*load.Result{routeRes, schemaRes}...), scopes, preGraph, routeRes, schemaRes, []*load.Result{routeRes, schemaRes}); ok {
			t.Fatal("restored pkg2 omitted from schemaRes root packages must decline caching (Window A)")
		}
	}

	// 3. Missing `go` directive (defaults to 1.16) vs temporary `go 1.22` during load must fail
	//    verification on BOTH `verifyManifest` and `VerifyPatternClosure`.
	{
		root := t.TempDir()
		app := filepath.Join(root, "app")
		if err := os.MkdirAll(app, 0o755); err != nil {
			t.Fatal(err)
		}
		goModPath := filepath.Join(app, "go.mod")
		origMod := []byte("module example.org/nogover\n")
		tempMod := []byte("module example.org/nogover\n\ngo 1.22\n")
		if err := os.WriteFile(goModPath, origMod, 0o644); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(app, "a.go"), []byte("package nogover\n\ntype V struct{}\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		scopes := packageScopes{
			includeLoadedModules: true,
			goroot:               goroot,
			hasGoRoot:            true,
			gowork:               "off",
			hasGoWork:            true,
		}
		effEnv := buildEffectiveGoEnv(scopes)
		buildCtx, err := load.QueryBuildContext(app, effEnv)
		if err != nil {
			t.Fatal(err)
		}
		preGraph := collectPreLoadModuleGraph(app, scopes)
		// Temporarily write `go 1.22` during packages.Load, then restore directive-free `go.mod`.
		if err := os.WriteFile(goModPath, tempMod, 0o644); err != nil {
			t.Fatal(err)
		}
		res, err := load.LoadWithEnv(app, effEnv, true, "./...")
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(goModPath, origMod, 0o644); err != nil {
			t.Fatal(err)
		}
		_, rawHashes, _ := mergeParsedFileHashes(res)
		if _, _, ok := collectVerifiedLocalFiles(app, goroot, "", effEnv, buildCtx, rawHashes, loadedPackagePathsOf([]*load.Result{res}...), scopes, preGraph, res, res, []*load.Result{res}); ok {
			t.Fatal("missing go directive restored after go 1.22 load must fail collectVerifiedLocalFiles")
		}
	}

	// 4. Restored case-insensitive test-file collision (`Thing_test.go` + `thing_test.go`) must
	//    fail `collectVerifiedLocalFiles` and `hasCaseInsensitiveFilenameCollision`.
	{
		if !hasCaseInsensitiveFilenameCollision(&build.Package{
			TestGoFiles: []string{"thing_test.go", "Thing_test.go"},
		}) {
			t.Fatal("expected hasCaseInsensitiveFilenameCollision to detect Thing_test.go vs thing_test.go")
		}
		if !hasCaseInsensitiveFilenameCollision(&build.Package{
			GoFiles: []string{"k_test.go", "\u212a_test.go"},
		}) {
			t.Fatal("expected hasCaseInsensitiveFilenameCollision to detect Unicode SimpleFold collision")
		}

		root := t.TempDir()
		app := filepath.Join(root, "app")
		if err := os.MkdirAll(app, 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(app, "go.mod"), []byte("module example.org/coll\n\ngo 1.22\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(app, "a.go"), []byte("package coll\n\ntype V struct{}\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(app, "thing_test.go"), []byte("package coll\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		scopes := packageScopes{
			includeLoadedModules: true,
			goroot:               goroot,
			hasGoRoot:            true,
			gowork:               "off",
			hasGoWork:            true,
		}
		effEnv := buildEffectiveGoEnv(scopes)
		buildCtx, err := load.QueryBuildContext(app, effEnv)
		if err != nil {
			t.Fatal(err)
		}
		preGraph := collectPreLoadModuleGraph(app, scopes)
		res, err := load.LoadWithEnv(app, effEnv, true, "./...")
		if err != nil {
			t.Fatal(err)
		}
		// Restore colliding Thing_test.go after load completes.
		if err := os.WriteFile(filepath.Join(app, "Thing_test.go"), []byte("package coll\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		_, rawHashes, _ := mergeParsedFileHashes(res)
		if _, _, ok := collectVerifiedLocalFiles(app, goroot, "", effEnv, buildCtx, rawHashes, loadedPackagePathsOf([]*load.Result{res}...), scopes, preGraph, res, res, []*load.Result{res}); ok {
			t.Fatal("restored case-insensitive test collision must fail collectVerifiedLocalFiles")
		}
	}
}

func TestR33GoModIgnoreDirectivesAndPerScopeRootDirs(t *testing.T) {
	gorootOut, err := exec.Command("go", "env", "GOROOT").Output()
	if err != nil {
		t.Fatal(err)
	}
	goroot := strings.TrimSpace(string(gorootOut))

	root := t.TempDir()
	core := filepath.Join(root, "core")
	ext := filepath.Join(root, "ext")
	for _, d := range []string{
		filepath.Join(core, "sub"),
		filepath.Join(core, "a", "sub"),
		filepath.Join(ext, "nested"),
	} {
		if err := os.MkdirAll(d, 0o755); err != nil {
			t.Fatal(err)
		}
	}
	// 1. Rooted `ignore ./sub` stops empty `core/sub` from shadowing `../ext`, while leaving
	//    `core/a/sub` unignored; `ignore ./nested` in `ext/go.mod` skips `../ext/nested`.
	if err := os.WriteFile(
		filepath.Join(core, "go.mod"),
		[]byte("module example.org/p\n\ngo 1.25\n\nignore ./sub\n\nrequire example.org/p/sub v0.0.0\n\nreplace example.org/p/sub => ../ext\n"),
		0o644,
	); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(core, "p.go"), []byte("package p\n\nimport _ \"example.org/p/sub\"\n\ntype Core struct{}\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(core, "a", "sub", "as.go"), []byte("package sub\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(ext, "go.mod"), []byte("module example.org/p/sub\n\ngo 1.25\n\nignore ./nested\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(ext, "x.go"), []byte("package sub\n\ntype Ext struct{}\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(ext, "nested", "y.go"), []byte("package nested\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	preGraph := collectPreLoadModuleGraph(core, packageScopes{gowork: "off", hasGoWork: true})
	got := collectPatternDirs(core, []string{"example.org/p/..."}, preGraph)
	hasDir := func(dirs []string, want string) bool {
		cleanWant := filepath.Clean(want)
		for _, d := range dirs {
			if filepath.Clean(d) == cleanWant {
				return true
			}
		}
		return false
	}
	if !hasDir(got, ext) {
		t.Fatalf("ignore ./sub must stop empty core/sub from shadowing ../ext; got %v", got)
	}
	if !hasDir(got, filepath.Join(core, "a", "sub")) {
		t.Fatalf("rooted ignore ./sub must NOT ignore core/a/sub; got %v", got)
	}
	if hasDir(got, filepath.Join(ext, "nested")) {
		t.Fatalf("ignore ./nested in ext/go.mod must skip ../ext/nested; got %v", got)
	}

	// 2. Unrooted block `ignore ( sub )` ignores BOTH `core/sub` AND `core/a/sub`, while still
	//    leaving `../ext` unshadowed.
	if err := os.WriteFile(
		filepath.Join(core, "go.mod"),
		[]byte("module example.org/p\n\ngo 1.25\n\nignore (\n\tsub\n)\n\nrequire example.org/p/sub v0.0.0\n\nreplace example.org/p/sub => ../ext\n"),
		0o644,
	); err != nil {
		t.Fatal(err)
	}
	gotUnrooted := collectPatternDirs(core, []string{"example.org/p/..."}, preGraph)
	if !hasDir(gotUnrooted, ext) || hasDir(gotUnrooted, filepath.Join(core, "a", "sub")) {
		t.Fatalf("unrooted ignore sub must exclude core/a/sub while leaving ../ext unshadowed; got %v", gotUnrooted)
	}

	// 3. Per-scope root dirs (`loaded_route_root_dirs` vs `loaded_schema_root_dirs`) separate
	//    transitively imported `../ext` from pattern-selected root packages.
	outFile, err := os.CreateTemp(root, "r33-roots-*.json")
	if err != nil {
		t.Fatal(err)
	}
	defer outFile.Close()
	if err := run(core, packageScopes{
		includeLoadedModules: true,
		compact:              true,
		goroot:               goroot,
		hasGoRoot:            true,
		gowork:               "off",
		hasGoWork:            true,
		routePatterns:        []string{"./..."},
		schemaPatterns:       []string{"example.org/p/..."},
	}, outFile); err != nil {
		t.Fatalf("run: %v", err)
	}
	raw, err := os.ReadFile(outFile.Name())
	if err != nil {
		t.Fatal(err)
	}
	var doc facts.GoFacts
	if err := json.Unmarshal(raw, &doc); err != nil {
		t.Fatalf("unmarshal: %v", err)
	}
	if hasDir(doc.LoadedRouteRootDirs, ext) || !hasDir(doc.LoadedRouteRootDirs, core) {
		t.Fatalf("loaded_route_root_dirs for ./... must contain only core, got %v", doc.LoadedRouteRootDirs)
	}
	if !hasDir(doc.LoadedSchemaRootDirs, ext) || !hasDir(doc.LoadedSchemaRootDirs, core) {
		t.Fatalf("loaded_schema_root_dirs for example.org/p/... must contain both core and ../ext, got %v", doc.LoadedSchemaRootDirs)
	}
	if !hasDir(doc.LoadedPackageDirs, ext) {
		t.Fatalf("loaded_package_dirs must include transitively/root loaded ../ext, got %v", doc.LoadedPackageDirs)
	}
}

func TestR34IgnoreNormalizationVendorDirAndIntermediateWildcard(t *testing.T) {
	// 1. `normalizeGoIgnorePath` preserves repeated slashes and POSIX backslashes (matching
	//    `cmd/go/internal/search.normalizePath`).
	ip := newGoIgnorePatterns([]string{"sub//", `foo\bar`})
	if ip.shouldIgnore("sub") || ip.shouldIgnore("sub/a") {
		t.Fatalf(`ignore "sub//" must NOT ignore "sub" or "sub/a"`)
	}
	if os.PathSeparator == '/' && ip.shouldIgnore("foo/bar") {
		t.Fatalf(`ignore "foo\\bar" on POSIX must NOT ignore "foo/bar"`)
	}

	// 2. Intermediate `/.../` never collapses to `/`, and `vendor` exclusion matches
	//    `cmd/internal/pkgpattern.MatchPattern`.
	if matchGoWildcardPattern("./.../api", "./api") {
		t.Fatal("./.../api must NOT match ./api")
	}
	if !matchGoWildcardPattern("./.../api", "./v1/api") {
		t.Fatal("./.../api must match ./v1/api")
	}
	if matchGoWildcardPattern("example.org/app/.../api", "example.org/app/api") {
		t.Fatal("example.org/app/.../api must NOT match example.org/app/api")
	}
	if !matchGoWildcardPattern("example.org/app/.../api", "example.org/app/v1/api") {
		t.Fatal("example.org/app/.../api must match example.org/app/v1/api")
	}
	if !matchGoWildcardPattern("./...", "./pkg/vendor") {
		t.Fatal("./... must match ./pkg/vendor")
	}
	if matchGoWildcardPattern("./...", "./pkg/vendor/sub") {
		t.Fatal("./... must NOT match ./pkg/vendor/sub")
	}
	if !matchGoWildcardPattern("./pkg/vendor/...", "./pkg/vendor") || !matchGoWildcardPattern("./pkg/vendor/...", "./pkg/vendor/sub") {
		t.Fatal("./pkg/vendor/... must match both ./pkg/vendor and ./pkg/vendor/sub")
	}

	// 3. `collectPatternDirs` includes `vendor` and `pkg/vendor` themselves while pruning
	//    descendants of `vendor` for `./...` and module wildcards, and honors exact `ignore`
	//    normalization on disk (`ignore "sub//"` and `ignore "foo\\bar"`).
	root := t.TempDir()
	app := filepath.Join(root, "app")
	for _, d := range []string{
		filepath.Join(app, "sub"),
		filepath.Join(app, "foo", "bar"),
		filepath.Join(app, "vendor", "sub"),
		filepath.Join(app, "pkg", "vendor", "sub"),
		filepath.Join(app, "api"),
		filepath.Join(app, "v1", "api"),
	} {
		if err := os.MkdirAll(d, 0o755); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.WriteFile(
		filepath.Join(app, "go.mod"),
		[]byte("module example.org/app\n\ngo 1.25\n\nignore \"sub//\"\nignore \"foo\\\\bar\"\n"),
		0o644,
	); err != nil {
		t.Fatal(err)
	}
	preGraph := collectPreLoadModuleGraph(app, packageScopes{gowork: "off", hasGoWork: true})
	hasDir := func(dirs []string, want string) bool {
		cleanWant := filepath.Clean(want)
		for _, d := range dirs {
			if filepath.Clean(d) == cleanWant {
				return true
			}
		}
		return false
	}

	gotRel := collectPatternDirs(app, []string{"./..."}, preGraph)
	if !hasDir(gotRel, filepath.Join(app, "sub")) {
		t.Fatalf(`ignore "sub//" must NOT exclude app/sub; got %v`, gotRel)
	}
	if os.PathSeparator == '/' && !hasDir(gotRel, filepath.Join(app, "foo", "bar")) {
		t.Fatalf(`ignore "foo\\bar" on POSIX must NOT exclude app/foo/bar; got %v`, gotRel)
	}
	if !hasDir(gotRel, filepath.Join(app, "vendor")) || !hasDir(gotRel, filepath.Join(app, "pkg", "vendor")) {
		t.Fatalf("./... must include vendor and pkg/vendor themselves; got %v", gotRel)
	}
	if hasDir(gotRel, filepath.Join(app, "vendor", "sub")) || hasDir(gotRel, filepath.Join(app, "pkg", "vendor", "sub")) {
		t.Fatalf("./... must prune vendor descendants; got %v", gotRel)
	}

	gotMod := collectPatternDirs(app, []string{"example.org/app/..."}, preGraph)
	if !hasDir(gotMod, filepath.Join(app, "vendor")) || !hasDir(gotMod, filepath.Join(app, "pkg", "vendor")) {
		t.Fatalf("example.org/app/... must include vendor and pkg/vendor; got %v", gotMod)
	}
	if hasDir(gotMod, filepath.Join(app, "vendor", "sub")) || hasDir(gotMod, filepath.Join(app, "pkg", "vendor", "sub")) {
		t.Fatalf("example.org/app/... must prune vendor descendants; got %v", gotMod)
	}

	gotRelPkgVendor := collectPatternDirs(app, []string{"./pkg/vendor/..."}, preGraph)
	if !hasDir(gotRelPkgVendor, filepath.Join(app, "pkg", "vendor")) || !hasDir(gotRelPkgVendor, filepath.Join(app, "pkg", "vendor", "sub")) {
		t.Fatalf("./pkg/vendor/... must include both pkg/vendor and pkg/vendor/sub; got %v", gotRelPkgVendor)
	}
	gotModPkgVendor := collectPatternDirs(app, []string{"example.org/app/pkg/vendor/..."}, preGraph)
	if !hasDir(gotModPkgVendor, filepath.Join(app, "pkg", "vendor")) || hasDir(gotModPkgVendor, filepath.Join(app, "pkg", "vendor", "sub")) {
		t.Fatalf("example.org/app/pkg/vendor/... must include pkg/vendor only; got %v", gotModPkgVendor)
	}

	gotMid := collectPatternDirs(app, []string{"./.../api"}, preGraph)
	if hasDir(gotMid, filepath.Join(app, "api")) || !hasDir(gotMid, filepath.Join(app, "v1", "api")) {
		t.Fatalf("./.../api must cover only v1/api, not api; got %v", gotMid)
	}
}

func TestR35QuotedIgnoreAndManifestVerification(t *testing.T) {
	gorootOut, err := exec.Command("go", "env", "GOROOT").Output()
	if err != nil {
		t.Fatal(err)
	}
	goroot := strings.TrimSpace(string(gorootOut))

	root := t.TempDir()
	app := filepath.Join(root, "app")
	for _, d := range []string{
		filepath.Join(app, "ignore"),
		filepath.Join(app, "sub"),
		filepath.Join(app, "vendor"),
	} {
		if err := os.MkdirAll(d, 0o755); err != nil {
			t.Fatal(err)
		}
	}
	// 1. Quoted `ignore "("` followed by `ignore sub` must NOT open an ignore block or ignore
	//    the directory named `ignore/`; quoted `")"` inside an ignore block must NOT close it.
	goModContent := "module example.org/app\n\ngo 1.25\n\nignore \"(\"\nignore sub\nignore (\n\t\")\"\n)\n"
	if err := os.WriteFile(filepath.Join(app, "go.mod"), []byte(goModContent), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(app, "a.go"), []byte("package app\n\ntype Root struct{}\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(app, "ignore", "i.go"), []byte("package ignore\n\ntype Keep struct{}\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(app, "sub", "s.go"), []byte("package sub\n\ntype Ignored struct{}\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(app, "vendor", "v.go"), []byte("package vendor\n\ntype Vend struct{}\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	preGraph := collectPreLoadModuleGraph(app, packageScopes{gowork: "off", hasGoWork: true})
	hasDir := func(dirs []string, want string) bool {
		cleanWant := filepath.Clean(want)
		for _, d := range dirs {
			if filepath.Clean(d) == cleanWant {
				return true
			}
		}
		return false
	}
	gotDirs := collectPatternDirs(app, []string{"./..."}, preGraph)
	if !hasDir(gotDirs, filepath.Join(app, "ignore")) {
		t.Fatalf(`quoted ignore "(" must NOT cause directory ignore/ to be ignored; got %v`, gotDirs)
	}
	if hasDir(gotDirs, filepath.Join(app, "sub")) {
		t.Fatalf("ignore sub after quoted ignore \"(\" must ignore sub/; got %v", gotDirs)
	}

	// 2. Dependency-free automatic vendor mode with legitimately absent `vendor/modules.txt`
	//    MUST succeed in `collectVerifiedLocalFiles` (allowing cache writes!).
	scopes := packageScopes{
		includeLoadedModules: true,
		goroot:               goroot,
		hasGoRoot:            true,
		gowork:               "off",
		hasGoWork:            true,
	}
	effEnv := buildEffectiveGoEnv(scopes)
	buildCtx, err := load.QueryBuildContext(app, effEnv)
	if err != nil {
		t.Fatal(err)
	}
	res, err := load.LoadWithEnv(app, effEnv, true, "./...")
	if err != nil {
		t.Fatal(err)
	}
	_, rawHashes, _ := mergeParsedFileHashes(res)
	if _, _, ok := collectVerifiedLocalFiles(app, goroot, "", effEnv, buildCtx, rawHashes, loadedPackagePathsOf([]*load.Result{res}...), scopes, preGraph, res, res, []*load.Result{res}); !ok {
		t.Fatal("dependency-free module with vendor/v.go and legitimately absent vendor/modules.txt must verify cleanly")
	}

	// 3. Changing `go.sum` or `vendor/modules.txt` under explicit `-mod=vendor` between pre-load
	//    and post-load MUST fail `collectVerifiedLocalFiles`.
	if err := os.WriteFile(filepath.Join(app, "go.sum"), []byte("example.org/x v1.0.0 h1:abc=\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	preWithSum := collectPreLoadModuleGraph(app, scopes)
	if err := os.Remove(filepath.Join(app, "go.sum")); err != nil {
		t.Fatal(err)
	}
	if _, _, ok := collectVerifiedLocalFiles(app, goroot, "", effEnv, buildCtx, rawHashes, loadedPackagePathsOf([]*load.Result{res}...), scopes, preWithSum, res, res, []*load.Result{res}); ok {
		t.Fatal("go.sum removed after pre-load must fail collectVerifiedLocalFiles")
	}

	modTxt := filepath.Join(app, "vendor", "modules.txt")
	if err := os.WriteFile(modTxt, []byte("## explicit; go 1.25\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	explicitVendorScopes := scopes
	explicitVendorScopes.goflags = "-mod=vendor"
	explicitVendorScopes.hasGoFlags = true
	preExplicitVendor := collectPreLoadModuleGraph(app, explicitVendorScopes)
	if preExplicitVendor.vendorModulesTxtPath != filepath.Clean(modTxt) {
		t.Fatalf("explicit -mod=vendor must populate vendorModulesTxtPath, got %q", preExplicitVendor.vendorModulesTxtPath)
	}
	if err := os.WriteFile(modTxt, []byte("## explicit; go 1.25\n# changed\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if _, _, ok := collectVerifiedLocalFiles(app, goroot, "", effEnv, buildCtx, rawHashes, loadedPackagePathsOf([]*load.Result{res}...), explicitVendorScopes, preExplicitVendor, res, res, []*load.Result{res}); ok {
		t.Fatal("vendor/modules.txt modified under explicit -mod=vendor must fail collectVerifiedLocalFiles")
	}
}

func TestLoadedVendorDirPresenceAndRelPatternDirsDigest(t *testing.T) {
	root := t.TempDir()
	app := filepath.Join(root, "app")
	if err := os.MkdirAll(app, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(app, "go.mod"), []byte("module example.org/app\n\ngo 1.22\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(app, "a.go"), []byte("package app\n\ntype A struct{}\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	gorootOut, err := exec.Command("go", "env", "GOROOT").Output()
	if err != nil {
		t.Fatal(err)
	}
	goroot := strings.TrimSpace(string(gorootOut))

	runDoc := func(routePats, schemaPats []string) facts.GoFacts {
		t.Helper()
		f, err := os.CreateTemp(root, "doc-*.json")
		if err != nil {
			t.Fatal(err)
		}
		defer f.Close()
		if err := run(app, packageScopes{
			routePatterns:        routePats,
			schemaPatterns:       schemaPats,
			includeLoadedModules: true,
			compact:              true,
			goroot:               goroot,
			hasGoRoot:            true,
			gowork:               "off",
			hasGoWork:            true,
			goflags:              "",
			hasGoFlags:           true,
		}, f); err != nil {
			t.Fatalf("run: %v", err)
		}
		raw, err := os.ReadFile(f.Name())
		if err != nil {
			t.Fatal(err)
		}
		var doc facts.GoFacts
		if err := json.Unmarshal(raw, &doc); err != nil {
			t.Fatal(err)
		}
		return doc
	}

	// 1. No vendor/ directory -> LoadedVendorDirPresent = false, and LoadedRelPatternDirsDigest
	//    matches computeRelPatternDirsDigest.
	docNoVendor := runDoc([]string{"."}, []string{"."})
	if docNoVendor.LoadedVendorDirPresent == nil || *docNoVendor.LoadedVendorDirPresent {
		t.Fatalf("expected LoadedVendorDirPresent=false without vendor/, got %v", docNoVendor.LoadedVendorDirPresent)
	}
	wantPatDot, ok := computeRelPatternDirsDigest(app, []string{"."}, []string{"."})
	if !ok || docNoVendor.LoadedRelPatternDirsDigest != wantPatDot {
		t.Fatalf("LoadedRelPatternDirsDigest=%q, want %q", docNoVendor.LoadedRelPatternDirsDigest, wantPatDot)
	}

	// 2. Empty vendor/ directory in a dependency-free module -> LoadedVendorDirPresent = true.
	if err := os.MkdirAll(filepath.Join(app, "vendor"), 0o755); err != nil {
		t.Fatal(err)
	}
	docEmptyVendor := runDoc([]string{"."}, []string{"."})
	if docEmptyVendor.LoadedVendorDirPresent == nil || !*docEmptyVendor.LoadedVendorDirPresent {
		t.Fatalf("expected LoadedVendorDirPresent=true with empty vendor/, got %v", docEmptyVendor.LoadedVendorDirPresent)
	}

	// 3. Removing empty vendor/ between pre-load and collectVerifiedLocalFiles MUST fail verification.
	scopes := packageScopes{
		routePatterns:        []string{"."},
		schemaPatterns:       []string{"."},
		includeLoadedModules: true,
		goroot:               goroot,
		hasGoRoot:            true,
		gowork:               "off",
		hasGoWork:            true,
		goflags:              "",
		hasGoFlags:           true,
	}
	effEnv := buildEffectiveGoEnv(scopes)
	buildCtx, err := load.QueryBuildContext(app, effEnv)
	if err != nil {
		t.Fatal(err)
	}
	preVendor := collectPreLoadModuleGraph(app, scopes)
	res, err := load.LoadWithEnv(app, effEnv, true, ".")
	if err != nil {
		t.Fatal(err)
	}
	_, rawHashes, _ := mergeParsedFileHashes(res)
	if err := os.Remove(filepath.Join(app, "vendor")); err != nil {
		t.Fatal(err)
	}
	if _, _, ok := collectVerifiedLocalFiles(app, goroot, "", effEnv, buildCtx, rawHashes, loadedPackagePathsOf([]*load.Result{res}...), scopes, preVendor, res, res, []*load.Result{res}); ok {
		t.Fatal("removing empty vendor/ after pre-load must fail collectVerifiedLocalFiles")
	}

	// 4. Relative pattern dir digest distinguishes missing, empty dir, regular file, dangling
	//    symlink, and symlink-to-dir, and temporary creation of ./extra/ changes the reported digest.
	extraPats := []string{".", "./extra/..."}
	dMissing, ok := computeRelPatternDirsDigest(app, extraPats, extraPats)
	if !ok {
		t.Fatal("missing extra/ must digest cleanly")
	}
	if err := os.MkdirAll(filepath.Join(app, "extra"), 0o755); err != nil {
		t.Fatal(err)
	}
	dDir, ok := computeRelPatternDirsDigest(app, extraPats, extraPats)
	if !ok || dDir == dMissing {
		t.Fatalf("empty extra/ digest must differ from missing: missing=%q dir=%q", dMissing, dDir)
	}
	docWithExtra := runDoc(extraPats, extraPats)
	if docWithExtra.LoadedRelPatternDirsDigest != dDir {
		t.Fatalf("LoadedRelPatternDirsDigest with empty extra/ = %q, want %q", docWithExtra.LoadedRelPatternDirsDigest, dDir)
	}
	// Removing extra/ after pre-load must fail collectVerifiedLocalFiles.
	extraScopes := scopes
	extraScopes.routePatterns = extraPats
	extraScopes.schemaPatterns = extraPats
	preExtra := collectPreLoadModuleGraph(app, extraScopes)
	resExtra, err := load.LoadWithEnv(app, effEnv, true, extraPats...)
	if err != nil {
		t.Fatal(err)
	}
	_, rawExtraHashes, _ := mergeParsedFileHashes(resExtra)
	if err := os.Remove(filepath.Join(app, "extra")); err != nil {
		t.Fatal(err)
	}
	if _, _, ok := collectVerifiedLocalFiles(app, goroot, "", effEnv, buildCtx, rawExtraHashes, loadedPackagePathsOf([]*load.Result{resExtra}...), extraScopes, preExtra, resExtra, resExtra, []*load.Result{resExtra}); ok {
		t.Fatal("removing ./extra/ after pre-load must fail collectVerifiedLocalFiles")
	}

	if err := os.WriteFile(filepath.Join(app, "extra"), []byte("file"), 0o644); err != nil {
		t.Fatal(err)
	}
	dFile, ok := computeRelPatternDirsDigest(app, extraPats, extraPats)
	if !ok || dFile == dMissing || dFile == dDir {
		t.Fatalf("file extra digest must be distinct: %q", dFile)
	}
	if err := os.Remove(filepath.Join(app, "extra")); err != nil {
		t.Fatal(err)
	}
	if runtime.GOOS != "windows" {
		if err := os.Symlink(filepath.Join(root, "does-not-exist"), filepath.Join(app, "extra")); err != nil {
			t.Fatal(err)
		}
		dDangling, ok := computeRelPatternDirsDigest(app, extraPats, extraPats)
		if !ok || dDangling == dMissing || dDangling == dDir || dDangling == dFile {
			t.Fatalf("dangling symlink extra digest must be distinct: %q", dDangling)
		}
		realTarget := filepath.Join(root, "real-extra")
		if err := os.MkdirAll(realTarget, 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.Remove(filepath.Join(app, "extra")); err != nil {
			t.Fatal(err)
		}
		if err := os.Symlink(realTarget, filepath.Join(app, "extra")); err != nil {
			t.Fatal(err)
		}
		dSymDir, ok := computeRelPatternDirsDigest(app, extraPats, extraPats)
		if !ok || dSymDir == dDangling || dSymDir == dDir {
			t.Fatalf("symlink-to-dir extra digest must be distinct: %q", dSymDir)
		}
	}
}

func TestR38ImportCandidateSymlinkObstructionAndModuleBlock(t *testing.T) {
	gorootOut, err := exec.Command("go", "env", "GOROOT").Output()
	if err != nil {
		t.Fatal(err)
	}
	goroot := strings.TrimSpace(string(gorootOut))

	root := t.TempDir()
	app := filepath.Join(root, "app")
	dep := filepath.Join(root, "dep")
	depP := filepath.Join(root, "dep_p")
	files := map[string]string{
		filepath.Join(app, "go.mod"):  "module example.org/app\n\ngo 1.22\n\nrequire (\n\texample.org/dep v0.0.0\n\texample.org/dep/p v0.0.0\n)\n\nreplace example.org/dep => ../dep\n\nreplace example.org/dep/p => ../dep_p\n",
		filepath.Join(app, "a.go"):    "package app\n\nimport \"example.org/dep/p\"\n\ntype A struct{ p.P }\n",
		filepath.Join(dep, "go.mod"):  "module example.org/dep\n\ngo 1.22\n",
		filepath.Join(dep, "d.go"):    "package dep\n",
		filepath.Join(depP, "go.mod"): "module example.org/dep/p\n\ngo 1.22\n",
		filepath.Join(depP, "p.go"):   "package p\n\ntype P struct{}\n",
	}
	for path, content := range files {
		if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, []byte(content), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	scopes := packageScopes{
		includeLoadedModules: true,
		goroot:               goroot,
		hasGoRoot:            true,
		gowork:               "off",
		hasGoWork:            true,
		goflags:              "",
		hasGoFlags:           true,
	}
	preGraph := collectPreLoadModuleGraph(app, scopes)
	effEnv := buildEffectiveGoEnv(scopes)
	buildCtx, err := load.QueryBuildContext(app, effEnv)
	if err != nil {
		t.Fatal(err)
	}
	res, err := load.LoadWithEnv(app, effEnv, true, ".")
	if err != nil {
		t.Fatal(err)
	}
	if len(res.Errors) != 0 {
		t.Fatalf("clean load expected, got %v", res.Errors)
	}
	_, rawHashes, _ := mergeParsedFileHashes(res)
	verify := func() ([]string, bool) {
		_, cands, ok := collectVerifiedLocalFiles(app, goroot, "", effEnv, buildCtx, rawHashes, loadedPackagePathsOf(res), scopes, preGraph, res, res, []*load.Result{res})
		return cands, ok
	}
	competing := filepath.Join(dep, "p")

	// 1. Unchanged: `../dep/p` is missing and reported as the one competing candidate.
	cands, ok := verify()
	if !ok || len(cands) != 1 || cands[0] != competing {
		t.Fatalf("expected the missing competing candidate %s, got %v (ok=%v)", competing, cands, ok)
	}

	// 2. A symlink to the loaded directory swapped in after `go list` ran is a second candidate
	//    holding `.go` files, never the loaded package itself.
	if err := os.Symlink(depP, competing); err != nil {
		t.Fatal(err)
	}
	if _, ok := verify(); ok {
		t.Fatal("a symlinked competing candidate resolving to the loaded directory must decline")
	}
	if err := os.Remove(competing); err != nil {
		t.Fatal(err)
	}

	// 3. A regular file in the candidate's place fails `cmd/go` with `not a directory`.
	if err := os.WriteFile(competing, []byte("not a directory\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if _, ok := verify(); ok {
		t.Fatal("an obstructed competing candidate path must decline")
	}
	if err := os.Remove(competing); err != nil {
		t.Fatal(err)
	}
	if _, ok := verify(); !ok {
		t.Fatal("restored tree must verify again")
	}

	// 4. `cmd/go` counts every `*.go` entry, whatever its prefix or build constraints.
	cand := t.TempDir()
	for _, name := range []string{"_hidden.go", ".dot.go", "only_test.go", "ignored.go"} {
		p := filepath.Join(cand, name)
		if err := os.WriteFile(p, []byte("//go:build ignore\n\npackage x\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		if has, ok := dirHasAnyGoEntry(cand); !ok || !has {
			t.Fatalf("%s must count as a Go file (has=%v ok=%v)", name, has, ok)
		}
		if err := os.Remove(p); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.Mkdir(filepath.Join(cand, "sub.go"), 0o755); err != nil {
		t.Fatal(err)
	}
	if has, ok := dirHasAnyGoEntry(cand); !ok || has {
		t.Fatalf("a directory named sub.go is not a Go file (has=%v ok=%v)", has, ok)
	}
	if has, ok := dirHasAnyGoEntry(filepath.Join(cand, "missing")); !ok || has {
		t.Fatalf("a missing candidate holds no Go files (has=%v ok=%v)", has, ok)
	}
	notDir := filepath.Join(cand, "file")
	if err := os.WriteFile(notDir, nil, 0o644); err != nil {
		t.Fatal(err)
	}
	if _, ok := dirHasAnyGoEntry(notDir); ok {
		t.Fatal("a candidate that is not a directory must fail")
	}

	// 5. `module (\n\tpath\n)` is the one block form `cmd/go` accepts for `module`.
	parsed := parseGoModFullFromBytes([]byte("module (\n\texample.org/app\n)\n\ngo 1.22\n"), app)
	if parsed.modulePath != "example.org/app" || parsed.goVersion != "1.22" {
		t.Fatalf("block-form module parsed as %q / %q", parsed.modulePath, parsed.goVersion)
	}
}

func TestR39GoFlagsSplitModExplicitnessAndVendorVersion(t *testing.T) {
	// `cmd/internal/quoted.Split`: a quote only opens a field at its start.
	toks, ok := splitGoFlagsTokens(`-ldflags=-X=main.Version=O'Brien -mod=readonly '-tags=a b' "x"`)
	want := []string{"-ldflags=-X=main.Version=O'Brien", "-mod=readonly", "-tags=a b", "x"}
	if !ok || strings.Join(toks, "|") != strings.Join(want, "|") {
		t.Fatalf("split = %q (ok=%v), want %q", toks, ok, want)
	}
	if _, ok := splitGoFlagsTokens(`'-mod=vendor`); ok {
		t.Fatal("an unterminated leading quote must not split")
	}

	for _, tc := range []struct {
		goflags  string
		value    string
		explicit bool
	}{
		{"", "", false},
		{"-mod=", "", false},
		{"-mod=vendor", "vendor", true},
		{"--mod=vendor", "vendor", true},
		{"-mod=vendor -mod=readonly", "readonly", true},
		{"-mod=vendor -mod=", "", true},
		{"-mod vendor", "", false},
		{`-ldflags=-X=main.Version=O'Brien -mod=readonly`, "readonly", true},
	} {
		value, explicit := explicitGoModFlag(tc.goflags)
		if value != tc.value || explicit != tc.explicit {
			t.Errorf("explicitGoModFlag(%q) = %q, %v; want %q, %v", tc.goflags, value, explicit, tc.value, tc.explicit)
		}
	}

	for v, want := range map[string]bool{
		"":        false,
		"1":       false,
		"1.13":    false,
		"1.13.15": false,
		"1.14rc1": false,
		"1.14":    true,
		"1.14.0":  true,
		"1.22rc1": true,
		"1.22":    true,
		"1.27.5":  true,
		"2":       true,
		"1.014":   false,
		"1.22.1x": false,
		"1.22RC1": false,
	} {
		if got := goVersionAtLeast114(v); got != want {
			t.Errorf("goVersionAtLeast114(%q) = %v, want %v", v, got, want)
		}
	}

	// Automatic vendor selection: an empty `-mod=` and a prerelease `go` line both keep it.
	app := t.TempDir()
	if err := os.MkdirAll(filepath.Join(app, "vendor"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(app, "vendor", "modules.txt"), []byte("## explicit; go 1.22\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	for _, tc := range []struct {
		goLine  string
		goflags string
		vendor  bool
	}{
		{"1.22", "", true},
		{"1.22", "-mod=", true},
		{"1.22rc1", "", true},
		{"1.22", "-mod=mod", false},
		{"1.22", `-ldflags=-X=v=O'Brien -mod=readonly`, false},
		{"1.13", "", false},
	} {
		if err := os.WriteFile(filepath.Join(app, "go.mod"), []byte("module example.org/app\n\ngo "+tc.goLine+"\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		pre := collectPreLoadModuleGraph(app, packageScopes{gowork: "off", hasGoWork: true, goflags: tc.goflags, hasGoFlags: true})
		if pre.vendorMode != tc.vendor {
			t.Errorf("go %s, GOFLAGS=%q: vendorMode = %v, want %v", tc.goLine, tc.goflags, pre.vendorMode, tc.vendor)
		}
	}
}

func TestR39LoadContradictingPredictedVendorModeDeclines(t *testing.T) {
	root := t.TempDir()
	app := filepath.Join(root, "app")
	dep := filepath.Join(root, "dep")
	for path, content := range map[string]string{
		filepath.Join(app, "go.mod"): "module example.org/app\n\ngo 1.22\n\nrequire example.org/dep v0.0.0\n\nreplace example.org/dep => ../dep\n",
		filepath.Join(app, "a.go"):   "package app\n\nimport \"example.org/dep\"\n\ntype A struct{ dep.D }\n",
		filepath.Join(dep, "go.mod"): "module example.org/dep\n\ngo 1.22\n",
		filepath.Join(dep, "d.go"):   "package dep\n\ntype D struct{}\n",
	} {
		if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, []byte(content), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	scopes := packageScopes{gowork: "off", hasGoWork: true, goflags: "", hasGoFlags: true}
	res, err := load.LoadWithEnv(app, buildEffectiveGoEnv(scopes), true, ".")
	if err != nil || len(res.Errors) != 0 {
		t.Fatalf("clean module-mode load expected: %v %v", err, res.Errors)
	}
	pre := collectPreLoadModuleGraph(app, scopes)
	if pre.vendorMode {
		t.Fatal("no vendor directory: module mode expected")
	}
	if _, _, ok := collectImportCandidateDirs([]*load.Result{res}, pre); !ok {
		t.Fatal("a load matching the predicted mode must verify")
	}
	// A dependency loaded outside `vendor/` contradicts a vendor-mode prediction, whose pre-load
	// graph skipped remote requirements and replacement manifests.
	pre.vendorMode = true
	pre.vendorDirPath = filepath.Join(app, "vendor")
	if _, _, ok := collectImportCandidateDirs([]*load.Result{res}, pre); ok {
		t.Fatal("a load contradicting the predicted vendor mode must decline")
	}
}

func TestR40MainModulePackageUnderVendorIsNotVendorModeEvidence(t *testing.T) {
	root := t.TempDir()
	app := filepath.Join(root, "app")
	for path, content := range map[string]string{
		filepath.Join(app, "go.mod"):                  "module example.org/app\n\ngo 1.22\n\nrequire example.org/dep v0.0.0\n\nreplace example.org/dep => ./vendor/dep\n",
		filepath.Join(app, "a.go"):                    "package app\n\nimport (\n\t_ \"example.org/app/vendor\"\n\t_ \"example.org/dep\"\n)\n",
		filepath.Join(app, "vendor", "vendor.go"):     "package vendor\n",
		filepath.Join(app, "vendor", "dep", "go.mod"): "module example.org/dep\n\ngo 1.22\n",
		filepath.Join(app, "vendor", "dep", "d.go"):   "package dep\n",
	} {
		if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, []byte(content), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	// Module mode, with a main-module package and a local replacement both living under `vendor/`.
	scopes := packageScopes{gowork: "off", hasGoWork: true, goflags: "-mod=readonly", hasGoFlags: true}
	res, err := load.LoadWithEnv(app, buildEffectiveGoEnv(scopes), true, "./...")
	if err != nil || len(res.Errors) != 0 {
		t.Fatalf("clean module-mode load expected: %v %v", err, res.Errors)
	}
	pre := collectPreLoadModuleGraph(app, scopes)
	if pre.vendorMode {
		t.Fatal("explicit -mod=readonly: module mode expected")
	}
	if _, _, ok := collectImportCandidateDirs([]*load.Result{res}, pre); !ok {
		t.Fatal("packages under vendor/ loaded in module mode are not evidence of vendor mode")
	}
}

func TestR43CanonicalVersionsRootsOnlyEmbedAndModuleBoundary(t *testing.T) {
	// 1. A dependency requiring the non-canonical `v1.0` is tracked at the canonical `v1.0.0`
	//    directory `cmd/go` selects and stores.
	root := t.TempDir()
	app := filepath.Join(root, "app")
	modcache := filepath.Join(root, "modcache")
	for path, content := range map[string]string{
		filepath.Join(app, "go.mod"): "module example.org/app\n\ngo 1.16\n\nrequire example.org/bridge v1.0.0\n",
		filepath.Join(modcache, "cache", "download", "example.org", "bridge", "@v", "v1.0.0.mod"): "module example.org/bridge\n\ngo 1.16\n\nrequire example.org/parent v1.0\n",
	} {
		if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, []byte(content), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	pre := collectPreLoadModuleGraph(app, packageScopes{gowork: "off", hasGoWork: true, gomodcache: modcache, hasGoModCache: true})
	var parentVersions []string
	for _, rm := range pre.remoteModules {
		if rm.declaredPath == "example.org/parent" {
			parentVersions = append(parentVersions, rm.effVer)
		}
	}
	if len(parentVersions) != 1 || parentVersions[0] != "v1.0.0" {
		t.Fatalf("parent tracked at %v, want [v1.0.0]", parentVersions)
	}
	if pre.prunedGraph || !pre.rootRequires["example.org/bridge"] || pre.rootRequires["example.org/parent"] {
		t.Fatalf("go 1.16: unpruned graph with root bridge expected, got pruned=%v roots=%v", pre.prunedGraph, pre.rootRequires)
	}

	// 2. In a pruned graph a package supplied by a root requirement is resolved from the roots
	//    alone, so a non-root module whose path prefixes it is no competitor (no `go` call).
	child := &packages.Package{PkgPath: "example.org/parent/child", Module: &packages.Module{Path: "example.org/parent/child"}}
	res := &load.Result{Packages: []*packages.Package{child}}
	pruned := preLoadModuleGraph{
		prunedGraph:   true,
		rootRequires:  map[string]bool{"example.org/parent/child": true},
		remoteModules: []remoteGraphModule{{declaredPath: "example.org/parent", effPath: "example.org/parent", effVer: "v1.0.0"}},
	}
	noModule := t.TempDir()
	if !verifyRemoteImportCandidates(noModule, modcache, nil, []*load.Result{res}, pruned) {
		t.Fatal("a non-root module never competes with a root-supplied package in a pruned graph")
	}
	unpruned := pruned
	unpruned.prunedGraph = false
	if verifyRemoteImportCandidates(noModule, modcache, nil, []*load.Result{res}, unpruned) {
		t.Fatal("an unpruned graph consults the parent, so its selection must be checked (and fails outside a module)")
	}

	// 3. Embed patterns on disk decline even when the load reported none: the parse read the
	//    directive, but `cmd/go`'s embed scan came from a stale cache.
	embedApp := t.TempDir()
	if err := os.WriteFile(filepath.Join(embedApp, "go.mod"), []byte("module example.org/emb\n\ngo 1.22\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(embedApp, "a.go"), []byte("package emb\n\nimport _ \"embed\"\n\n//go:embed x.txt\nvar X string\n\ntype A struct{}\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(embedApp, "x.txt"), []byte("x"), 0o644); err != nil {
		t.Fatal(err)
	}
	gorootOut, err := exec.Command("go", "env", "GOROOT").Output()
	if err != nil {
		t.Fatal(err)
	}
	goroot := strings.TrimSpace(string(gorootOut))
	scopes := packageScopes{includeLoadedModules: true, goroot: goroot, hasGoRoot: true, gowork: "off", hasGoWork: true, goflags: "", hasGoFlags: true}
	embPre := collectPreLoadModuleGraph(embedApp, scopes)
	effEnv := buildEffectiveGoEnv(scopes)
	buildCtx, err := load.QueryBuildContext(embedApp, effEnv)
	if err != nil {
		t.Fatal(err)
	}
	embRes, err := load.LoadWithEnv(embedApp, effEnv, true, ".")
	if err != nil || len(embRes.Errors) != 0 {
		t.Fatalf("clean load expected: %v %v", err, embRes.Errors)
	}
	for _, p := range embRes.Packages {
		p.EmbedPatterns, p.EmbedFiles = nil, nil
	}
	_, rawHashes, _ := mergeParsedFileHashes(embRes)
	if _, _, ok := collectVerifiedLocalFiles(embedApp, goroot, "", effEnv, buildCtx, rawHashes, loadedPackagePathsOf(embRes), scopes, embPre, embRes, embRes, []*load.Result{embRes}); ok {
		t.Fatal("embed patterns on disk must decline caching")
	}

	// 4. A `go.mod` between a module-cache package and its module root splits it off.
	modRoot := t.TempDir()
	pkgDir := filepath.Join(modRoot, "a", "b")
	if err := os.MkdirAll(pkgDir, 0o755); err != nil {
		t.Fatal(err)
	}
	pkg := &packages.Package{Dir: pkgDir, Module: &packages.Module{Path: "example.org/m", Dir: modRoot}}
	if !moduleCachePackageWithinItsModule(pkg) {
		t.Fatal("no nested go.mod: within its module")
	}
	if err := os.WriteFile(filepath.Join(modRoot, "a", "go.mod"), []byte("module example.org/m/a\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if moduleCachePackageWithinItsModule(pkg) {
		t.Fatal("a nested go.mod splits the package off its module")
	}
	if !moduleCachePackageWithinItsModule(&packages.Package{Dir: pkgDir, Module: &packages.Module{Path: "example.org/main", Main: true, Dir: modRoot}}) {
		t.Fatal("main-module packages are not checked here")
	}
}

func TestR44PackageInputsReadOnlySelectionAndPrunedRoots(t *testing.T) {
	// 1. Every input is checked as `cmd/go`'s module index checks each file, before any
	//    build constraint applies.
	ctx := build.Default
	ctx.GOOS, ctx.GOARCH = "linux", "amd64"
	dir := filepath.Clean("/r44")
	valid := map[string][]byte{
		"a.go":      []byte("package x\n"),
		"a_test.go": []byte("package x\n"),
		"gen.go":    []byte("//go:build ignore\n\npackage main\n\nimport \"fmt\"\n\nfunc main() { fmt.Println() }\n"),
		"_skip.go":  []byte("not go at all"),
		"go.mod":    []byte("module example.org/x\n"),
	}
	if !packageInputsAcceptable(ctx, dir, valid, &build.Package{}) {
		t.Fatal("valid inputs, including an ignored generator, must be acceptable")
	}
	for name, files := range map[string]map[string][]byte{
		"excluded file with a broken header":      {"a.go": []byte("package x\n"), "no_windows.go": []byte("//go:build windows\n\ninvalid child\n")},
		"excluded file with an invalid import":    {"a.go": []byte("package x\n"), "no_windows.go": []byte("//go:build windows\n\npackage x\n\nimport \"a b\"\n")},
		"excluded file with two //go:build lines": {"a.go": []byte("package x\n"), "no_windows.go": []byte("//go:build windows\n//go:build windows\n\npackage x\n")},
		"unsafe test file name":                   {"a.go": []byte("package x\n"), "-bad_test.go": []byte("package x\n")},
	} {
		if packageInputsAcceptable(ctx, dir, files, &build.Package{}) {
			t.Errorf("%s must be rejected", name)
		}
	}
	if packageInputsAcceptable(ctx, dir, valid, &build.Package{TestImports: []string{"C"}}) {
		t.Error("cgo in a test file must be rejected")
	}

	// 2. A locally loaded package with such an excluded file never verifies (a load that already
	//    reports it is just as uncacheable).
	gorootOut, err := exec.Command("go", "env", "GOROOT").Output()
	if err != nil {
		t.Fatal(err)
	}
	goroot := strings.TrimSpace(string(gorootOut))
	app := t.TempDir()
	for name, content := range map[string]string{
		"go.mod":        "module example.org/hdr\n\ngo 1.22\n",
		"a.go":          "package hdr\n\ntype A struct{}\n",
		"no_windows.go": "//go:build windows\n\ninvalid child\n",
	} {
		if err := os.WriteFile(filepath.Join(app, name), []byte(content), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	scopes := packageScopes{includeLoadedModules: true, goroot: goroot, hasGoRoot: true, gowork: "off", hasGoWork: true, goflags: "", hasGoFlags: true}
	pre := collectPreLoadModuleGraph(app, scopes)
	effEnv := buildEffectiveGoEnv(scopes)
	buildCtx, err := load.QueryBuildContext(app, effEnv)
	if err != nil {
		t.Fatal(err)
	}
	res, err := load.LoadWithEnv(app, effEnv, true, ".")
	if err == nil && len(res.Errors) == 0 {
		_, raw, _ := mergeParsedFileHashes(res)
		if _, _, ok := collectVerifiedLocalFiles(app, goroot, "", effEnv, buildCtx, raw, loadedPackagePathsOf(res), scopes, pre, res, res, []*load.Result{res}); ok {
			t.Fatal("an excluded file with a broken header must decline caching")
		}
	}

	// 3. The selection probe never writes the project's go.sum, even under GOFLAGS=-mod=mod.
	root := t.TempDir()
	selApp := filepath.Join(root, "app")
	modcache := filepath.Join(root, "modcache")
	for path, content := range map[string]string{
		filepath.Join(selApp, "go.mod"): "module example.org/sel\n\ngo 1.22\n\nrequire example.org/dep v1.0.0\n",
		filepath.Join(modcache, "cache", "download", "example.org", "dep", "@v", "v1.0.0.mod"): "module example.org/dep\n\ngo 1.22\n",
	} {
		if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, []byte(content), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	env := append(os.Environ(), "GOFLAGS=-mod=mod", "GOMODCACHE="+modcache, "GOPROXY=off", "GOSUMDB=off", "GOWORK=off")
	_, _ = load.ListSelectedModules(selApp, env, []string{"example.org/dep"})
	if _, err := os.Stat(filepath.Join(selApp, "go.sum")); !os.IsNotExist(err) {
		t.Fatal("the selection probe must not write go.sum")
	}

	// 4. In a pruned graph, a package supplied by a root (the main module, or a root
	//    requirement) never competes with non-root modules, local replacements included.
	child := &packages.Package{PkgPath: "example.org/parent/child", Module: &packages.Module{Path: "example.org/parent/child", Main: true}}
	mainRes := &load.Result{Packages: []*packages.Package{child}}
	prunedMain := preLoadModuleGraph{
		prunedGraph:   true,
		mainModules:   []string{"example.org/parent/child"},
		remoteModules: []remoteGraphModule{{declaredPath: "example.org/parent", effPath: "example.org/parent", effVer: "v1.0.0"}},
	}
	if !verifyRemoteImportCandidates(t.TempDir(), modcache, nil, []*load.Result{mainRes}, prunedMain) {
		t.Fatal("a non-root module never competes with a main-module package in a pruned graph")
	}
	parentRep := t.TempDir()
	if err := os.MkdirAll(filepath.Join(parentRep, "child"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(parentRep, "child", "c.go"), []byte("package child\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	rootChild := &packages.Package{PkgPath: "example.org/parent/child", Module: &packages.Module{Path: "example.org/parent/child", Dir: t.TempDir()}}
	repRes := &load.Result{Packages: []*packages.Package{rootChild}}
	prunedRep := preLoadModuleGraph{
		prunedGraph:       true,
		rootRequires:      map[string]bool{"example.org/parent/child": true},
		localReplaceRoots: []localModuleRoot{{modPath: "example.org/parent", dir: parentRep}},
	}
	if _, _, ok := collectImportCandidateDirs([]*load.Result{repRes}, prunedRep); !ok {
		t.Fatal("a non-root local replacement never competes with a root-supplied package in a pruned graph")
	}
	unpruned := prunedRep
	unpruned.prunedGraph = false
	if _, _, ok := collectImportCandidateDirs([]*load.Result{repRes}, unpruned); ok {
		t.Fatal("unpruned, the replacement's competing package must decline")
	}
}
