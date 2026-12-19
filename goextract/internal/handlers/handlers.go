// Package handlers analyzes each route's handler function body to infer the
// request body, responses (by numeric HTTP status), and path/query parameters
// from the supported typed Gin patterns (GO-05), and to emit diagnostics for the
// lossy cases (untyped query params, dynamic/unresolvable responses) rather than
// guessing or silently dropping (GO-06 / D-05).
//
// Recognized gin-context calls (gated on the resolved receiver package path
// `github.com/gin-gonic/gin`, never the alias text — shared with the route
// recognizer via routes.GinMethod):
//
//	c.ShouldBindJSON(&x)        -> request body type = TypeOf(x)
//	c.ShouldBind(&x)            -> form/multipart body when the bound DTO uses form tags
//	c.FormFile("name")          -> multipart file field on a synthesized request body
//	c.Request.FormFile("name")  -> the same multipart file field through net/http
//	c.PostForm("name")          -> form string field on a synthesized request body
//	c.JSON(http.StatusXxx, y)   -> responses[status] = TypeOf(y); status via go/constant
//	c.Param("name")             -> path param (string, required)
//	c.Query("name")             -> query param (string); control flow may prove required/optional
//	c.DefaultQuery("n", "d")    -> optional query param (string) + default
//	c.GetQuery("name")          -> optional query param (string)
//
// Status numbers come from `go/constant` on the resolved `*types.Const` (e.g.
// http.StatusCreated -> 201), never a hardcoded name->number map.
package handlers

import (
	"go/ast"
	"go/constant"
	"go/token"
	gotypes "go/types"
	"math"
	"mime"
	"net/http"
	"reflect"
	"sort"
	"strconv"
	"strings"

	"github.com/gnr8/goextract/internal/diag"
	"github.com/gnr8/goextract/internal/docs"
	"github.com/gnr8/goextract/internal/facts"
	"github.com/gnr8/goextract/internal/load"
	"github.com/gnr8/goextract/internal/routes"
	"github.com/gnr8/goextract/internal/tags"
	"golang.org/x/tools/go/packages"
)

const maxContextHelperDepth = 32

// CodeFacts is the code-inferred contract for one handler: the request body, the
// responses keyed by status, and the params. This is the ONLY source of these
// facts — there is no annotation/fallback path (AGENTS.md rules 1 & 3).
//
// Summary/Description are the handler's own doc comment read as PLAIN PROSE (rule 0.1
// category 2) — never a directive, never structural. They are carried here rather than
// read at the call site so a route and its prose come from the same resolved decl.
type CodeFacts struct {
	RequestBody            *facts.TypeRef
	RequestBodyRequired    bool
	RequestBodyContentType string
	RequestBodyVariants    []facts.RequestBodyVariantFact
	Responses              []facts.ResponseFact
	Params                 []facts.ParamFact
	Schemas                []facts.SchemaFact
	Summary                string
	Description            string
}

// assignedLocalsCell lazily caches the immutable local-assignment summary for a
// single handler/helper function body so provenance checks do not re-walk the
// body on every query or binding lookup.
type assignedLocalsCell struct {
	computed bool
	locals   *assignedLocals
}

// handlerDecl bundles a handler FuncDecl with its owning package's type info and
// the shared FileSet, so the analyzer can resolve types and positions. pkgPath is
// the owning package's import path, used to disambiguate same-named handlers
// across packages (WR-02).
type handlerDecl struct {
	decl       *ast.FuncDecl
	info       *gotypes.Info
	fset       *token.FileSet
	pkgPath    string
	localsCell *assignedLocalsCell
}

// identityKey is the fully-qualified, position-stable identity of a handler decl
// ("<pkgPath>.<receiver>.<name>@<file>:<line>"), used as a deterministic
// tie-break when two handlers share a bare name (WR-02). It is independent of
// package/file load order, so the chosen survivor is reproducible (GRAPH-02).
func (h handlerDecl) identityKey() string {
	name := ""
	if h.decl != nil && h.decl.Name != nil {
		name = h.decl.Name.Name
	}
	recv := receiverTypeName(h.decl)
	file, line := positionOf(h.fset, declPos(h.decl))
	return h.pkgPath + "." + recv + "." + name + "@" + file + ":" + strconv.FormatUint(uint64(line), 10)
}

// receiverTypeName renders the method receiver's base type name (e.g. "Handler"
// for `func (h *Handler) Foo()`), or "" for a plain function, so two methods of
// the same name on different receivers have distinct identities (WR-02).
func receiverTypeName(fn *ast.FuncDecl) string {
	if fn == nil || fn.Recv == nil || len(fn.Recv.List) == 0 {
		return ""
	}
	t := fn.Recv.List[0].Type
	if star, ok := t.(*ast.StarExpr); ok {
		t = star.X
	}
	if id, ok := t.(*ast.Ident); ok {
		return id.Name
	}
	return ""
}

// declPos returns the declaration's position, or token.NoPos when absent.
func declPos(fn *ast.FuncDecl) token.Pos {
	if fn == nil {
		return token.NoPos
	}
	return fn.Pos()
}

// Index maps handler symbol name -> its declaration across all target packages.
// Built once from the loaded packages and reused for every route.
type Index map[string]handlerDecl

// Analyzer carries the per-invocation context the handler analysis needs — the
// module prefix used to derive module-relative schema ids — alongside the handler
// Index. Threading this state through a struct (instead of package-level globals)
// makes the helper reentrant: two analyses over different modules in one process
// no longer clobber each other's prefix (WR-03), and the setup ordering is
// enforced by construction rather than by call discipline.
type Analyzer struct {
	idx           Index
	declsByObject map[string]handlerDecl
	modulePrefix  string
	ginVersion    string
	collisions    []handlerCollision
	// fieldDocs maps a struct field name's position to that field's own doc comment.
	fieldDocs map[token.Pos]string
	// enumConstsByPkg lazily indexes package string constants once per package
	// instead of rescanning scope.Names() for every named parameter type.
	enumConstsByPkg map[*gotypes.Package]map[*gotypes.TypeName][]*gotypes.Const
}

type handlerCollision struct {
	name    string
	message string
	file    string
	line    uint32
}

type helperBinding struct {
	literal        *facts.LiteralValue
	typeValue      gotypes.Type
	ginContext     bool
	responseWriter bool
	requestBody    bool
	jsonDecoder    bool
}

type helperFrame struct {
	decl     handlerDecl
	bindings map[gotypes.Object]helperBinding
	typeArgs map[*gotypes.TypeParam]gotypes.Type
}

type parameterHint struct {
	schema                 *facts.Type
	schemaKnown            bool
	required               bool
	requiredKnown          bool
	cookieRequired         queryPresenceProof
	cookieRequiredAnalyzed bool
	cookieErrorTest        cookieErrorTest
	defaultValue           *facts.LiteralValue
}

type queryPresenceProof uint8

const (
	queryPresenceUnresolved queryPresenceProof = iota
	queryPresenceOptional
	queryPresenceRequired
)

// cookieErrorTest is the property an absence check observes. A constructed
// error can preserve non-nilness without preserving ErrNoCookie identity, so
// helper traversal must carry the exact property across every boundary.
type cookieErrorTest uint8

const (
	cookieErrorTestUnknown cookieErrorTest = iota
	cookieErrorTestNonNil
	cookieErrorTestNoCookie
)

type queryAccessValue uint8

const (
	queryAccessUnknown queryAccessValue = iota
	queryAccessExact
	queryAccessNormalized
)

type queryResponseState uint8

const (
	queryResponseNone queryResponseState = iota
	queryResponseSuccess
	queryResponseClientError
	queryResponseUncertain
)

type queryPathState struct {
	values   map[gotypes.Object]queryAccessValue
	escaped  map[gotypes.Object]bool
	response queryResponseState
	checked  bool
}

// queryPathOutcome is how one explored path ended. queryPathOpen is the
// deliberate fourth value: a path that wrote no response gnr8 recognizes has
// stated nothing, which is weaker evidence than a path that answered 2xx and is
// not interchangeable with it.
type queryPathOutcome uint8

const (
	queryPathSuccess queryPathOutcome = iota
	queryPathClientError
	queryPathOpen
	queryPathUncertain
)

type queryTerminal struct {
	outcome queryPathOutcome
	checked bool
}

type queryFlow struct {
	next      []queryPathState
	terminals []queryTerminal
}

type untypedQueryRead struct {
	name string
	file string
	line uint32
}

// rawBodyRead retains one routed byte-reader location until the bounded native
// body analysis proves a named decode target or an unchanged application-boundary
// use. Reporting is deferred so one operation is never told that the same read is
// simultaneously resolved and unresolved.
type rawBodyRead struct {
	subject string
	file    string
	line    uint32
	pos     token.Pos
	reason  string
}

type requestBodyEvidence struct {
	ref          facts.TypeRef
	schema       *facts.SchemaFact
	contentTypes []string
	subject      string
	fset         *token.FileSet
	pos          token.Pos
}

type nativeBodyAnalysis struct {
	evidence []requestBodyEvidence
	reads    []rawBodyRead
	resolved map[token.Pos]bool
	issues   []rawBodyRead
}

type contextTraversal struct {
	route                  routes.Route
	cf                     *CodeFacts
	seenParam              map[string]bool
	resolvedParam          map[string]bool
	untypedQueryReads      *[]untypedQueryRead
	formFields             map[string]facts.FieldFact
	boundFormRefs          map[string]bool
	manualFormFields       map[string]bool
	formHasFile            *bool
	hasBodyBind            *bool
	allBodyBindsOptional   *bool
	diagnostics            *diag.Accumulator
	stack                  map[string]bool
	reportedUnresolvedCall map[token.Pos]bool
}

// NewAnalyzer builds an Analyzer from the loaded packages and the target module
// path. The module prefix qualifies handler-inferred schema refs into the 02-01
// module-relative format. Duplicate-name collisions are retained so callers can
// report only the ones that recognized routes actually reference (WR-02).
func NewAnalyzer(res *load.Result, module string, diags *diag.Accumulator) *Analyzer {
	cells := map[*ast.BlockStmt]*assignedLocalsCell{}
	idx, collisions := buildIndex(res, cells)
	return &Analyzer{
		idx:             idx,
		declsByObject:   buildDeclObjectIndex(res, module, cells),
		modulePrefix:    module,
		ginVersion:      loadedPackageModuleVersion(res, routes.GinPkgPath),
		collisions:      collisions,
		fieldDocs:       buildFieldDocIndex(res),
		enumConstsByPkg: map[*gotypes.Package]map[*gotypes.TypeName][]*gotypes.Const{},
	}
}

// buildFieldDocIndex records every struct field's own doc comment by the position of
// each name it declares, which is the position go/types reports for that field.
//
// The text is kept opaque: it is prose about the field, read the way `go doc` reads it
// (AGENTS.md rule 0.1 category 2), and nothing here looks inside it.
func buildFieldDocIndex(res *load.Result) map[token.Pos]string {
	out := map[token.Pos]string{}
	if res == nil {
		return out
	}
	for _, pkg := range res.Packages {
		for _, file := range pkg.Syntax {
			ast.Inspect(file, func(node ast.Node) bool {
				structure, ok := node.(*ast.StructType)
				if !ok || structure.Fields == nil {
					return true
				}
				for _, field := range structure.Fields.List {
					if field.Doc == nil {
						continue
					}
					text := strings.TrimSpace(field.Doc.Text())
					if text == "" {
						continue
					}
					for _, name := range field.Names {
						out[name.Pos()] = text
					}
				}
				return true
			})
		}
	}
	return out
}

// fieldDescription is a bound field's doc comment as parameter prose, with Go's
// leading "FieldName " convention removed the way handler prose removes it.
func (a *Analyzer) fieldDescription(field *gotypes.Var) string {
	text, ok := a.fieldDocs[field.Pos()]
	if !ok {
		return ""
	}
	return docs.StripSymbolName(text, field.Name())
}

// loadedPackageModuleVersion returns the one selected module version that owns a
// loaded package. go/packages gets this from the target module's own resolved
// build list, so renderer behavior follows the code being analyzed rather than
// whichever Gin release gnr8 happened to be developed against.
func loadedPackageModuleVersion(res *load.Result, pkgPath string) string {
	if res == nil {
		return ""
	}
	versions := map[string]bool{}
	packages.Visit(res.Packages, nil, func(pkg *packages.Package) {
		if pkg != nil && pkg.PkgPath == pkgPath && pkg.Module != nil && pkg.Module.Version != "" {
			versions[pkg.Module.Version] = true
		}
	})
	if len(versions) != 1 {
		return ""
	}
	for version := range versions {
		return version
	}
	return ""
}

// Index exposes the underlying handler index (for callers that look up docs or
// build their own per-route flow).
func (a *Analyzer) Index() Index { return a.idx }

// ReportRouteHandlerCollisions emits duplicate-name diagnostics only for names
// that recognized routes actually reference. Helper/helper collisions that never
// affect route extraction are not actionable and stay silent.
func (a *Analyzer) ReportRouteHandlerCollisions(recognized []routes.Route, diags *diag.Accumulator) {
	if diags == nil || len(a.collisions) == 0 {
		return
	}
	routeHandlers := map[string]bool{}
	for _, route := range recognized {
		if route.HandlerKey == "" {
			routeHandlers[route.Handler] = true
		}
	}
	for _, collision := range a.collisions {
		if routeHandlers[collision.name] {
			diags.SourceHandlerAmbiguous(collision.name, collision.message, collision.file, collision.line)
		}
	}
}

// BuildIndex collects every function/method declaration in the target packages,
// keyed by its name, so routes can look up their handler by symbol.
//
// A bare function name is not unique across packages/receivers, so two handlers
// named the same in different packages would otherwise resolve last-write-wins by
// load order — both a correctness bug (wrong body/responses attached to a route)
// and a GRAPH-02 determinism hazard. To remove the load-order dependency, the
// surviving decl for a colliding name is chosen deterministically by its
// fully-qualified identity (package path, then receiver + file:line position), and
// the collision is surfaced as a diagnostic so it is never silent (WR-02).
func BuildIndex(res *load.Result, diags *diag.Accumulator) Index {
	idx, collisions := buildIndex(res, map[*ast.BlockStmt]*assignedLocalsCell{})
	if diags != nil {
		for _, collision := range collisions {
			diags.SourceHandlerAmbiguous(collision.name, collision.message, collision.file, collision.line)
		}
	}
	return idx
}

func localsCellFor(cells map[*ast.BlockStmt]*assignedLocalsCell, body *ast.BlockStmt) *assignedLocalsCell {
	if body == nil {
		return nil
	}
	cell, ok := cells[body]
	if !ok {
		cell = &assignedLocalsCell{}
		cells[body] = cell
	}
	return cell
}

func buildIndex(res *load.Result, cells map[*ast.BlockStmt]*assignedLocalsCell) (Index, []handlerCollision) {
	idx := make(Index)
	var collisions []handlerCollision
	for _, pkg := range res.Packages {
		if pkg.TypesInfo == nil {
			continue
		}
		for _, file := range pkg.Syntax {
			for _, d := range file.Decls {
				fn, ok := d.(*ast.FuncDecl)
				if !ok || fn.Name == nil {
					continue
				}
				cand := handlerDecl{
					decl:       fn,
					info:       pkg.TypesInfo,
					fset:       res.Fset,
					pkgPath:    pkg.PkgPath,
					localsCell: localsCellFor(cells, fn.Body),
				}
				existing, dup := idx[fn.Name.Name]
				if !dup {
					idx[fn.Name.Name] = cand
					continue
				}
				// Deterministic tie-break: keep the candidate whose fully-qualified
				// identity sorts first, independent of package/file iteration order.
				winner, loser := existing, cand
				if cand.identityKey() < existing.identityKey() {
					winner, loser = cand, existing
				}
				idx[fn.Name.Name] = winner
				file, line := positionOf(loser.fset, declPos(loser.decl))
				collisions = append(collisions, handlerCollision{
					name: fn.Name.Name,
					message: "duplicate handler name '" + fn.Name.Name + "': also declared at " +
						loser.identityKey() + "; route lookups by bare name are ambiguous, " +
						"keeping " + winner.identityKey() + " deterministically — qualify the " +
						"handler or disambiguate the route (WR-02)",
					file: file,
					line: line,
				})
			}
		}
	}
	return idx, collisions
}

func buildDeclObjectIndex(res *load.Result, module string, cells map[*ast.BlockStmt]*assignedLocalsCell) map[string]handlerDecl {
	out := make(map[string]handlerDecl)
	if res == nil {
		return out
	}
	for _, pkg := range modulePackages(res, module) {
		if pkg.TypesInfo == nil {
			continue
		}
		for _, file := range pkg.Syntax {
			for _, d := range file.Decls {
				fn, ok := d.(*ast.FuncDecl)
				if !ok || fn.Name == nil {
					continue
				}
				decl := handlerDecl{
					decl:       fn,
					info:       pkg.TypesInfo,
					fset:       res.Fset,
					pkgPath:    pkg.PkgPath,
					localsCell: localsCellFor(cells, fn.Body),
				}
				key := ""
				if obj, ok := pkg.TypesInfo.Defs[fn.Name].(*gotypes.Func); ok {
					key = routes.FuncObjectKey(obj)
				}
				if key == "" {
					key = funcDeclObjectKey(pkg.PkgPath, fn.Name.Pos())
				}
				out[key] = decl
			}
		}
	}
	return out
}

// modulePackages includes imported packages that belong to the target module,
// even when route loading was scoped to a narrower package pattern. Third-party
// dependencies are deliberately excluded: traversing their source would make
// extraction depend on dependency internals rather than the application's
// contract source.
func modulePackages(res *load.Result, module string) []*packages.Package {
	if res == nil {
		return nil
	}
	seen := map[string]bool{}
	out := []*packages.Package{}
	var visit func(*packages.Package)
	visit = func(pkg *packages.Package) {
		if pkg == nil || seen[pkg.ID] {
			return
		}
		seen[pkg.ID] = true
		if moduleOwnsPackage(module, pkg.PkgPath) {
			out = append(out, pkg)
		}
		for _, imported := range pkg.Imports {
			visit(imported)
		}
	}
	for _, pkg := range res.Packages {
		visit(pkg)
	}
	return out
}

func moduleOwnsPackage(module, pkgPath string) bool {
	if module == "" || pkgPath == "" {
		return false
	}
	return pkgPath == module || strings.HasPrefix(pkgPath, module+"/")
}

func funcDeclObjectKey(pkgPath string, pos token.Pos) string {
	if pkgPath == "" || !pos.IsValid() {
		return ""
	}
	return pkgPath + "@" + strconv.FormatInt(int64(pos), 10)
}

func funcObjectKey(fn *gotypes.Func) string {
	return routes.FuncObjectKey(fn)
}

func (a *Analyzer) moduleOwnedCallee(fn *gotypes.Func) (handlerDecl, bool) {
	if fn == nil || fn.Pkg() == nil || !moduleOwnsPackage(a.modulePrefix, fn.Pkg().Path()) {
		return handlerDecl{}, false
	}
	callee, ok := a.declsByObject[funcObjectKey(fn)]
	if !ok || callee.decl == nil || callee.decl.Body == nil {
		return handlerDecl{}, false
	}
	return callee, true
}

func (a *Analyzer) analyzeContextHelperCall(
	caller helperFrame,
	call *ast.CallExpr,
	inherited parameterHint,
	depth int,
	traversal *contextTraversal,
) {
	if traversal == nil || !frameCallPassesGinContext(caller, call) {
		return
	}
	fn := calledFuncObject(caller.decl.info, call.Fun)
	callee, ok := a.moduleOwnedCallee(fn)
	if !ok {
		reason := "callee source is not available in the loaded module"
		if fn != nil && fn.Pkg() != nil && !moduleOwnsPackage(a.modulePrefix, fn.Pkg().Path()) {
			reason = "callee belongs to external package " + fn.Pkg().Path()
		}
		a.reportContextTraversalStop(caller, call, traversal, reason)
		return
	}
	if depth >= maxContextHelperDepth {
		a.reportContextTraversalStop(caller, call, traversal, "helper traversal exceeded the deterministic depth limit of 32")
		return
	}
	key := callee.identityKey()
	if traversal.stack[key] {
		a.reportContextTraversalStop(caller, call, traversal, "cycle detected while traversing module-owned helpers")
		return
	}

	next := helperFrame{
		decl:     callee,
		bindings: helperCallBindings(caller, call, fn),
	}
	hint := helperCallHint(caller, call, inherited)
	traversal.stack[key] = true
	defer delete(traversal.stack, key)

	optionalBindPositions := collectOptionalBindPositions(next)
	for name, field := range a.multipartFileMapFieldsInFrame(next, traversal.route, traversal.diagnostics) {
		traversal.formFields[name] = field
		traversal.manualFormFields[name] = true
		*traversal.formHasFile = true
	}
	ast.Inspect(callee.decl.Body, func(node ast.Node) bool {
		nested, ok := node.(*ast.CallExpr)
		if !ok {
			return true
		}
		name, recvPkg, ginCall := routes.GinMethod(callee.info, nested)
		if ginCall && recvPkg == routes.GinPkgPath && isRoutedGinContextCall(next, nested) {
			a.analyzeTraversedGinCall(next, nested, name, hint, optionalBindPositions, traversal)
			return true
		}
		if pname, matched, resolved := requestHeaderGetInFrame(next, nested); matched {
			if resolved {
				a.addTraversedParameter(traversal, requestParameter(
					pname,
					"header",
					requestAccessRequired(next, nested, "GetHeader"),
					facts.PrimitiveType(facts.StringPrim()),
					callee.fset,
					nested.Pos(),
				), true)
			} else {
				a.reportDynamicParameterName(next, nested, traversal, "Request.Header.Get")
			}
		}
		if pname, matched, resolved := requestCookieInFrame(next, nested); matched {
			if resolved {
				required := requestAccessRequired(next, nested, "Cookie")
				if !required && hint.cookieRequiredAnalyzed {
					reachesCaller, known := readErrorReachesCaller(next, nested, hint.cookieErrorTest)
					if reachesCaller {
						required = hint.cookieRequired == queryPresenceRequired
					}
					if !known || (reachesCaller && hint.cookieRequired == queryPresenceUnresolved) {
						a.reportCookieRequirednessUnresolved(next, nested, pname, traversal)
					}
				}
				a.addTraversedParameter(traversal, requestParameter(
					pname,
					"cookie",
					required,
					facts.PrimitiveType(facts.StringPrim()),
					callee.fset,
					nested.Pos(),
				), true)
			} else {
				a.reportDynamicParameterName(next, nested, traversal, "Request.Cookie")
			}
		}
		if name, matched, resolved := requestFormFileInFrame(next, nested); matched {
			if resolved {
				addTraversedMultipartFileField(name, traversal)
			} else {
				a.reportDynamicBodyFieldName(next, nested, traversal, "Request.FormFile")
			}
		}
		if frameCallPassesGinContext(next, nested) {
			a.analyzeContextHelperCall(next, nested, hint, depth+1, traversal)
		}
		return true
	})
}

func (a *Analyzer) reportContextTraversalStop(
	caller helperFrame,
	call *ast.CallExpr,
	traversal *contextTraversal,
	reason string,
) {
	if traversal.diagnostics == nil || traversal.reportedUnresolvedCall[call.Pos()] {
		return
	}
	traversal.reportedUnresolvedCall[call.Pos()] = true
	subject := selectorName(call.Fun)
	if subject == "" {
		subject = "dynamic helper"
	}
	file, line := positionOf(caller.decl.fset, call.Pos())
	traversal.diagnostics.RequestParameterUnresolved(
		subject,
		traversal.route.Method,
		untypedRouteLabel(traversal.route),
		reason,
		file,
		line,
	)
}

func helperCallBindings(caller helperFrame, call *ast.CallExpr, fn *gotypes.Func) map[gotypes.Object]helperBinding {
	out := map[gotypes.Object]helperBinding{}
	if fn == nil {
		return out
	}
	sig, ok := gotypes.Unalias(fn.Type()).(*gotypes.Signature)
	if !ok || sig.Params() == nil {
		return out
	}
	for index, arg := range call.Args {
		if index >= sig.Params().Len() {
			break
		}
		out[sig.Params().At(index)] = helperBindingFromExpr(caller, arg)
	}
	return out
}

func helperFrameForCall(caller helperFrame, call *ast.CallExpr, fn *gotypes.Func, callee handlerDecl) helperFrame {
	return helperFrame{
		decl:     callee,
		bindings: helperCallBindings(caller, call, fn),
		typeArgs: helperCallTypeArguments(caller.decl.info, call, fn),
	}
}

func helperCallTypeArguments(info *gotypes.Info, call *ast.CallExpr, fn *gotypes.Func) map[*gotypes.TypeParam]gotypes.Type {
	out := map[*gotypes.TypeParam]gotypes.Type{}
	if info == nil || call == nil || fn == nil {
		return out
	}
	signature, ok := gotypes.Unalias(fn.Type()).(*gotypes.Signature)
	if !ok || signature.TypeParams() == nil || signature.TypeParams().Len() == 0 {
		return out
	}
	typeArgs := callTypeArgs(info, call)
	if len(typeArgs) == 0 {
		if ident := calledFunctionIdent(call.Fun); ident != nil {
			if instance, exists := info.Instances[ident]; exists {
				for index := 0; index < instance.TypeArgs.Len(); index++ {
					typeArgs = append(typeArgs, instance.TypeArgs.At(index))
				}
			}
		}
	}
	for index := 0; index < signature.TypeParams().Len() && index < len(typeArgs); index++ {
		out[signature.TypeParams().At(index)] = typeArgs[index]
	}
	return out
}

func calledFunctionIdent(expr ast.Expr) *ast.Ident {
	switch value := expr.(type) {
	case *ast.IndexExpr:
		return calledFunctionIdent(value.X)
	case *ast.IndexListExpr:
		return calledFunctionIdent(value.X)
	case *ast.Ident:
		return value
	case *ast.SelectorExpr:
		return value.Sel
	default:
		return nil
	}
}

func helperBindingFromExpr(frame helperFrame, expr ast.Expr) helperBinding {
	binding := helperBinding{typeValue: frameTypeOf(frame, expr)}
	if value := frameLiteralValue(frame, expr); value != nil {
		binding.literal = value
	}
	// Provenance is recomputed from the argument in this frame. Copying the
	// caller's flags would let a reassigned parameter regain its original value
	// merely by being passed to another helper.
	binding.ginContext = isRoutedGinContextExpr(frame, expr)
	binding.responseWriter = isGinResponseWriterExpr(frame, expr)
	binding.requestBody = isRoutedRequestBodyExpr(frame, expr)
	binding.jsonDecoder = isRoutedJSONDecoderExpr(frame, expr)
	return binding
}

func frameCallPassesGinContext(frame helperFrame, call *ast.CallExpr) bool {
	if call == nil || frame.decl.info == nil {
		return false
	}
	for _, arg := range call.Args {
		if isRoutedGinContextExpr(frame, arg) {
			return true
		}
	}
	return false
}

func frameTypeOf(frame helperFrame, expr ast.Expr) gotypes.Type {
	if expr == nil || frame.decl.info == nil {
		return nil
	}
	if id, ok := expr.(*ast.Ident); ok {
		if object := frame.decl.info.ObjectOf(id); object != nil {
			if binding, exists := frame.bindings[object]; exists && binding.typeValue != nil && frameObjectKeepsInitialValue(frame, object) {
				return concreteFrameType(binding.typeValue, frame.typeArgs)
			}
		}
	}
	return concreteFrameType(frame.decl.info.TypeOf(expr), frame.typeArgs)
}

func concreteFrameType(t gotypes.Type, arguments map[*gotypes.TypeParam]gotypes.Type) gotypes.Type {
	if t == nil || len(arguments) == 0 {
		return t
	}
	switch value := gotypes.Unalias(t).(type) {
	case *gotypes.TypeParam:
		if concrete := arguments[value]; concrete != nil {
			return concrete
		}
	case *gotypes.Pointer:
		return gotypes.NewPointer(concreteFrameType(value.Elem(), arguments))
	case *gotypes.Slice:
		return gotypes.NewSlice(concreteFrameType(value.Elem(), arguments))
	case *gotypes.Array:
		return gotypes.NewArray(concreteFrameType(value.Elem(), arguments), value.Len())
	case *gotypes.Map:
		return gotypes.NewMap(
			concreteFrameType(value.Key(), arguments),
			concreteFrameType(value.Elem(), arguments),
		)
	}
	return t
}

func frameLiteralValue(frame helperFrame, expr ast.Expr) *facts.LiteralValue {
	if expr == nil || frame.decl.info == nil {
		return nil
	}
	if id, ok := expr.(*ast.Ident); ok {
		object := frame.decl.info.ObjectOf(id)
		if binding, exists := frame.bindings[object]; exists && binding.literal != nil && frameObjectKeepsInitialValue(frame, object) {
			return binding.literal
		}
	}
	return literalValue(frame.decl.info, expr)
}

func frameStringValue(frame helperFrame, expr ast.Expr) (string, bool) {
	return literalStringValue(frameLiteralValue(frame, expr))
}

// frameObjectKeepsInitialValue is the conservative boundary for exact caller
// values. A helper parameter begins with its argument, but after any assignment
// the value at a later use is control-flow dependent. Until that assignment is
// proved at the use site, the caller's literal cannot be reused as the answer.
func frameObjectKeepsInitialValue(frame helperFrame, object gotypes.Object) bool {
	if object == nil {
		return false
	}
	locals := assignedLocalsOf(frame)
	return !locals.rebound[object] && len(locals.values[object]) == 0
}

func literalStringValue(value *facts.LiteralValue) (string, bool) {
	if value == nil || value.Type != "string" {
		return "", false
	}
	text, ok := value.Value.(string)
	return text, ok
}

func helperCallHint(frame helperFrame, call *ast.CallExpr, inherited parameterHint) parameterHint {
	hint := inherited
	if !hint.schemaKnown {
		if schema, ok := queryHelperSchema(frame.decl.info.TypeOf(call), call); ok {
			hint.schema = &schema
			hint.schemaKnown = true
		}
	}
	if hint.defaultValue == nil {
		hint.defaultValue = queryHelperDefaultFromArgs(frame.decl.info, call, signatureOf(frame.decl.info, call.Fun))
	}
	if !hint.requiredKnown {
		name := strings.ToLower(selectorName(call.Fun))
		switch {
		case strings.Contains(name, "optional") || hint.defaultValue != nil:
			hint.requiredKnown = true
			hint.required = false
		case strings.Contains(name, "required") || helperReturnsError(frame.decl.info, call):
			hint.requiredKnown = true
			hint.required = true
		}
	}
	// Recomputed at every error-returning hop rather than frozen at the first.
	// The frame that consumes a failed read is the nearest one whose call can
	// carry it, so an outer caller's branch must not outrank the branch actually
	// beside the read. Where a hop forwards the failure, the inherited outcome
	// stands but the test changes to the property this frame must observe before
	// forwarding; readErrorReachesCaller proves each boundary independently.
	if helperReturnsError(frame.decl.info, call) {
		requiredness, errorTest, consumed := cookieRequirednessFromCaller(frame, call, inherited.cookieErrorTest)
		hint.cookieErrorTest = errorTest
		if consumed {
			hint.cookieRequired = requiredness
			hint.cookieRequiredAnalyzed = true
		}
	}
	return hint
}

func (a *Analyzer) analyzeTraversedGinCall(
	frame helperFrame,
	call *ast.CallExpr,
	method string,
	hint parameterHint,
	optionalBindPositions map[token.Pos]bool,
	traversal *contextTraversal,
) {
	switch method {
	case "Param":
		if name, ok := frameCallStringArg(frame, call, 0); ok {
			schema := facts.PrimitiveType(facts.StringPrim())
			if hint.schemaKnown && hint.schema != nil {
				schema = *hint.schema
			}
			a.addTraversedParameter(traversal, requestParameter(name, "path", true, schema, frame.decl.fset, call.Pos()), true)
		} else {
			a.reportDynamicParameterName(frame, call, traversal, method)
		}
	case "Query", "DefaultQuery", "GetQuery", "QueryArray", "GetQueryArray", "QueryMap", "GetQueryMap":
		name, ok := frameCallStringArg(frame, call, 0)
		if !ok {
			a.reportDynamicParameterName(frame, call, traversal, method)
			return
		}
		if method == "Query" && !hint.requiredKnown {
			switch queryRequiredness(frame, name) {
			case queryPresenceOptional:
				hint.requiredKnown = true
				hint.required = false
			case queryPresenceRequired:
				hint.requiredKnown = true
				hint.required = true
			}
		}
		param := parameterFromGinAccess(frame.decl.info, method, name, frame.decl.fset, call, hint)
		resolved := method != "Query" || hint.schemaKnown || hint.requiredKnown || hint.defaultValue != nil
		a.addTraversedParameter(traversal, param, resolved)
		if method == "Query" && !hint.requiredKnown && traversal.diagnostics != nil {
			file, line := positionOf(frame.decl.fset, call.Pos())
			*traversal.untypedQueryReads = append(*traversal.untypedQueryReads, untypedQueryRead{name: name, file: file, line: line})
		}
	case "GetHeader":
		if name, ok := frameCallStringArg(frame, call, 0); ok {
			schema := facts.PrimitiveType(facts.StringPrim())
			if hint.schemaKnown && hint.schema != nil {
				schema = *hint.schema
			}
			// Requiredness comes from the read's own frame, the same proof a direct
			// GetHeader gets. The helper's signature is deliberately not consulted:
			// GetHeader answers absence with an empty string, so an error-returning
			// helper reports some other failure unless it converts that empty read
			// itself — which requestAccessRequired already reads.
			required := requestAccessRequired(frame, call, method)
			a.addTraversedParameter(traversal, requestParameter(name, "header", required, schema, frame.decl.fset, call.Pos()), true)
		} else {
			a.reportDynamicParameterName(frame, call, traversal, method)
		}
	case "Cookie":
		if name, ok := frameCallStringArg(frame, call, 0); ok {
			schema := facts.PrimitiveType(facts.StringPrim())
			if hint.schemaKnown && hint.schema != nil {
				schema = *hint.schema
			}
			required := requestAccessRequired(frame, call, method)
			if !required && hint.cookieRequiredAnalyzed {
				reachesCaller, known := readErrorReachesCaller(frame, call, hint.cookieErrorTest)
				if reachesCaller {
					required = hint.cookieRequired == queryPresenceRequired
				}
				if !known || (reachesCaller && hint.cookieRequired == queryPresenceUnresolved) {
					a.reportCookieRequirednessUnresolved(frame, call, name, traversal)
				}
			}
			a.addTraversedParameter(traversal, requestParameter(name, "cookie", required, schema, frame.decl.fset, call.Pos()), true)
		} else {
			a.reportDynamicParameterName(frame, call, traversal, method)
		}
	case "JSONP":
		// Gin itself reads this query parameter to select JSON or padded
		// JavaScript; the handler does not need a separate Query call.
		a.addTraversedParameter(traversal, queryParam("callback", frame.decl.fset, call.Pos()), true)
	case "ShouldBindQuery", "BindQuery":
		a.addBoundParameters(frame, call, "query", traversal.cf, traversal.seenParam, traversal.resolvedParam, traversal.route, traversal.diagnostics)
	case "ShouldBindHeader", "BindHeader":
		a.addBoundParameters(frame, call, "header", traversal.cf, traversal.seenParam, traversal.resolvedParam, traversal.route, traversal.diagnostics)
	case "ShouldBindUri", "BindUri":
		a.addBoundParameters(frame, call, "path", traversal.cf, traversal.seenParam, traversal.resolvedParam, traversal.route, traversal.diagnostics)
	case "ShouldBindJSON", "BindJSON", "ShouldBindBodyWithJSON":
		a.setTraversedRequestBody(frame, call, "application/json", optionalBindPositions, traversal)
	case "ShouldBind", "Bind", "ShouldBindWith", "BindWith", "MustBindWith", "ShouldBindBodyWith":
		switch explicitBindingName(frame.decl.info, call) {
		case "Query":
			a.addBoundParameters(frame, call, "query", traversal.cf, traversal.seenParam, traversal.resolvedParam, traversal.route, traversal.diagnostics)
			return
		case "Header":
			a.addBoundParameters(frame, call, "header", traversal.cf, traversal.seenParam, traversal.resolvedParam, traversal.route, traversal.diagnostics)
			return
		}
		bound := boundTypeFromCall(frame, call)
		contentType := bindContentType(method, frame.decl.info, call, bound)
		if isFormContentType(contentType) {
			refID, ok := a.addBoundFormFields(
				frame,
				call,
				traversal.formFields,
				traversal.route,
				traversal.diagnostics,
			)
			if !ok {
				if traversal.diagnostics != nil {
					file, line := positionOf(frame.decl.fset, call.Pos())
					traversal.diagnostics.RequestBodyUnresolved(
						method,
						traversal.route.Method,
						untypedRouteLabel(traversal.route),
						"binding target does not resolve to a form object",
						file,
						line,
					)
				}
				return
			}
			if refID != "" {
				traversal.boundFormRefs[refID] = true
			}
			if contentType == "multipart/form-data" {
				*traversal.formHasFile = true
			}
			*traversal.hasBodyBind = true
			if !optionalBindPositions[call.Pos()] {
				*traversal.allBodyBindsOptional = false
			}
			return
		}
		if contentType == "" {
			a.reportTraversedUnresolvedBody(frame, call, traversal, method, "binding media type is selected dynamically or is unsupported")
			return
		}
		a.setTraversedRequestBody(frame, call, contentType, optionalBindPositions, traversal)
	case "FormFile":
		if name, ok := frameCallStringArg(frame, call, 0); ok {
			addTraversedMultipartFileField(name, traversal)
		} else {
			a.reportDynamicBodyFieldName(frame, call, traversal, method)
		}
	case "PostForm", "DefaultPostForm", "GetPostForm", "PostFormArray", "GetPostFormArray":
		if name, ok := frameCallStringArg(frame, call, 0); ok {
			traversal.manualFormFields[name] = true
			if _, exists := traversal.formFields[name]; !exists {
				field := formField(
					name,
					formAccessSchema(method),
					requestAccessRequired(frame, call, method),
				)
				if method == "DefaultPostForm" && len(call.Args) > 1 {
					field.Meta = &facts.FieldMeta{Default: frameLiteralValue(frame, call.Args[1])}
				}
				traversal.formFields[name] = field
			}
		} else {
			a.reportDynamicBodyFieldName(frame, call, traversal, method)
		}
	case "PostFormMap", "GetPostFormMap":
		a.reportTraversedUnresolvedBody(frame, call, traversal, method, formMapUnrepresentable)
	case "BindXML", "ShouldBindXML", "ShouldBindBodyWithXML",
		"BindYAML", "ShouldBindYAML", "ShouldBindBodyWithYAML",
		"BindTOML", "ShouldBindTOML", "ShouldBindBodyWithTOML",
		"BindPlain", "ShouldBindPlain", "ShouldBindBodyWithPlain":
		a.reportTraversedUnresolvedBody(frame, call, traversal, method, unsupportedGinBodyBindingReason(method))
	}
}

func (a *Analyzer) reportCookieRequirednessUnresolved(
	frame helperFrame,
	call *ast.CallExpr,
	name string,
	traversal *contextTraversal,
) {
	if traversal == nil || traversal.diagnostics == nil || traversal.reportedUnresolvedCall[call.Pos()] {
		return
	}
	traversal.reportedUnresolvedCall[call.Pos()] = true
	file, line := positionOf(frame.decl.fset, call.Pos())
	traversal.diagnostics.CookieRequirednessUnresolved(
		name,
		traversal.route.Method,
		untypedRouteLabel(traversal.route),
		file,
		line,
	)
}

func addTraversedMultipartFileField(name string, traversal *contextTraversal) {
	if traversal == nil {
		return
	}
	addMultipartFileField(
		traversal.formFields,
		traversal.manualFormFields,
		traversal.formHasFile,
		name,
	)
}

// setTraversedRequestBody publishes a body a helper binds. contentType is always a
// media type the caller already proved: a binder gnr8 cannot read is diagnosed at
// the call site and never reaches here, so this function has one path, not two.
func (a *Analyzer) setTraversedRequestBody(
	frame helperFrame,
	call *ast.CallExpr,
	contentType string,
	optionalBindPositions map[token.Pos]bool,
	traversal *contextTraversal,
) {
	bound := boundTypeFromCall(frame, call)
	id, ok := a.namedTypeID(bound)
	if !ok {
		if !isTypeParameter(bound) && traversal.diagnostics != nil {
			file, line := positionOf(frame.decl.fset, call.Pos())
			traversal.diagnostics.RequestBodyUnresolved(
				selectorName(call.Fun),
				traversal.route.Method,
				untypedRouteLabel(traversal.route),
				"binding target does not resolve to a named schema",
				file,
				line,
			)
		}
		return
	}
	a.setRequestBodyFact(
		traversal.cf,
		&facts.TypeRef{RefID: id},
		contentType,
		traversal.route,
		traversal.diagnostics,
		frame.decl.fset,
		call.Pos(),
		selectorName(call.Fun),
	)
	*traversal.hasBodyBind = true
	if !optionalBindPositions[call.Pos()] {
		*traversal.allBodyBindsOptional = false
	}
}

func isTypeParameter(t gotypes.Type) bool {
	if t == nil {
		return false
	}
	if pointer, ok := gotypes.Unalias(t).(*gotypes.Pointer); ok {
		t = pointer.Elem()
	}
	_, ok := gotypes.Unalias(t).(*gotypes.TypeParam)
	return ok
}

func boundTypeFromCall(frame helperFrame, call *ast.CallExpr) gotypes.Type {
	if call == nil || len(call.Args) == 0 {
		return nil
	}
	expr := call.Args[0]
	if unary, ok := expr.(*ast.UnaryExpr); ok && unary.Op == token.AND {
		expr = unary.X
	}
	t := frameTypeOf(frame, expr)
	if t == nil {
		return nil
	}
	if pointer, ok := gotypes.Unalias(t).(*gotypes.Pointer); ok {
		return pointer.Elem()
	}
	return t
}

func frameCallStringArg(frame helperFrame, call *ast.CallExpr, index int) (string, bool) {
	if call == nil || index >= len(call.Args) {
		return "", false
	}
	return frameStringValue(frame, call.Args[index])
}

func (a *Analyzer) addTraversedParameter(traversal *contextTraversal, param facts.ParamFact, resolved bool) {
	a.addExtractedParameter(
		traversal.cf,
		traversal.seenParam,
		traversal.resolvedParam,
		param,
		resolved,
		traversal.route,
		traversal.diagnostics,
	)
}

func (a *Analyzer) reportDynamicParameterName(
	frame helperFrame,
	call *ast.CallExpr,
	traversal *contextTraversal,
	method string,
) {
	if traversal.diagnostics == nil {
		return
	}
	file, line := positionOf(frame.decl.fset, call.Pos())
	traversal.diagnostics.RequestParameterUnresolved(
		method,
		traversal.route.Method,
		untypedRouteLabel(traversal.route),
		"parameter name is dynamic",
		file,
		line,
	)
}

func (a *Analyzer) reportDynamicBodyFieldName(
	frame helperFrame,
	call *ast.CallExpr,
	traversal *contextTraversal,
	method string,
) {
	reason := "form field name is dynamic"
	if method == "FormFile" || method == "Request.FormFile" {
		reason = "multipart field name is dynamic"
	}
	a.reportTraversedUnresolvedBody(frame, call, traversal, method, reason)
}

func (a *Analyzer) reportTraversedUnresolvedBody(
	frame helperFrame,
	call *ast.CallExpr,
	traversal *contextTraversal,
	subject string,
	reason string,
) {
	if traversal.diagnostics == nil {
		return
	}
	file, line := positionOf(frame.decl.fset, call.Pos())
	traversal.diagnostics.RequestBodyUnresolved(
		subject,
		traversal.route.Method,
		untypedRouteLabel(traversal.route),
		reason,
		file,
		line,
	)
}

// multipartFileMapFields recognizes literal keys read from the File map of a
// multipart.Form returned by Gin. A literal key is a bounded repeated-file
// contract; a computed key can select an unbounded set and is diagnosed.
func (a *Analyzer) multipartFileMapFields(
	frame helperFrame,
	route routes.Route,
	diags *diag.Accumulator,
) map[string]facts.FieldFact {
	return a.multipartFileMapFieldsInFrame(frame, route, diags)
}

func (a *Analyzer) multipartFileMapFieldsInFrame(
	frame helperFrame,
	route routes.Route,
	diags *diag.Accumulator,
) map[string]facts.FieldFact {
	fields := map[string]facts.FieldFact{}
	formVars := multipartFormResultVars(frame)
	if len(formVars) == 0 || frame.decl.decl == nil || frame.decl.decl.Body == nil {
		return fields
	}
	ast.Inspect(frame.decl.decl.Body, func(node ast.Node) bool {
		index, ok := node.(*ast.IndexExpr)
		if !ok {
			return true
		}
		selector, ok := index.X.(*ast.SelectorExpr)
		if !ok || selector.Sel == nil || selector.Sel.Name != "File" {
			return true
		}
		base, ok := selector.X.(*ast.Ident)
		if !ok || !formVars[frame.decl.info.ObjectOf(base)] {
			return true
		}
		name, resolved := frameStringValue(frame, index.Index)
		if !resolved {
			if diags != nil {
				file, line := positionOf(frame.decl.fset, index.Pos())
				diags.RequestBodyUnresolved(
					"multipart file map",
					route.Method,
					untypedRouteLabel(route),
					"multipart file field name is dynamic",
					file,
					line,
				)
			}
			return true
		}
		fields[name] = formField(
			name,
			facts.ArrayType(facts.PrimitiveType(facts.BytesPrim())),
			false,
		)
		return true
	})
	return fields
}

func multipartFormResultVars(frame helperFrame) map[gotypes.Object]bool {
	h := frame.decl
	vars := map[gotypes.Object]bool{}
	if h.decl == nil || h.decl.Body == nil || h.info == nil {
		return vars
	}
	ast.Inspect(h.decl.Body, func(node ast.Node) bool {
		assign, ok := node.(*ast.AssignStmt)
		if !ok || len(assign.Rhs) != 1 || len(assign.Lhs) == 0 {
			return true
		}
		call, ok := assign.Rhs[0].(*ast.CallExpr)
		if !ok {
			return true
		}
		name, recvPkg, ok := routes.GinMethod(h.info, call)
		if !ok || recvPkg != routes.GinPkgPath || name != "MultipartForm" || !isRoutedGinContextCall(frame, call) {
			return true
		}
		if ident, ok := assign.Lhs[0].(*ast.Ident); ok {
			if object := h.info.ObjectOf(ident); object != nil {
				vars[object] = true
			}
		}
		return true
	})
	return vars
}

// queryRequiredness proves whether a direct Query read is required or optional
// by following the function's native control flow twice: once with the value
// absent and once with it present. Unknown conditions are explored on both
// branches. A proof is retained only when every absent path agrees; mixed,
// unsupported, or helper-controlled paths deliberately remain unresolved.
//
// Requiredness needs every absent path to answer 4xx. Optionality needs every
// absent path to answer a status gnr8 read, not merely to reach the end of the
// function: a path may answer through a writer this analysis does not follow
// (c.Writer, a gin method gnr8 does not name), and silence there is not evidence
// of success. Both proofs additionally need one present path that does not reject
// the value, so a handler that fails either way proves nothing.
func queryRequiredness(frame helperFrame, name string) queryPresenceProof {
	if frame.decl.decl == nil || frame.decl.decl.Body == nil || frame.decl.info == nil ||
		!frameReadsDirectQuery(frame, name) {
		return queryPresenceUnresolved
	}
	escaped := escapedQueryValues(frame.decl)
	absent := analyzeQueryStatements(frame, name, false, frame.decl.decl.Body.List, []queryPathState{newQueryPathState(escaped)})
	present := analyzeQueryStatements(frame, name, true, frame.decl.decl.Body.List, []queryPathState{newQueryPathState(escaped)})
	absent.terminals = append(absent.terminals, terminalQueryStates(absent.next)...)
	present.terminals = append(present.terminals, terminalQueryStates(present.next)...)

	if allQueryTerminals(absent.terminals, queryPathClientError, false) &&
		hasQueryContinuation(present.terminals) {
		return queryPresenceRequired
	}
	if allQueryTerminals(absent.terminals, queryPathSuccess, true) &&
		hasQueryContinuation(present.terminals) {
		return queryPresenceOptional
	}
	return queryPresenceUnresolved
}

func newQueryPathState(escaped map[gotypes.Object]bool) queryPathState {
	return queryPathState{values: map[gotypes.Object]queryAccessValue{}, escaped: escaped}
}

// escapedQueryValues collects the locals whose value can change through a write
// this analysis never sees: the address is taken, or a function literal captures
// and assigns them. Their tracked access value would otherwise survive that write,
// so a value a helper fills in still reads as the absent one — which turns an
// unreachable rejection branch into a proof that the parameter is required.
func escapedQueryValues(h handlerDecl) map[gotypes.Object]bool {
	escaped := map[gotypes.Object]bool{}
	ast.Inspect(h.decl.Body, func(node ast.Node) bool {
		switch current := node.(type) {
		case *ast.UnaryExpr:
			if current.Op == token.AND {
				markEscapedQueryValue(h.info, current.X, escaped)
			}
		case *ast.FuncLit:
			if current.Body == nil {
				return true
			}
			ast.Inspect(current.Body, func(inner ast.Node) bool {
				switch assign := inner.(type) {
				case *ast.AssignStmt:
					for _, lhs := range assign.Lhs {
						markEscapedQueryValue(h.info, lhs, escaped)
					}
				case *ast.IncDecStmt:
					markEscapedQueryValue(h.info, assign.X, escaped)
				}
				return true
			})
		}
		return true
	})
	return escaped
}

func markEscapedQueryValue(info *gotypes.Info, expr ast.Expr, escaped map[gotypes.Object]bool) {
	ident, ok := expr.(*ast.Ident)
	if !ok || info == nil {
		return
	}
	if object := info.ObjectOf(ident); object != nil {
		escaped[object] = true
	}
}

func frameReadsDirectQuery(frame helperFrame, name string) bool {
	found := false
	ast.Inspect(frame.decl.decl.Body, func(node ast.Node) bool {
		if found {
			return false
		}
		if _, ok := node.(*ast.FuncLit); ok {
			return false
		}
		call, ok := node.(*ast.CallExpr)
		if !ok {
			return true
		}
		method, recvPkg, ok := routes.GinMethod(frame.decl.info, call)
		if ok && recvPkg == routes.GinPkgPath && method == "Query" && isRoutedGinContextCall(frame, call) {
			queryName, resolved := frameCallStringArg(frame, call, 0)
			found = resolved && queryName == name
		}
		return !found
	})
	return found
}

const maxQueryFlowPaths = 128

func analyzeQueryStatements(
	frame helperFrame,
	name string,
	present bool,
	statements []ast.Stmt,
	initial []queryPathState,
) queryFlow {
	flow := queryFlow{next: initial}
	for _, statement := range statements {
		if len(flow.next) == 0 {
			break
		}
		next := make([]queryPathState, 0, len(flow.next))
		for _, state := range flow.next {
			step := analyzeQueryStatement(frame, name, present, statement, state)
			next = append(next, step.next...)
			flow.terminals = append(flow.terminals, step.terminals...)
		}
		if len(next) > maxQueryFlowPaths {
			flow.terminals = append(flow.terminals, queryTerminal{outcome: queryPathUncertain})
			next = next[:maxQueryFlowPaths]
		}
		flow.next = next
	}
	return flow
}

func analyzeQueryStatement(
	frame helperFrame,
	name string,
	present bool,
	statement ast.Stmt,
	state queryPathState,
) queryFlow {
	switch node := statement.(type) {
	case *ast.BlockStmt:
		return analyzeQueryStatements(frame, name, present, node.List, []queryPathState{state})
	case *ast.AssignStmt:
		updateQueryResponse(frame, node, &state)
		assignQueryValues(frame, name, node, &state)
		return queryFlow{next: []queryPathState{state}}
	case *ast.DeclStmt:
		updateQueryResponse(frame, node, &state)
		declareQueryValues(frame, name, node, &state)
		return queryFlow{next: []queryPathState{state}}
	case *ast.ExprStmt:
		updateQueryResponse(frame, node.X, &state)
		if call, ok := node.X.(*ast.CallExpr); ok && isBuiltinCall(frame.decl.info, call, "panic") {
			return queryFlow{terminals: []queryTerminal{{outcome: queryPathUncertain, checked: state.checked}}}
		}
		return queryFlow{next: []queryPathState{state}}
	case *ast.ReturnStmt:
		updateQueryResponse(frame, node, &state)
		return queryFlow{terminals: []queryTerminal{terminalQueryState(state)}}
	case *ast.IfStmt:
		if node.Init != nil {
			initFlow := analyzeQueryStatement(frame, name, present, node.Init, state)
			if len(initFlow.next) != 1 || len(initFlow.terminals) != 0 {
				return queryFlow{terminals: []queryTerminal{{outcome: queryPathUncertain, checked: state.checked}}}
			}
			state = initFlow.next[0]
		}
		updateQueryResponse(frame, node.Cond, &state)
		truth, checked := queryConditionValue(frame, name, present, node.Cond, state)
		state.checked = state.checked || checked
		flow := queryFlow{}
		if truth != queryBoolFalse {
			branch := analyzeQueryStatements(frame, name, present, node.Body.List, []queryPathState{cloneQueryPathState(state)})
			flow.next = append(flow.next, branch.next...)
			flow.terminals = append(flow.terminals, branch.terminals...)
		}
		if truth != queryBoolTrue {
			branch := analyzeQueryElse(frame, name, present, node.Else, cloneQueryPathState(state))
			flow.next = append(flow.next, branch.next...)
			flow.terminals = append(flow.terminals, branch.terminals...)
		}
		return flow
	case *ast.LabeledStmt:
		return analyzeQueryStatement(frame, name, present, node.Stmt, state)
	case *ast.EmptyStmt:
		return queryFlow{next: []queryPathState{state}}
	case *ast.IncDecStmt:
		updateQueryResponse(frame, node, &state)
		forgetQueryValue(frame.decl.info, node.X, &state)
		return queryFlow{next: []queryPathState{state}}
	case *ast.GoStmt, *ast.DeferStmt:
		updateQueryResponse(frame, node, &state)
		return queryFlow{next: []queryPathState{state}}
	case *ast.ForStmt, *ast.RangeStmt, *ast.SwitchStmt, *ast.TypeSwitchStmt, *ast.SelectStmt, *ast.BranchStmt:
		// Loops, switches, selects, and jumps need a full inter-block fixed-point
		// proof. Until one exists, keep both a possible continuation and an
		// uncertain terminal so neither required nor optional can be fabricated.
		return queryFlow{
			next:      []queryPathState{state},
			terminals: []queryTerminal{{outcome: queryPathUncertain, checked: state.checked}},
		}
	default:
		updateQueryResponse(frame, node, &state)
		return queryFlow{
			next:      []queryPathState{state},
			terminals: []queryTerminal{{outcome: queryPathUncertain, checked: state.checked}},
		}
	}
}

func analyzeQueryElse(
	frame helperFrame,
	name string,
	present bool,
	statement ast.Stmt,
	state queryPathState,
) queryFlow {
	if statement == nil {
		return queryFlow{next: []queryPathState{state}}
	}
	return analyzeQueryStatement(frame, name, present, statement, state)
}

func cloneQueryPathState(state queryPathState) queryPathState {
	clone := state
	clone.values = make(map[gotypes.Object]queryAccessValue, len(state.values))
	for object, value := range state.values {
		clone.values[object] = value
	}
	return clone
}

func terminalQueryStates(states []queryPathState) []queryTerminal {
	terminals := make([]queryTerminal, 0, len(states))
	for _, state := range states {
		terminals = append(terminals, terminalQueryState(state))
	}
	return terminals
}

func terminalQueryState(state queryPathState) queryTerminal {
	outcome := queryPathOpen
	switch state.response {
	case queryResponseSuccess:
		outcome = queryPathSuccess
	case queryResponseClientError:
		outcome = queryPathClientError
	case queryResponseUncertain:
		outcome = queryPathUncertain
	}
	return queryTerminal{outcome: outcome, checked: state.checked}
}

func allQueryTerminals(terminals []queryTerminal, outcome queryPathOutcome, requireChecked bool) bool {
	if len(terminals) == 0 {
		return false
	}
	for _, terminal := range terminals {
		if terminal.outcome != outcome || (requireChecked && !terminal.checked) {
			return false
		}
	}
	return true
}

// hasQueryContinuation reports whether the value, once supplied, can still be
// answered without a client error. A path that ended open qualifies: it did not
// reject the request, which is all either proof asks of the present run.
func hasQueryContinuation(terminals []queryTerminal) bool {
	for _, terminal := range terminals {
		if terminal.outcome == queryPathSuccess || terminal.outcome == queryPathOpen {
			return true
		}
	}
	return false
}

func assignQueryValues(frame helperFrame, name string, assign *ast.AssignStmt, state *queryPathState) {
	if assign == nil || state == nil {
		return
	}
	values := make([]queryAccessValue, len(assign.Lhs))
	if len(assign.Rhs) == len(assign.Lhs) {
		for index, expr := range assign.Rhs {
			values[index] = queryAccessFromExpr(frame, name, expr, *state)
		}
	}
	for index, lhs := range assign.Lhs {
		ident, ok := lhs.(*ast.Ident)
		if !ok || ident.Name == "_" {
			continue
		}
		object := frame.decl.info.ObjectOf(ident)
		if object == nil {
			continue
		}
		if (assign.Tok != token.ASSIGN && assign.Tok != token.DEFINE) || state.escaped[object] {
			state.values[object] = queryAccessUnknown
			continue
		}
		state.values[object] = values[index]
	}
}

func declareQueryValues(frame helperFrame, name string, decl *ast.DeclStmt, state *queryPathState) {
	if decl == nil || state == nil {
		return
	}
	gen, ok := decl.Decl.(*ast.GenDecl)
	if !ok || gen.Tok != token.VAR {
		return
	}
	for _, spec := range gen.Specs {
		valueSpec, ok := spec.(*ast.ValueSpec)
		if !ok {
			continue
		}
		values := make([]queryAccessValue, len(valueSpec.Names))
		if len(valueSpec.Values) == len(valueSpec.Names) {
			for index, expr := range valueSpec.Values {
				values[index] = queryAccessFromExpr(frame, name, expr, *state)
			}
		}
		for index, ident := range valueSpec.Names {
			if ident == nil || ident.Name == "_" {
				continue
			}
			object := frame.decl.info.ObjectOf(ident)
			if object == nil {
				continue
			}
			if state.escaped[object] {
				state.values[object] = queryAccessUnknown
				continue
			}
			state.values[object] = values[index]
		}
	}
}

func forgetQueryValue(info *gotypes.Info, expr ast.Expr, state *queryPathState) {
	ident, ok := expr.(*ast.Ident)
	if !ok || info == nil || state == nil {
		return
	}
	if object := info.ObjectOf(ident); object != nil {
		state.values[object] = queryAccessUnknown
	}
}

func queryAccessFromExpr(frame helperFrame, name string, expr ast.Expr, state queryPathState) queryAccessValue {
	switch node := expr.(type) {
	case *ast.ParenExpr:
		return queryAccessFromExpr(frame, name, node.X, state)
	case *ast.Ident:
		return state.values[frame.decl.info.ObjectOf(node)]
	case *ast.CallExpr:
		method, recvPkg, ok := routes.GinMethod(frame.decl.info, node)
		if ok && recvPkg == routes.GinPkgPath && method == "Query" && isRoutedGinContextCall(frame, node) {
			queryName, resolved := frameCallStringArg(frame, node, 0)
			if resolved && queryName == name {
				return queryAccessExact
			}
			return queryAccessUnknown
		}
		fn := calledFuncObject(frame.decl.info, node.Fun)
		if fn != nil && fn.Pkg() != nil && fn.Pkg().Path() == "strings" && fn.Name() == "TrimSpace" && len(node.Args) == 1 {
			value := queryAccessFromExpr(frame, name, node.Args[0], state)
			if value == queryAccessExact || value == queryAccessNormalized {
				return queryAccessNormalized
			}
		}
	}
	return queryAccessUnknown
}

type queryBool uint8

const (
	queryBoolUnknown queryBool = iota
	queryBoolFalse
	queryBoolTrue
)

func queryConditionValue(
	frame helperFrame,
	name string,
	present bool,
	expr ast.Expr,
	state queryPathState,
) (queryBool, bool) {
	switch node := expr.(type) {
	case *ast.ParenExpr:
		return queryConditionValue(frame, name, present, node.X, state)
	case *ast.UnaryExpr:
		if node.Op != token.NOT {
			return queryBoolUnknown, false
		}
		value, checked := queryConditionValue(frame, name, present, node.X, state)
		return invertQueryBool(value), checked
	case *ast.BinaryExpr:
		switch node.Op {
		case token.LAND, token.LOR:
			left, leftChecked := queryConditionValue(frame, name, present, node.X, state)
			right, rightChecked := queryConditionValue(frame, name, present, node.Y, state)
			if node.Op == token.LAND {
				return andQueryBool(left, right), leftChecked || rightChecked
			}
			return orQueryBool(left, right), leftChecked || rightChecked
		case token.EQL, token.NEQ:
			access := queryAccessFromExpr(frame, name, node.X, state)
			if access != queryAccessUnknown && isEmptyStringLiteral(node.Y) {
				return compareQueryAccess(access, present, node.Op), true
			}
			access = queryAccessFromExpr(frame, name, node.Y, state)
			if access != queryAccessUnknown && isEmptyStringLiteral(node.X) {
				return compareQueryAccess(access, present, node.Op), true
			}
			access = queryLengthAccess(frame, name, node.X, state)
			if access != queryAccessUnknown && isZeroInteger(node.Y) {
				return compareQueryAccess(access, present, node.Op), true
			}
			access = queryLengthAccess(frame, name, node.Y, state)
			if access != queryAccessUnknown && isZeroInteger(node.X) {
				return compareQueryAccess(access, present, node.Op), true
			}
		}
	}
	if value := frame.decl.info.Types[expr].Value; value != nil && value.Kind() == constant.Bool {
		if constant.BoolVal(value) {
			return queryBoolTrue, false
		}
		return queryBoolFalse, false
	}
	return queryBoolUnknown, false
}

func queryLengthAccess(frame helperFrame, name string, expr ast.Expr, state queryPathState) queryAccessValue {
	call, ok := expr.(*ast.CallExpr)
	if !ok || len(call.Args) != 1 || !isBuiltinCall(frame.decl.info, call, "len") {
		return queryAccessUnknown
	}
	return queryAccessFromExpr(frame, name, call.Args[0], state)
}

func isBuiltinCall(info *gotypes.Info, call *ast.CallExpr, name string) bool {
	if info == nil || call == nil {
		return false
	}
	ident, ok := call.Fun.(*ast.Ident)
	if !ok || ident.Name != name {
		return false
	}
	object, ok := info.ObjectOf(ident).(*gotypes.Builtin)
	return ok && object.Name() == name
}

func compareQueryAccess(access queryAccessValue, present bool, op token.Token) queryBool {
	if present && access == queryAccessNormalized {
		return queryBoolUnknown
	}
	empty := !present
	if op == token.EQL {
		if empty {
			return queryBoolTrue
		}
		return queryBoolFalse
	}
	if empty {
		return queryBoolFalse
	}
	return queryBoolTrue
}

func invertQueryBool(value queryBool) queryBool {
	switch value {
	case queryBoolFalse:
		return queryBoolTrue
	case queryBoolTrue:
		return queryBoolFalse
	default:
		return queryBoolUnknown
	}
}

func andQueryBool(left, right queryBool) queryBool {
	if left == queryBoolFalse || right == queryBoolFalse {
		return queryBoolFalse
	}
	if left == queryBoolTrue && right == queryBoolTrue {
		return queryBoolTrue
	}
	return queryBoolUnknown
}

func orQueryBool(left, right queryBool) queryBool {
	if left == queryBoolTrue || right == queryBoolTrue {
		return queryBoolTrue
	}
	if left == queryBoolFalse && right == queryBoolFalse {
		return queryBoolFalse
	}
	return queryBoolUnknown
}

func updateQueryResponse(frame helperFrame, node ast.Node, state *queryPathState) {
	if node == nil || state == nil {
		return
	}
	ast.Inspect(node, func(current ast.Node) bool {
		if current == nil {
			return false
		}
		if _, ok := current.(*ast.FuncLit); ok {
			return false
		}
		call, ok := current.(*ast.CallExpr)
		if !ok {
			return true
		}
		method, recvPkg, ginCall := routes.GinMethod(frame.decl.info, call)
		if ginCall && recvPkg == routes.GinPkgPath && isRoutedGinContextCall(frame, call) {
			mergeQueryResponse(state, ginResponseOutcome(frame.decl.info, method, call))
			return true
		}
		if isGinResponseWriterCall(frame, call, "WriteHeader") {
			if status, ok := responseStatusInFrame(frame, call, 0); ok {
				mergeQueryResponse(state, responseOutcomeForStatus(status))
			} else {
				mergeQueryResponse(state, queryResponseUncertain)
			}
			return true
		}
		if frameCallPassesResponseContext(frame, call) {
			mergeQueryResponse(state, queryResponseUncertain)
		}
		return true
	})
}

func responseOutcomeForStatus(status uint16) queryResponseState {
	switch {
	case status >= 400 && status < 500:
		return queryResponseClientError
	case status >= 200 && status < 400:
		return queryResponseSuccess
	default:
		return queryResponseUncertain
	}
}

// ginResponseOutcome classifies what one gin.Context call contributes to a path's
// response state. A method that does not answer the request contributes nothing;
// one that answers with a status gnr8 cannot read as a constant is uncertain.
// Naming the response surface completely matters: an answer gnr8 does not
// recognize leaves the path open rather than looking like a success, so the cost
// of an omission here is a lost proof, never a wrong one.
func ginResponseOutcome(info *gotypes.Info, method string, call *ast.CallExpr) queryResponseState {
	if ginFixedSuccessResponse(method) {
		return queryResponseSuccess
	}
	if !ginStatusArgumentResponse(method) {
		return queryResponseNone
	}
	if len(call.Args) == 0 {
		return queryResponseUncertain
	}
	status, known := statusOf(info, call.Args[0])
	switch {
	case !known:
		return queryResponseUncertain
	case status >= 400 && status < 500:
		return queryResponseClientError
	case status >= 200 && status < 400:
		return queryResponseSuccess
	}
	return queryResponseUncertain
}

// ginFixedSuccessResponse names the gin.Context methods that answer with a status
// the method itself fixes at 200.
func ginFixedSuccessResponse(method string) bool {
	switch method {
	case "File", "FileFromFS", "FileAttachment", "SSEvent", "Stream":
		return true
	}
	return false
}

// ginStatusArgumentResponse names the gin.Context methods that answer with the
// status passed as their first argument. Abort is deliberately absent: on its own
// it states no status, so it leaves the path open instead of claiming success.
func ginStatusArgumentResponse(method string) bool {
	switch method {
	case "JSON", "IndentedJSON", "SecureJSON", "PureJSON", "AsciiJSON", "JSONP",
		"XML", "YAML", "TOML", "ProtoBuf", "BSON", "String", "HTML", "Render", "Negotiate",
		"Data", "DataFromReader", "Redirect", "Status",
		"AbortWithStatus", "AbortWithStatusJSON", "AbortWithStatusPureJSON", "AbortWithError":
		return true
	}
	return false
}

func mergeQueryResponse(state *queryPathState, incoming queryResponseState) {
	if incoming == queryResponseNone || state == nil {
		return
	}
	if state.response == queryResponseNone || state.response == incoming {
		state.response = incoming
		return
	}
	state.response = queryResponseUncertain
}

// cookieRequirednessFromCaller classifies one error-returning cookie helper at
// its operation-specific call site. The helper's signature only says that a
// missing cookie can be reported; it does not say whether this caller rejects,
// substitutes a value, or returns a successful empty result.
//
// The proof reads the absence branch and nothing else, which is the same fact
// requestAccessRequired reads for a direct c.Cookie call: what the handler does
// once the cookie is present is a disjoint path, so a later not-found or
// delegated answer cannot make the absent branch any more or less of a
// rejection. Reading it would only make one operation's requiredness depend on
// unrelated statements, which is how the direct and helper-wrapped spellings of
// the same handler drift apart.
//
// The proof is still deliberately narrow. The helper call and its absence check
// must be top-level statements separated only by book-keeping, and the branch
// must end in an outcome gnr8 already recognizes. Anything more involved stays
// optional and is diagnosed by the caller. This keeps an uncertain helper use
// from acquiring requiredness merely because a different operation rejects the
// same helper's error. The returned cookieErrorTest is the property the next
// inner helper must preserve; it can change even when the outer requiredness
// remains inherited through a forwarding branch.
func cookieRequirednessFromCaller(
	frame helperFrame,
	target *ast.CallExpr,
	outerErrorTest cookieErrorTest,
) (queryPresenceProof, cookieErrorTest, bool) {
	h := frame.decl
	if h.decl == nil || h.decl.Body == nil || h.info == nil || target == nil {
		return queryPresenceUnresolved, cookieErrorTestUnknown, true
	}
	resultIndex, ok := callErrorResultIndex(h.info, target)
	if !ok {
		return queryPresenceUnresolved, cookieErrorTestUnknown, true
	}
	targetIndex := topLevelCallStatement(h.decl.Body.List, target)
	if targetIndex < 0 {
		return queryPresenceUnresolved, cookieErrorTestUnknown, true
	}
	// A discarded error leaves this caller nothing to branch on, so it cannot
	// reject an absent cookie and the read stays observational. That is the same
	// answer requestAccessRequired gives a direct read whose error is dropped.
	errors := callResultVars(h, target, resultIndex)
	if len(errors) == 0 {
		if reachesCaller, known := readErrorReachesCaller(frame, target, outerErrorTest); known && reachesCaller {
			return queryPresenceUnresolved, outerErrorTest, false
		}
		return queryPresenceOptional, cookieErrorTestUnknown, true
	}
	missing, ok := absenceBranch(frame, h.decl.Body.List, targetIndex, target, errors)
	if !ok {
		reachesCaller, known := readErrorReachesCaller(frame, target, outerErrorTest)
		switch {
		case known && reachesCaller:
			return queryPresenceUnresolved, outerErrorTest, false
		case known:
			return queryPresenceOptional, cookieErrorTestUnknown, true
		default:
			return queryPresenceUnresolved, cookieErrorTestUnknown, true
		}
	}
	errorTest, _ := cookieErrorTestForExpr(h.info, missing.Cond, errors)
	missingResponse := responseStateForStatements(frame, missing.Body.List)
	terminates := blockEndsWithReturn(missing.Body)
	switch {
	case terminates && missingResponse == queryResponseClientError:
		return queryPresenceRequired, errorTest, true
	case terminates && missingResponse == queryResponseSuccess:
		return queryPresenceOptional, errorTest, true
	case !terminates && (missingResponse == queryResponseNone || missingResponse == queryResponseSuccess):
		return queryPresenceOptional, errorTest, true
	}
	reachesCaller, known := readErrorReachesCaller(frame, target, outerErrorTest)
	if known && reachesCaller {
		return queryPresenceUnresolved, errorTest, false
	}
	if known {
		return queryPresenceOptional, cookieErrorTestUnknown, true
	}
	return queryPresenceUnresolved, cookieErrorTestUnknown, true
}

func callErrorResultIndex(info *gotypes.Info, call *ast.CallExpr) (int, bool) {
	if info == nil || call == nil {
		return 0, false
	}
	tuple, ok := gotypes.Unalias(info.TypeOf(call)).(*gotypes.Tuple)
	if !ok || tuple.Len() == 0 {
		return 0, false
	}
	index := tuple.Len() - 1
	result := tuple.At(index)
	return index, result != nil && isErrorType(result.Type())
}

func topLevelCallStatement(statements []ast.Stmt, target *ast.CallExpr) int {
	for index, statement := range statements {
		if stmtContainsCall(statement, target) {
			return index
		}
	}
	return -1
}

func stmtContainsCall(statement ast.Stmt, target *ast.CallExpr) bool {
	found := false
	ast.Inspect(statement, func(node ast.Node) bool {
		if found {
			return false
		}
		call, ok := node.(*ast.CallExpr)
		if ok && call == target {
			found = true
			return false
		}
		return true
	})
	return found
}

// absenceBranch finds the `if` this caller uses to answer a failed read.
//
// Go writes that pair two ways and both mean the same thing, so both are read:
// the read as its own statement followed by the check, and the read in the
// `if`'s own initializer. An `else` is not rejected — it is the present-value
// path written inline, which is as disjoint from the absence branch as the
// statements after the `if`.
//
// Between the read and its check the scan steps over ordinary book-keeping,
// because a log line or a trace variable does not change what the branch
// proves. It stops at two things. A statement that answers the request means
// the handler already replied and a later branch is no longer its answer to
// absence. A statement that assigns to the error means the value under test is
// some other call's failure — `other, err := next()` reuses the same object, so
// without this the check would be read as a proof about this read.
func absenceBranch(
	frame helperFrame,
	statements []ast.Stmt,
	targetIndex int,
	target *ast.CallExpr,
	errorVars map[gotypes.Object]bool,
) (*ast.IfStmt, bool) {
	h := frame.decl
	switch statement := statements[targetIndex].(type) {
	case *ast.IfStmt:
		if statement.Init != nil &&
			stmtContainsCall(statement.Init, target) &&
			exprTestsError(h.info, statement.Cond, errorVars) {
			return statement, true
		}
		return nil, false
	case *ast.AssignStmt:
	default:
		return nil, false
	}
	for _, statement := range statements[targetIndex+1:] {
		if candidate, ok := statement.(*ast.IfStmt); ok &&
			exprTestsError(h.info, candidate.Cond, errorVars) {
			return candidate, true
		}
		if responseStateForStatements(frame, []ast.Stmt{statement}) != queryResponseNone {
			return nil, false
		}
		if statementAssignsAny(h.info, statement, errorVars) {
			return nil, false
		}
	}
	return nil, false
}

func statementAssignsAny(info *gotypes.Info, statement ast.Stmt, objects map[gotypes.Object]bool) bool {
	assigned := false
	ast.Inspect(statement, func(node ast.Node) bool {
		if assigned {
			return false
		}
		assign, ok := node.(*ast.AssignStmt)
		if !ok {
			return true
		}
		for _, lhs := range assign.Lhs {
			if ident, ok := lhs.(*ast.Ident); ok && objects[info.ObjectOf(ident)] {
				assigned = true
				return false
			}
		}
		return true
	})
	return assigned
}

// readErrorReachesCaller reports whether this frame hands the read's own error
// back to its caller and whether that answer is known. A helper that reads a
// cookie but handles ErrNoCookie or answers with some other failure does not
// forward absence: the caller's rejection then says nothing about the cookie.
func readErrorReachesCaller(
	frame helperFrame,
	read *ast.CallExpr,
	errorTest cookieErrorTest,
) (bool, bool) {
	h := frame.decl
	if h.decl == nil || h.decl.Body == nil || h.info == nil || read == nil {
		return false, false
	}
	index, ok := callErrorResultIndex(h.info, read)
	if !ok {
		return false, false
	}
	targetIndex := topLevelCallStatement(h.decl.Body.List, read)
	if targetIndex < 0 {
		return false, false
	}
	if ret, ok := h.decl.Body.List[targetIndex].(*ast.ReturnStmt); ok {
		for _, result := range ret.Results {
			if result == read {
				return true, true
			}
		}
		return false, false
	}
	errorVars := callResultVars(h, read, index)
	if len(errorVars) == 0 {
		return false, true
	}
	if missing, ok := absenceBranch(frame, h.decl.Body.List, targetIndex, read, errorVars); ok {
		return blockErrorFlow(h, missing.Body, errorVars, errorTest)
	}
	for _, statement := range h.decl.Body.List[targetIndex+1:] {
		if statementAssignsAny(h.info, statement, errorVars) {
			return false, false
		}
		if ret, ok := statement.(*ast.ReturnStmt); ok {
			return returnErrorFlow(h, ret, errorVars, errorTest)
		}
		switch statement.(type) {
		case *ast.IfStmt, *ast.ForStmt, *ast.RangeStmt, *ast.SwitchStmt, *ast.TypeSwitchStmt, *ast.SelectStmt:
			return false, false
		}
	}
	return false, false
}

func blockErrorFlow(
	h handlerDecl,
	block *ast.BlockStmt,
	errorVars map[gotypes.Object]bool,
	errorTest cookieErrorTest,
) (bool, bool) {
	if block == nil || len(block.List) == 0 {
		return false, false
	}
	ret, ok := block.List[len(block.List)-1].(*ast.ReturnStmt)
	if !ok {
		return false, false
	}
	return returnErrorFlow(h, ret, errorVars, errorTest)
}

func returnErrorFlow(
	h handlerDecl,
	ret *ast.ReturnStmt,
	errorVars map[gotypes.Object]bool,
	errorTest cookieErrorTest,
) (bool, bool) {
	resultIndex, ok := functionErrorResultIndex(h)
	if !ok || ret == nil || len(ret.Results) <= resultIndex {
		return false, false
	}
	result := ret.Results[resultIndex]
	if isNilIdent(result) {
		return false, true
	}
	if ident, ok := result.(*ast.Ident); ok {
		if errorVars[h.info.ObjectOf(ident)] {
			return true, true
		}
		return false, false
	}
	// A new error built out of this read's failure can hand the caller the same
	// answer as returning it bare. Wrapping is how Go propagates one, so
	// `return "", fmt.Errorf("cookie: %w", err)` preserves both non-nilness and
	// the sentinel identity that errors.Is observes.
	//
	// The proof follows what the caller tests. A composite literal is non-nil by
	// construction, but merely storing the read error does not prove errors.Is can
	// recover it. An arbitrary call may hand back nil — a helper that maps
	// ErrNoCookie to a successful absence does exactly that. Unproved expressions
	// stay unknown rather than settling either way.
	return builtErrorFlow(h.info, result, errorVars, errorTest)
}

// builtErrorFlow reports whether expr preserves the property the operation
// caller tests from one of the values this read's error was assigned to.
//
// `fmt.Errorf` and a composite literal are non-nil by construction, so both
// preserve an `err != nil` test. Only a verified `%w` over the read's error also
// preserves `errors.Is(err, http.ErrNoCookie)`; merely storing the error in a
// field says nothing about the constructed type's `Unwrap` or `Is` behavior.
func builtErrorFlow(
	info *gotypes.Info,
	expr ast.Expr,
	values map[gotypes.Object]bool,
	errorTest cookieErrorTest,
) (bool, bool) {
	switch node := expr.(type) {
	case *ast.ParenExpr:
		return builtErrorFlow(info, node.X, values, errorTest)
	case *ast.UnaryExpr:
		if node.Op != token.AND {
			return false, false
		}
		return builtErrorFlow(info, node.X, values, errorTest)
	case *ast.CompositeLit:
		if !exprUsesObject(info, node, values) {
			return false, false
		}
		if errorTest == cookieErrorTestNonNil {
			return true, true
		}
		return false, false
	case *ast.CallExpr:
		if !isStdFmtErrorfCall(info, node) {
			return false, false
		}
		usesReadError := false
		for _, arg := range node.Args {
			if exprUsesObject(info, arg, values) {
				usesReadError = true
				break
			}
		}
		if !usesReadError {
			return false, false
		}
		switch errorTest {
		case cookieErrorTestNonNil:
			return true, true
		case cookieErrorTestNoCookie:
			if stdFmtErrorfDirectlyWraps(info, node, values) {
				return true, true
			}
		}
		return false, false
	}
	return false, false
}

func stdFmtErrorfDirectlyWraps(
	info *gotypes.Info,
	call *ast.CallExpr,
	values map[gotypes.Object]bool,
) bool {
	if len(call.Args) != 2 || !exprIsObject(info, call.Args[1], values) {
		return false
	}
	formatValue := info.Types[call.Args[0]].Value
	if formatValue == nil || formatValue.Kind() != constant.String {
		return false
	}
	return formatHasSinglePlainWrapVerb(constant.StringVal(formatValue))
}

// formatHasSinglePlainWrapVerb accepts the one unambiguous Errorf spelling
// whose only formatting operand is the wrapped error. More involved formatting
// stays unresolved instead of guessing which operand a %w consumes.
func formatHasSinglePlainWrapVerb(format string) bool {
	found := false
	for index := 0; index < len(format); index++ {
		if format[index] != '%' {
			continue
		}
		if index+1 >= len(format) {
			return false
		}
		index++
		switch format[index] {
		case '%':
			continue
		case 'w':
			if found {
				return false
			}
			found = true
		default:
			return false
		}
	}
	return found
}

// isStdFmtErrorfCall gates the wrapped spelling on the resolved standard-library
// `fmt` package, never the identifier text, so a local package named `fmt`
// cannot be mistaken for it. This is the gate isStdErrorsIsCall applies to the
// sentinel spelling.
func isStdFmtErrorfCall(info *gotypes.Info, call *ast.CallExpr) bool {
	if info == nil {
		return false
	}
	selector, ok := call.Fun.(*ast.SelectorExpr)
	if !ok || selector.Sel == nil || selector.Sel.Name != "Errorf" {
		return false
	}
	fn, ok := info.Uses[selector.Sel].(*gotypes.Func)
	return ok && fn.Pkg() != nil && fn.Pkg().Path() == "fmt"
}

func functionErrorResultIndex(h handlerDecl) (int, bool) {
	if h.decl == nil || h.decl.Name == nil || h.info == nil {
		return 0, false
	}
	fn, ok := h.info.Defs[h.decl.Name].(*gotypes.Func)
	if !ok {
		return 0, false
	}
	signature, ok := gotypes.Unalias(fn.Type()).(*gotypes.Signature)
	if !ok || signature.Results() == nil || signature.Results().Len() == 0 {
		return 0, false
	}
	index := signature.Results().Len() - 1
	return index, isErrorType(signature.Results().At(index).Type())
}

func responseStateForStatements(frame helperFrame, statements []ast.Stmt) queryResponseState {
	state := queryPathState{}
	for _, statement := range statements {
		updateQueryResponse(frame, statement, &state)
	}
	return state.response
}

func blockEndsWithReturn(block *ast.BlockStmt) bool {
	if block == nil || len(block.List) == 0 {
		return false
	}
	_, ok := block.List[len(block.List)-1].(*ast.ReturnStmt)
	return ok
}

// requestAccessRequired answers requiredness from the handler's behavior. A
// read is observational by default. It becomes required only when the handler
// proves absence and rejects that branch with a declared 4xx response.
func requestAccessRequired(frame helperFrame, target *ast.CallExpr, method string) bool {
	h := frame.decl
	if h.decl == nil || h.decl.Body == nil || h.info == nil || target == nil {
		return false
	}
	switch method {
	case "GetHeader", "PostForm":
		values := callResultVars(h, target, 0)
		return anyMatchingIf(h, func(ifStmt *ast.IfStmt) bool {
			if !exprChecksMissingStringAccess(h.info, ifStmt.Cond, target, values) {
				return false
			}
			return blockRejectsRequest(frame, ifStmt.Body) || blockReturnsNonNilError(h, ifStmt.Body)
		})
	case "Cookie":
		errors := callResultVars(h, target, 1)
		return len(errors) > 0 && anyMatchingIf(h, func(ifStmt *ast.IfStmt) bool {
			return exprTestsError(h.info, ifStmt.Cond, errors) &&
				blockRejectsRequest(frame, ifStmt.Body)
		})
	default:
		return false
	}
}

func callResultVars(h handlerDecl, target *ast.CallExpr, resultIndex int) map[gotypes.Object]bool {
	vars := map[gotypes.Object]bool{}
	ast.Inspect(h.decl.Body, func(node ast.Node) bool {
		assign, ok := node.(*ast.AssignStmt)
		if !ok || len(assign.Rhs) != 1 || resultIndex >= len(assign.Lhs) {
			return true
		}
		if !exprContainsCall(assign.Rhs[0], target) {
			return true
		}
		if ident, ok := assign.Lhs[resultIndex].(*ast.Ident); ok && ident.Name != "_" {
			if object := h.info.ObjectOf(ident); object != nil {
				vars[object] = true
			}
		}
		return true
	})
	return vars
}

func anyMatchingIf(h handlerDecl, condition func(*ast.IfStmt) bool) bool {
	required := false
	ast.Inspect(h.decl.Body, func(node ast.Node) bool {
		if required {
			return false
		}
		ifStmt, ok := node.(*ast.IfStmt)
		if !ok || !condition(ifStmt) {
			return true
		}
		required = true
		return false
	})
	return required
}

func blockReturnsNonNilError(h handlerDecl, block *ast.BlockStmt) bool {
	if block == nil || h.info == nil {
		return false
	}
	errorType := gotypes.Universe.Lookup("error").Type()
	returnsError := false
	ast.Inspect(block, func(node ast.Node) bool {
		if returnsError {
			return false
		}
		ret, ok := node.(*ast.ReturnStmt)
		if !ok {
			return true
		}
		for _, result := range ret.Results {
			resultType := h.info.TypeOf(result)
			if resultType != nil && gotypes.AssignableTo(resultType, errorType) && !isNilIdent(result) {
				returnsError = true
				return false
			}
		}
		return true
	})
	return returnsError
}

func exprChecksMissingStringAccess(
	info *gotypes.Info,
	expr ast.Expr,
	target *ast.CallExpr,
	values map[gotypes.Object]bool,
) bool {
	switch node := expr.(type) {
	case *ast.BinaryExpr:
		if node.Op == token.EQL {
			return (exprIsAccessValue(info, node.X, target, values) && isEmptyStringLiteral(node.Y)) ||
				(isEmptyStringLiteral(node.X) && exprIsAccessValue(info, node.Y, target, values)) ||
				(exprIsAccessLength(info, node.X, target, values) && isZeroInteger(node.Y)) ||
				(isZeroInteger(node.X) && exprIsAccessLength(info, node.Y, target, values))
		}
		return false
	case *ast.ParenExpr:
		return exprChecksMissingStringAccess(info, node.X, target, values)
	}
	return false
}

func exprIsAccessValue(
	info *gotypes.Info,
	expr ast.Expr,
	target *ast.CallExpr,
	values map[gotypes.Object]bool,
) bool {
	if call, ok := expr.(*ast.CallExpr); ok {
		if call == target {
			return true
		}
		if selectorName(call.Fun) == "TrimSpace" && len(call.Args) == 1 {
			return exprIsAccessValue(info, call.Args[0], target, values)
		}
	}
	ident, ok := expr.(*ast.Ident)
	return ok && values[info.ObjectOf(ident)]
}

func exprIsAccessLength(
	info *gotypes.Info,
	expr ast.Expr,
	target *ast.CallExpr,
	values map[gotypes.Object]bool,
) bool {
	call, ok := expr.(*ast.CallExpr)
	if !ok || len(call.Args) != 1 {
		return false
	}
	ident, ok := call.Fun.(*ast.Ident)
	return ok && ident.Name == "len" && exprIsAccessValue(info, call.Args[0], target, values)
}

func isZeroInteger(expr ast.Expr) bool {
	literal, ok := expr.(*ast.BasicLit)
	return ok && literal.Kind == token.INT && literal.Value == "0"
}

// exprTestsError reports whether a condition tests one of the values a read's
// error was assigned to. Go itself offers two spellings for "this call failed",
// and both are read here so one handler does not answer differently from the
// next: `err != nil`, and `errors.Is(err, sentinel)` against the standard
// library's own comparison. The sentinel form matters for cookies in
// particular, because `Cookie` answers an absent one with `http.ErrNoCookie`
// and testing that sentinel is the idiomatic way to ask.
//
// The sentinel spelling proves absence only when the comparison is specifically
// against net/http.ErrNoCookie. Another error may share the same helper result,
// but rejecting it says nothing about a missing cookie.
func exprTestsError(info *gotypes.Info, expr ast.Expr, values map[gotypes.Object]bool) bool {
	_, ok := cookieErrorTestForExpr(info, expr, values)
	return ok
}

func cookieErrorTestForExpr(
	info *gotypes.Info,
	expr ast.Expr,
	values map[gotypes.Object]bool,
) (cookieErrorTest, bool) {
	switch node := expr.(type) {
	case *ast.ParenExpr:
		return cookieErrorTestForExpr(info, node.X, values)
	case *ast.BinaryExpr:
		if node.Op != token.NEQ {
			return cookieErrorTestUnknown, false
		}
		matched := (exprIsObject(info, node.X, values) && isNilIdent(node.Y)) ||
			(isNilIdent(node.X) && exprIsObject(info, node.Y, values))
		return cookieErrorTestNonNil, matched
	case *ast.CallExpr:
		matched := isStdErrorsIsCall(info, node) &&
			len(node.Args) == 2 &&
			exprIsObject(info, node.Args[0], values) &&
			isHTTPNoCookie(info, node.Args[1])
		return cookieErrorTestNoCookie, matched
	}
	return cookieErrorTestUnknown, false
}

func isHTTPNoCookie(info *gotypes.Info, expr ast.Expr) bool {
	selector, ok := expr.(*ast.SelectorExpr)
	if !ok || selector.Sel == nil || selector.Sel.Name != "ErrNoCookie" {
		return false
	}
	object, ok := info.Uses[selector.Sel].(*gotypes.Var)
	return ok && object.Pkg() != nil && object.Pkg().Path() == "net/http"
}

// isStdErrorsIsCall gates the sentinel spelling on the resolved standard-library
// `errors` package, never the identifier text, so a local package named
// `errors` cannot be mistaken for it.
func isStdErrorsIsCall(info *gotypes.Info, call *ast.CallExpr) bool {
	if info == nil {
		return false
	}
	selector, ok := call.Fun.(*ast.SelectorExpr)
	if !ok || selector.Sel == nil || selector.Sel.Name != "Is" {
		return false
	}
	fn, ok := info.Uses[selector.Sel].(*gotypes.Func)
	return ok && fn.Pkg() != nil && fn.Pkg().Path() == "errors"
}

func exprIsObject(info *gotypes.Info, expr ast.Expr, values map[gotypes.Object]bool) bool {
	ident, ok := expr.(*ast.Ident)
	return ok && values[info.ObjectOf(ident)]
}

// blockRejectsRequest reports whether a block answers the request with a known 4xx,
// which is what makes a header/cookie/form read required.
//
// The classification is ginResponseOutcome's, the same one the query-requiredness
// proof reads, so one rejection cannot count for a query parameter and not for a
// header read beside it: naming the response surface twice is how those two answers
// drift apart.
func blockRejectsRequest(frame helperFrame, block *ast.BlockStmt) bool {
	h := frame.decl
	if block == nil {
		return false
	}
	rejects := false
	ast.Inspect(block, func(node ast.Node) bool {
		if rejects {
			return false
		}
		call, ok := node.(*ast.CallExpr)
		if !ok || len(call.Args) == 0 {
			return true
		}
		name, recvPkg, ok := routes.GinMethod(h.info, call)
		if !ok || recvPkg != routes.GinPkgPath || !isRoutedGinContextCall(frame, call) {
			if isGinResponseWriterCall(frame, call, "WriteHeader") {
				if status, known := responseStatusInFrame(frame, call, 0); known && responseOutcomeForStatus(status) == queryResponseClientError {
					rejects = true
				}
				return !rejects
			}
			return true
		}
		rejects = ginResponseOutcome(h.info, name, call) == queryResponseClientError
		return !rejects
	})
	return rejects
}

// requestHeaderGet matches the same call shape as requestHeaderGetInFrame but
// resolves the header name with the handler-scoped resolver, so a name that
// c.GetHeader resolves in a handler body resolves identically through
// c.Request.Header.Get. A helper frame has its own resolver (bindings from the
// call site), which is why the two entry points differ in that one step.
func (a *Analyzer) requestHeaderGet(h handlerDecl, call *ast.CallExpr) (string, bool, bool) {
	if !isRequestHeaderGetCall(helperFrame{decl: h}, call) {
		return "", false, false
	}
	name, resolved := a.callStringArg(h, call, 0)
	return name, true, resolved
}

// requestFormFile matches the same call shape as requestFormFileInFrame but
// resolves the field name with the handler-scoped resolver, so a name that
// c.FormFile resolves in a handler body resolves identically through
// c.Request.FormFile. A helper frame has its own resolver (bindings from the
// call site), which is why the two entry points differ in that one step.
func (a *Analyzer) requestFormFile(h handlerDecl, call *ast.CallExpr) (string, bool, bool) {
	if !isRequestFormFileCall(helperFrame{decl: h}, call) {
		return "", false, false
	}
	name, resolved := a.callStringArg(h, call, 0)
	return name, true, resolved
}

// requestCookie is the net/http twin of c.Cookie. It is a request fact only when
// the receiver is the Request field of the routed Gin context; a cookie read from
// an unrelated *http.Request says nothing about this operation.
func (a *Analyzer) requestCookie(h handlerDecl, call *ast.CallExpr) (string, bool, bool) {
	if !isRequestCookieCall(helperFrame{decl: h}, call) {
		return "", false, false
	}
	name, resolved := a.callStringArg(h, call, 0)
	return name, true, resolved
}

func isRequestHeaderGetCall(frame helperFrame, call *ast.CallExpr) bool {
	if call == nil || frame.decl.info == nil || len(call.Args) == 0 {
		return false
	}
	method, ok := call.Fun.(*ast.SelectorExpr)
	if !ok || method.Sel == nil || method.Sel.Name != "Get" || !isNamedType(frame.decl.info.TypeOf(method.X), "net/http", "Header") {
		return false
	}
	header, ok := method.X.(*ast.SelectorExpr)
	if !ok || header.Sel == nil || header.Sel.Name != "Header" {
		return false
	}
	request, ok := header.X.(*ast.SelectorExpr)
	return ok && request.Sel != nil && request.Sel.Name == "Request" &&
		isRoutedGinContextExpr(frame, request.X)
}

func requestHeaderGetInFrame(frame helperFrame, call *ast.CallExpr) (string, bool, bool) {
	if !isRequestHeaderGetCall(frame, call) {
		return "", false, false
	}
	name, resolved := frameCallStringArg(frame, call, 0)
	return name, true, resolved
}

func isRequestCookieCall(frame helperFrame, call *ast.CallExpr) bool {
	if call == nil || frame.decl.info == nil || len(call.Args) == 0 {
		return false
	}
	method, ok := call.Fun.(*ast.SelectorExpr)
	if !ok || method.Sel == nil || method.Sel.Name != "Cookie" ||
		!isNamedType(frame.decl.info.TypeOf(method.X), "net/http", "Request") {
		return false
	}
	request, ok := method.X.(*ast.SelectorExpr)
	return ok && request.Sel != nil && request.Sel.Name == "Request" &&
		isRoutedGinContextExpr(frame, request.X)
}

func requestCookieInFrame(frame helperFrame, call *ast.CallExpr) (string, bool, bool) {
	if !isRequestCookieCall(frame, call) {
		return "", false, false
	}
	name, resolved := frameCallStringArg(frame, call, 0)
	return name, true, resolved
}

// isRequestFormFileCall recognizes net/http's Request.FormFile only when the
// request is the first-class Request field of a typed Gin context. A local
// *http.Request has the same method but is not evidence about the routed
// request, so receiver provenance is part of the match.
func isRequestFormFileCall(frame helperFrame, call *ast.CallExpr) bool {
	if call == nil || frame.decl.info == nil || len(call.Args) == 0 {
		return false
	}
	method, ok := call.Fun.(*ast.SelectorExpr)
	if !ok || method.Sel == nil || method.Sel.Name != "FormFile" ||
		!isNamedType(frame.decl.info.TypeOf(method.X), "net/http", "Request") {
		return false
	}
	request, ok := method.X.(*ast.SelectorExpr)
	return ok && request.Sel != nil && request.Sel.Name == "Request" &&
		isRoutedGinContextExpr(frame, request.X)
}

func requestFormFileInFrame(frame helperFrame, call *ast.CallExpr) (string, bool, bool) {
	if !isRequestFormFileCall(frame, call) {
		return "", false, false
	}
	name, resolved := frameCallStringArg(frame, call, 0)
	return name, true, resolved
}

// Analyze infers the request/response/param facts for one route's handler. The
// route carries the method + normalized path so untyped-query diagnostics can name
// the operation. Unknown handlers (no matching decl) yield empty facts plus an
// ERROR diagnostic, not a panic or a false-complete contract (GO-06). The module prefix used to qualify schema refs is read
// from the Analyzer's per-invocation context (WR-03), not a package global.
// handlerProse reads the handler declaration's own doc comment as plain prose and
// splits it into a summary sentence and the remaining description (AGENTS.md rule 0.1
// category 2). Only a ROUTED handler ever reaches here, so an internal helper's doc
// comment can never leak into the API surface.
//
// `(*ast.CommentGroup).Text` strips the comment markers AND drops `//go:`-style
// directive lines, so build/generate directives never pollute prose — the text handed
// to the splitter is exactly what a human wrote for humans. Nothing here matches on
// comment CONTENT; that is what keeps this a doc convention rather than a dialect.
func handlerProse(h handlerDecl) (summary, description string) {
	if h.decl == nil || h.decl.Doc == nil {
		return "", ""
	}
	summary, description = docs.Split(h.decl.Doc.Text())
	if h.decl.Name != nil {
		summary = docs.StripSymbolName(summary, h.decl.Name.Name)
	}
	return summary, description
}

func (a *Analyzer) Analyze(route routes.Route, diags *diag.Accumulator) CodeFacts {
	h, ok := a.handlerForRoute(route)
	if !ok || h.decl == nil || h.decl.Body == nil {
		if diags != nil {
			diags.UnknownHandler(
				route.Handler,
				route.Method,
				route.Path,
				route.Span.File,
				route.Span.StartLine,
			)
		}
		return CodeFacts{RequestBodyRequired: true, Responses: []facts.ResponseFact{}, Params: []facts.ParamFact{}}
	}

	cf := CodeFacts{RequestBodyRequired: true, Responses: []facts.ResponseFact{}, Params: []facts.ParamFact{}}
	frame := helperFrame{decl: h, bindings: map[gotypes.Object]helperBinding{}}
	cf.Summary, cf.Description = handlerProse(h)
	seenParam := map[string]bool{}
	resolvedParam := map[string]bool{}
	untypedQueryReads := []untypedQueryRead{}
	seenStatus := map[uint16]bool{}
	provisionalStatus := map[uint16]bool{}
	formFields := map[string]facts.FieldFact{}
	boundFormRefs := map[string]bool{}
	manualFormFields := map[string]bool{}
	formHasFile := false
	for name, field := range a.multipartFileMapFields(frame, route, diags) {
		formFields[name] = field
		manualFormFields[name] = true
		formHasFile = true
	}
	contentTypeHint := ""
	optionalBindPositions := collectOptionalBindPositions(frame)
	hasBodyBind := false
	allBodyBindsOptional := true
	delegatedResponseSeen := map[string]bool{}
	responseHeaders := a.collectResponseHeadersByStatus(h, route, diags)

	ast.Inspect(h.decl.Body, func(n ast.Node) bool {
		call, ok := n.(*ast.CallExpr)
		if !ok {
			return true
		}
		name, recvPkg, ok := routes.GinMethod(h.info, call)
		if !ok || recvPkg != routes.GinPkgPath || !isRoutedGinContextCall(frame, call) {
			if isGinResponseWriterCall(frame, call, "WriteHeader") {
				a.analyzeStatusInFrame(frame, call, route, &cf, seenStatus, provisionalStatus, true, diags)
			}
			if isHTTPRedirectCall(frame, call) {
				a.analyzeRedirect(h, call, 3, route, &cf, seenStatus, provisionalStatus, diags)
			}
			if pname, matched, resolved := a.requestHeaderGet(h, call); matched {
				if resolved {
					a.addExtractedParameter(
						&cf,
						seenParam,
						resolvedParam,
						requestParameter(pname, "header", requestAccessRequired(frame, call, "GetHeader"), facts.PrimitiveType(facts.StringPrim()), h.fset, call.Pos()),
						true,
						route,
						diags,
					)
				} else {
					reportDirectDynamicParameter(diags, h, route, call, "Request.Header.Get")
				}
			}
			if pname, matched, resolved := a.requestCookie(h, call); matched {
				if resolved {
					a.addExtractedParameter(
						&cf,
						seenParam,
						resolvedParam,
						requestParameter(pname, "cookie", requestAccessRequired(frame, call, "Cookie"), facts.PrimitiveType(facts.StringPrim()), h.fset, call.Pos()),
						true,
						route,
						diags,
					)
				} else {
					reportDirectDynamicParameter(diags, h, route, call, "Request.Cookie")
				}
			}
			if fname, matched, resolved := a.requestFormFile(h, call); matched {
				if resolved {
					addMultipartFileField(formFields, manualFormFields, &formHasFile, fname)
				} else {
					reportDirectUnresolvedBody(diags, h, route, call, "Request.FormFile", "multipart field name is dynamic")
				}
			}
			if ref, schema, ok := a.bodyFromGenericJSONHelper(frame, call); ok {
				a.setRequestBodyFact(&cf, ref, "application/json", route, diags, h.fset, call.Pos(), selectorName(call.Fun))
				cf.Schemas = append(cf.Schemas, schema...)
				hasBodyBind = true
				allBodyBindsOptional = false
			}
			a.analyzeContextHelperCall(
				frame,
				call,
				parameterHint{},
				0,
				&contextTraversal{
					route:                  route,
					cf:                     &cf,
					seenParam:              seenParam,
					resolvedParam:          resolvedParam,
					untypedQueryReads:      &untypedQueryReads,
					formFields:             formFields,
					boundFormRefs:          boundFormRefs,
					manualFormFields:       manualFormFields,
					formHasFile:            &formHasFile,
					hasBodyBind:            &hasBodyBind,
					allBodyBindsOptional:   &allBodyBindsOptional,
					diagnostics:            diags,
					stack:                  map[string]bool{},
					reportedUnresolvedCall: map[token.Pos]bool{},
				},
			)
			a.analyzeDelegatedResponses(frame, call, route, &cf, seenStatus, provisionalStatus, diags, delegatedResponseSeen, contentTypeHint)
			a.analyzePathHelperCall(frame, call, &cf, seenParam)
			a.analyzeQueryHelperCall(frame, call, route, &cf, seenParam, resolvedParam, diags)
			return true
		}
		switch name {
		case "ShouldBindJSON", "BindJSON", "ShouldBindBodyWithJSON":
			if ref, _, ok := a.bindRequestType(h.info, call); ok {
				a.setRequestBodyFact(&cf, ref, "application/json", route, diags, h.fset, call.Pos(), name)
				hasBodyBind = true
				if !optionalBindPositions[call.Pos()] {
					allBodyBindsOptional = false
				}
			} else {
				reportDirectUnresolvedBody(diags, h, route, call, name, "binding target does not resolve to a named schema")
			}
		case "ShouldBindQuery", "BindQuery":
			a.addBoundParameters(frame, call, "query", &cf, seenParam, resolvedParam, route, diags)
		case "ShouldBindHeader", "BindHeader":
			a.addBoundParameters(frame, call, "header", &cf, seenParam, resolvedParam, route, diags)
		case "ShouldBindUri", "BindUri":
			a.addBoundParameters(frame, call, "path", &cf, seenParam, resolvedParam, route, diags)
		case "ShouldBind", "Bind", "ShouldBindWith", "BindWith", "MustBindWith", "ShouldBindBodyWith":
			switch explicitBindingName(h.info, call) {
			case "Query":
				a.addBoundParameters(frame, call, "query", &cf, seenParam, resolvedParam, route, diags)
				break
			case "Header":
				a.addBoundParameters(frame, call, "header", &cf, seenParam, resolvedParam, route, diags)
				break
			default:
				bound := boundTypeFromCall(frame, call)
				contentType := bindContentType(name, h.info, call, bound)
				if isFormContentType(contentType) {
					refID, ok := a.addBoundFormFields(frame, call, formFields, route, diags)
					if !ok {
						reportDirectUnresolvedBody(diags, h, route, call, name, "binding target does not resolve to a form object")
						break
					}
					if refID != "" {
						boundFormRefs[refID] = true
					}
					formHasFile = formHasFile || contentType == "multipart/form-data"
					hasBodyBind = true
					if !optionalBindPositions[call.Pos()] {
						allBodyBindsOptional = false
					}
				} else if contentType == "" {
					reportDirectUnresolvedBody(diags, h, route, call, name, "binding media type is selected dynamically or is unsupported")
				} else if ref, _, ok := a.bindRequestType(h.info, call); ok {
					a.setRequestBodyFact(&cf, ref, contentType, route, diags, h.fset, call.Pos(), name)
					hasBodyBind = true
					if !optionalBindPositions[call.Pos()] {
						allBodyBindsOptional = false
					}
				} else {
					reportDirectUnresolvedBody(diags, h, route, call, name, "binding target does not resolve to a named schema")
				}
			}
		case "BindXML", "ShouldBindXML", "ShouldBindBodyWithXML",
			"BindYAML", "ShouldBindYAML", "ShouldBindBodyWithYAML",
			"BindTOML", "ShouldBindTOML", "ShouldBindBodyWithTOML",
			"BindPlain", "ShouldBindPlain", "ShouldBindBodyWithPlain":
			reportDirectUnresolvedBody(diags, h, route, call, name, unsupportedGinBodyBindingReason(name))
		case "JSON", "AbortWithStatusJSON", "AbortWithStatusPureJSON", "IndentedJSON", "PureJSON", "AsciiJSON":
			a.analyzeJSON(h, call, route, &cf, seenStatus, provisionalStatus, diags)
		case "String", "HTML", "SecureJSON", "JSONP", "XML", "YAML", "TOML", "ProtoBuf", "BSON":
			if name == "JSONP" {
				a.addExtractedParameter(
					&cf,
					seenParam,
					resolvedParam,
					queryParam("callback", h.fset, call.Pos()),
					true,
					route,
					diags,
				)
			}
			a.analyzeOpaqueResponse(h, call, name, route, &cf, seenStatus, provisionalStatus, diags)
		case "Status":
			a.analyzeStatus(h, call, route, &cf, seenStatus, provisionalStatus, true, diags)
		case "AbortWithStatus", "AbortWithError":
			a.analyzeStatus(h, call, route, &cf, seenStatus, provisionalStatus, false, diags)
		case "Header":
			if key, ok := a.callStringArg(h, call, 0); ok && strings.EqualFold(key, "Content-Type") {
				if value, ok := a.stringValueOf(h, call.Args[1]); ok {
					contentTypeHint = value
				}
			}
		case "File", "FileFromFS", "FileAttachment":
			a.analyzeBinaryStatus(&cf, seenStatus, provisionalStatus, 200, contentTypeHint)
		case "Data":
			a.analyzeData(h, call, route, &cf, seenStatus, provisionalStatus, diags)
		case "DataFromReader":
			a.analyzeDataFromReader(h, call, route, &cf, seenStatus, provisionalStatus, diags)
		case "Redirect":
			a.analyzeRedirect(h, call, 0, route, &cf, seenStatus, provisionalStatus, diags)
		case "SSEvent":
			a.addSSEResponse(&cf, seenStatus, provisionalStatus)
		case "Stream":
			if streamCallContainsSSEvent(frame, call) {
				a.addSSEResponse(&cf, seenStatus, provisionalStatus)
			}
		case "Render", "Negotiate":
			a.reportUnresolvedGinResponse(frame, call, name, route, diags)
		case "Param":
			if pname, ok := a.callStringArg(h, call, 0); ok {
				a.addExtractedParameter(&cf, seenParam, resolvedParam, pathParam(pname, h.fset, call.Pos()), true, route, diags)
			} else {
				reportDirectDynamicParameter(diags, h, route, call, name)
			}
		case "Query", "DefaultQuery", "GetQuery", "QueryArray", "GetQueryArray", "QueryMap", "GetQueryMap":
			if pname, ok := a.callStringArg(h, call, 0); ok {
				file, line := positionOf(h.fset, call.Pos())
				resolved := name != "Query"
				hint := parameterHint{}
				if name == "Query" {
					switch queryRequiredness(frame, pname) {
					case queryPresenceOptional:
						resolved = true
						hint.requiredKnown = true
						hint.required = false
					case queryPresenceRequired:
						resolved = true
						hint.requiredKnown = true
						hint.required = true
					}
				}
				a.addExtractedParameter(
					&cf,
					seenParam,
					resolvedParam,
					parameterFromGinAccess(h.info, name, pname, h.fset, call, hint),
					resolved,
					route,
					diags,
				)
				if name == "Query" && !resolved {
					untypedQueryReads = append(untypedQueryReads, untypedQueryRead{name: pname, file: file, line: line})
				}
			} else {
				reportDirectDynamicParameter(diags, h, route, call, name)
			}
		case "GetHeader":
			if pname, ok := a.callStringArg(h, call, 0); ok {
				a.addExtractedParameter(&cf, seenParam, resolvedParam, requestParameter(
					pname,
					"header",
					requestAccessRequired(frame, call, name),
					facts.PrimitiveType(facts.StringPrim()),
					h.fset,
					call.Pos(),
				), true, route, diags)
			} else {
				reportDirectDynamicParameter(diags, h, route, call, name)
			}
		case "Cookie":
			if pname, ok := a.callStringArg(h, call, 0); ok {
				a.addExtractedParameter(&cf, seenParam, resolvedParam, requestParameter(
					pname,
					"cookie",
					requestAccessRequired(frame, call, name),
					facts.PrimitiveType(facts.StringPrim()),
					h.fset,
					call.Pos(),
				), true, route, diags)
			} else {
				reportDirectDynamicParameter(diags, h, route, call, name)
			}
		case "FormFile":
			if fname, ok := a.callStringArg(h, call, 0); ok {
				addMultipartFileField(formFields, manualFormFields, &formHasFile, fname)
			} else {
				reportDirectUnresolvedBody(diags, h, route, call, name, "multipart field name is dynamic")
			}
		case "PostForm", "DefaultPostForm", "GetPostForm", "PostFormArray", "GetPostFormArray":
			if fname, ok := a.callStringArg(h, call, 0); ok {
				manualFormFields[fname] = true
				if _, seen := formFields[fname]; !seen {
					field := formField(
						fname,
						formAccessSchema(name),
						requestAccessRequired(frame, call, name),
					)
					if name == "DefaultPostForm" && len(call.Args) > 1 {
						field.Meta = &facts.FieldMeta{Default: literalValue(h.info, call.Args[1])}
					}
					formFields[fname] = field
				}
			} else {
				reportDirectUnresolvedBody(diags, h, route, call, name, "form field name is dynamic")
			}
		case "PostFormMap", "GetPostFormMap":
			reportDirectUnresolvedBody(diags, h, route, call, name, formMapUnrepresentable)
		case "MultipartForm":
			// Literal accesses through the returned multipart.Form are collected in one
			// typed pre-pass. The call alone does not state a field name.
		}
		return true
	})
	if len(formFields) > 0 || len(boundFormRefs) > 0 {
		var formBody *facts.TypeRef
		formContentType := "application/x-www-form-urlencoded"
		if formHasFile {
			formContentType = "multipart/form-data"
		}
		if len(boundFormRefs) == 1 && len(manualFormFields) == 0 {
			for refID := range boundFormRefs {
				formBody = &facts.TypeRef{RefID: refID}
			}
		} else {
			schemaID, schemaName := syntheticFormSchemaIdentity(route.Handler)
			fields := make([]facts.FieldFact, 0, len(formFields))
			for _, field := range formFields {
				fields = append(fields, field)
			}
			formBody = &facts.TypeRef{RefID: schemaID}
			cf.Schemas = append(cf.Schemas, facts.SchemaFact{
				ID:   schemaID,
				Name: schemaName,
				Body: facts.ObjectType(fields),
				Span: spanOf(h.fset, declPos(h.decl)),
			})
		}
		if formBody != nil {
			a.setRequestBodyFact(&cf, formBody, formContentType, route, diags, h.fset, declPos(h.decl), "form fields")
		}
	}
	nativeBodies := a.nativeRequestBodies(frame, route.Handler)
	seenBodySchema := map[string]bool{}
	for _, schema := range cf.Schemas {
		seenBodySchema[schema.ID] = true
	}
	for _, evidence := range nativeBodies.evidence {
		if evidence.schema != nil && !seenBodySchema[evidence.schema.ID] {
			cf.Schemas = append(cf.Schemas, *evidence.schema)
			seenBodySchema[evidence.schema.ID] = true
		}
		if len(evidence.contentTypes) == 0 {
			a.setRequestBodyFact(
				&cf,
				&evidence.ref,
				"",
				route,
				diags,
				evidence.fset,
				evidence.pos,
				evidence.subject,
			)
			continue
		}
		for _, contentType := range evidence.contentTypes {
			a.setRequestBodyFact(
				&cf,
				&evidence.ref,
				contentType,
				route,
				diags,
				evidence.fset,
				evidence.pos,
				evidence.subject,
			)
		}
	}
	if hasBodyBind {
		cf.RequestBodyRequired = !allBodyBindsOptional
	}
	if diags != nil {
		for _, issue := range nativeBodies.issues {
			diags.RequestBodyUnresolved(
				issue.subject,
				route.Method,
				untypedRouteLabel(route),
				issue.reason,
				issue.file,
				issue.line,
			)
		}
		if cf.RequestBody == nil {
			for _, read := range nativeBodies.reads {
				if nativeBodies.resolved[read.pos] {
					continue
				}
				diags.RequestBodyUnresolved(
					read.subject,
					route.Method,
					untypedRouteLabel(route),
					read.reason,
					read.file,
					read.line,
				)
			}
		}
	}
	if diags != nil {
		reported := map[string]bool{}
		for _, read := range untypedQueryReads {
			key := "query/" + read.name
			if resolvedParam[key] || reported[key] {
				continue
			}
			reported[key] = true
			diags.UntypedQueryParam(
				read.name,
				route.Method,
				untypedRouteLabel(route),
				read.file,
				read.line,
			)
		}
	}
	if len(cf.Responses) == 0 && diags != nil {
		diags.MissingResponses(
			route.Handler,
			route.Method,
			route.Path,
			route.Span.File,
			route.Span.StartLine,
		)
	}
	for index := range cf.Responses {
		cf.Responses[index].Headers = append(
			[]facts.ResponseHeaderFact(nil),
			responseHeaders[cf.Responses[index].Status]...,
		)
	}
	return cf
}

func reportDirectDynamicParameter(
	diags *diag.Accumulator,
	h handlerDecl,
	route routes.Route,
	call *ast.CallExpr,
	subject string,
) {
	if diags == nil {
		return
	}
	file, line := positionOf(h.fset, call.Pos())
	diags.RequestParameterUnresolved(
		subject,
		route.Method,
		untypedRouteLabel(route),
		"parameter name is dynamic",
		file,
		line,
	)
}

func reportDirectUnresolvedBody(
	diags *diag.Accumulator,
	h handlerDecl,
	route routes.Route,
	call *ast.CallExpr,
	subject string,
	reason string,
) {
	if diags == nil {
		return
	}
	file, line := positionOf(h.fset, call.Pos())
	diags.RequestBodyUnresolved(subject, route.Method, untypedRouteLabel(route), reason, file, line)
}

func (a *Analyzer) setRequestBodyFact(
	cf *CodeFacts,
	ref *facts.TypeRef,
	contentType string,
	route routes.Route,
	diags *diag.Accumulator,
	fset *token.FileSet,
	pos token.Pos,
	subject string,
) {
	if cf == nil || ref == nil {
		return
	}
	resolvedRef := *ref
	if resolvedRef.Span == nil {
		span := spanOf(fset, pos)
		resolvedRef.Span = &span
	}
	ref = &resolvedRef
	if cf.RequestBody == nil {
		cf.RequestBody = ref
		cf.RequestBodyContentType = contentType
		return
	}
	if cf.RequestBodyContentType != "" && contentType != "" && cf.RequestBodyContentType != contentType {
		for _, variant := range cf.RequestBodyVariants {
			if variant.ContentType != contentType {
				continue
			}
			if variant.Body.RefID != ref.RefID && diags != nil {
				file, line := positionOf(fset, pos)
				diags.RequestBodyUnresolved(
					subject,
					route.Method,
					untypedRouteLabel(route),
					"conflicting body evidence for "+contentType+" ("+variant.Body.RefID+" versus "+ref.RefID+")",
					file,
					line,
				)
			}
			return
		}
		cf.RequestBodyVariants = append(cf.RequestBodyVariants, facts.RequestBodyVariantFact{
			Body:        *ref,
			ContentType: contentType,
		})
		return
	}
	if cf.RequestBody.RefID != ref.RefID {
		if diags != nil {
			file, line := positionOf(fset, pos)
			diags.RequestBodyUnresolved(
				subject,
				route.Method,
				untypedRouteLabel(route),
				"conflicting body evidence for "+contentType+" ("+cf.RequestBody.RefID+" versus "+ref.RefID+")",
				file,
				line,
			)
		}
		return
	}
	if cf.RequestBodyContentType == "" {
		cf.RequestBodyContentType = contentType
	}
}

func (a *Analyzer) handlerForRoute(route routes.Route) (handlerDecl, bool) {
	if route.HandlerKey != "" {
		h, ok := a.declsByObject[route.HandlerKey]
		return h, ok
	}
	h, ok := a.idx[route.Handler]
	return h, ok
}

func collectOptionalBindPositions(frame helperFrame) map[token.Pos]bool {
	h := frame.decl
	out := map[token.Pos]bool{}
	if h.decl == nil || h.decl.Body == nil {
		return out
	}
	ast.Inspect(h.decl.Body, func(n ast.Node) bool {
		ifStmt, ok := n.(*ast.IfStmt)
		if !ok || !isOptionalBodyGuard(frame, ifStmt.Cond) {
			return true
		}
		ast.Inspect(ifStmt.Body, func(child ast.Node) bool {
			call, ok := child.(*ast.CallExpr)
			if !ok || !isGinBindCall(frame, call) {
				return true
			}
			out[call.Pos()] = true
			return true
		})
		return true
	})
	return out
}

func isOptionalBodyGuard(frame helperFrame, expr ast.Expr) bool {
	return isBodyPresentPredicate(frame, expr)
}

func isBodyPresentPredicate(frame helperFrame, expr ast.Expr) bool {
	switch node := expr.(type) {
	case *ast.BinaryExpr:
		switch node.Op {
		case token.LOR:
			return isBodyPresentPredicate(frame, node.X) && isBodyPresentPredicate(frame, node.Y)
		case token.LAND:
			return isBodyPresentPredicate(frame, node.X) || isBodyPresentPredicate(frame, node.Y)
		case token.GTR:
			return isContentLengthExpr(frame, node.X) && isZeroLiteral(node.Y)
		case token.LSS:
			return isZeroLiteral(node.X) && isContentLengthExpr(frame, node.Y)
		case token.NEQ:
			return (isContentLengthExpr(frame, node.X) && isZeroLiteral(node.Y)) ||
				(isZeroLiteral(node.X) && isContentLengthExpr(frame, node.Y)) ||
				(isContentLengthHeaderCall(frame, node.X) && isEmptyStringLiteral(node.Y)) ||
				(isEmptyStringLiteral(node.X) && isContentLengthHeaderCall(frame, node.Y))
		}
	case *ast.ParenExpr:
		return isBodyPresentPredicate(frame, node.X)
	}
	return false
}

func isContentLengthExpr(frame helperFrame, expr ast.Expr) bool {
	switch node := expr.(type) {
	case *ast.SelectorExpr:
		return isGinRequestContentLength(frame, node)
	case *ast.CallExpr:
		if selectorName(node.Fun) == "len" && len(node.Args) == 1 {
			return isContentLengthHeaderValueExpr(frame, node.Args[0])
		}
	}
	return false
}

func isGinRequestContentLength(frame helperFrame, selector *ast.SelectorExpr) bool {
	if frame.decl.info == nil {
		return false
	}
	if selector == nil || selector.Sel == nil || selector.Sel.Name != "ContentLength" {
		return false
	}
	requestSelector, ok := selector.X.(*ast.SelectorExpr)
	if !ok || requestSelector.Sel == nil || requestSelector.Sel.Name != "Request" {
		return false
	}
	return isRoutedGinContextExpr(frame, requestSelector.X) &&
		isNamedType(frame.decl.info.TypeOf(requestSelector), "net/http", "Request")
}

func mentionsContentLengthHeader(frame helperFrame, expr ast.Expr) bool {
	if frame.decl.info == nil {
		return false
	}
	found := false
	ast.Inspect(expr, func(n ast.Node) bool {
		call, ok := n.(*ast.CallExpr)
		if !ok || !isContentLengthHeaderCall(frame, call) {
			return true
		}
		found = true
		return false
	})
	return found
}

func isContentLengthHeaderCall(frame helperFrame, expr ast.Expr) bool {
	if frame.decl.info == nil {
		return false
	}
	call, ok := expr.(*ast.CallExpr)
	if !ok {
		return false
	}
	name, recvPkg, ok := routes.GinMethod(frame.decl.info, call)
	if !ok || recvPkg != routes.GinPkgPath || name != "GetHeader" || !isRoutedGinContextCall(frame, call) {
		return false
	}
	value, ok := stringArg(call, 0)
	return ok && strings.EqualFold(value, "Content-Length")
}

func isContentLengthHeaderValueExpr(frame helperFrame, expr ast.Expr) bool {
	if isContentLengthHeaderCall(frame, expr) {
		return true
	}
	call, ok := expr.(*ast.CallExpr)
	if !ok || len(call.Args) != 1 {
		return false
	}
	fn := calledFuncObject(frame.decl.info, call.Fun)
	return fn != nil && fn.Pkg() != nil && fn.Pkg().Path() == "strings" && fn.Name() == "TrimSpace" &&
		isContentLengthHeaderValueExpr(frame, call.Args[0])
}

func isGinContextType(t gotypes.Type) bool {
	return isNamedType(t, routes.GinPkgPath, "Context")
}

func isNamedType(t gotypes.Type, pkgPath, name string) bool {
	if t == nil {
		return false
	}
	if ptr, ok := gotypes.Unalias(t).(*gotypes.Pointer); ok {
		t = ptr.Elem()
	}
	named, ok := gotypes.Unalias(t).(*gotypes.Named)
	if !ok || named.Obj() == nil || named.Obj().Pkg() == nil {
		return false
	}
	return named.Obj().Pkg().Path() == pkgPath && named.Obj().Name() == name
}

func isZeroLiteral(expr ast.Expr) bool {
	lit, ok := expr.(*ast.BasicLit)
	return ok && lit.Kind == token.INT && lit.Value == "0"
}

func isEmptyStringLiteral(expr ast.Expr) bool {
	lit, ok := expr.(*ast.BasicLit)
	if !ok || lit.Kind != token.STRING {
		return false
	}
	value, err := strconv.Unquote(lit.Value)
	return err == nil && value == ""
}

func isGinBindCall(frame helperFrame, call *ast.CallExpr) bool {
	name, recvPkg, ok := routes.GinMethod(frame.decl.info, call)
	if !ok || recvPkg != routes.GinPkgPath || !isRoutedGinContextCall(frame, call) {
		return false
	}
	switch name {
	case "ShouldBindJSON", "BindJSON", "ShouldBindBodyWithJSON",
		"ShouldBind", "Bind", "ShouldBindWith", "BindWith", "MustBindWith", "ShouldBindBodyWith":
		return true
	default:
		return false
	}
}

func (a *Analyzer) analyzeQueryHelperCall(
	frame helperFrame,
	call *ast.CallExpr,
	route routes.Route,
	cf *CodeFacts,
	seenParam map[string]bool,
	resolvedParam map[string]bool,
	diags *diag.Accumulator,
) {
	h := frame.decl
	// Both handoffs below go through addExtractedParameter rather than bailing when
	// the parameter is already resolved: a helper read still states the schema the
	// raw read cannot, and skipping it made the emitted type depend on whether the
	// guard or the parser came first in the handler.
	if param, ok := a.queryParamFromModuleHelper(frame, call); ok {
		a.addExtractedParameter(cf, seenParam, resolvedParam, param, true, route, diags)
		return
	}
	query, ok := firstQueryCall(frame, call)
	if !ok || query == call {
		return
	}
	pname, ok := a.callStringArg(h, query, 0)
	if !ok {
		return
	}
	if nestedQueryHelperOutranks(frame, call, query) {
		return
	}
	param, requiredKnown, ok := a.queryParamFromHelper(h, call, query, pname)
	if !ok {
		return
	}
	a.addExtractedParameter(cf, seenParam, resolvedParam, param, requiredKnown, route, diags)
}

func (a *Analyzer) queryParamFromHelper(
	h handlerDecl,
	helper *ast.CallExpr,
	query *ast.CallExpr,
	name string,
) (facts.ParamFact, bool, bool) {
	schema, ok := queryHelperSchema(h.info.TypeOf(helper), helper)
	if !ok {
		return facts.ParamFact{}, false, false
	}
	required := false
	requiredKnown := false
	if fn := calledFuncObject(h.info, helper.Fun); fn != nil {
		if callee, ok := a.moduleOwnedCallee(fn); ok {
			required = queryHelperRequiredFromDirectCallee(h.info, helper, callee, query)
			requiredKnown = true
		}
	}
	return facts.ParamFact{
		Name:     name,
		Location: "query",
		Required: required,
		Schema:   schema,
		Default:  firstLiteral(queryDefaultValue(h.info, query), queryHelperDefault(h.info, helper, query)),
		Span:     spanOf(h.fset, query.Pos()),
	}, requiredKnown, true
}

func (a *Analyzer) queryParamFromModuleHelper(frame helperFrame, call *ast.CallExpr) (facts.ParamFact, bool) {
	h := frame.decl
	if !frameCallPassesGinContext(frame, call) {
		return facts.ParamFact{}, false
	}
	fn := calledFuncObject(h.info, call.Fun)
	callee, ok := a.moduleOwnedCallee(fn)
	if !ok {
		return facts.ParamFact{}, false
	}
	sig, ok := gotypes.Unalias(h.info.TypeOf(call.Fun)).(*gotypes.Signature)
	if !ok || sig.Params() == nil {
		return facts.ParamFact{}, false
	}
	calleeFrame := helperFrame{decl: callee, bindings: helperCallBindings(frame, call, fn)}
	schema, ok := queryHelperSchema(h.info.TypeOf(call), call)
	if !ok {
		return facts.ParamFact{}, false
	}
	for i := 0; i < len(call.Args) && i < sig.Params().Len(); i++ {
		pname, ok := a.stringValueOf(h, call.Args[i])
		if !ok {
			continue
		}
		query, ok := helperQueryCallWithVar(calleeFrame, sig.Params().At(i))
		if !ok {
			continue
		}
		return facts.ParamFact{
			Name:     pname,
			Location: "query",
			Required: queryHelperRequiredFromCallee(h.info, call, callee, query),
			Schema:   schema,
			Default:  firstLiteral(queryDefaultValue(callee.info, query), queryHelperDefaultFromArgs(h.info, call, sig)),
			Span:     spanOf(h.fset, call.Pos()),
		}, true
	}
	return facts.ParamFact{}, false
}

func helperQueryCallWithVar(frame helperFrame, keyVar *gotypes.Var) (*ast.CallExpr, bool) {
	h := frame.decl
	if h.decl == nil || h.decl.Body == nil || keyVar == nil {
		return nil, false
	}
	var found *ast.CallExpr
	ast.Inspect(h.decl.Body, func(n ast.Node) bool {
		if found != nil {
			return false
		}
		call, ok := n.(*ast.CallExpr)
		if !ok {
			return true
		}
		name, recvPkg, ok := routes.GinMethod(h.info, call)
		if !ok || recvPkg != routes.GinPkgPath || !isRoutedGinContextCall(frame, call) || !isGinQueryMethod(name) || len(call.Args) == 0 {
			return true
		}
		id, ok := call.Args[0].(*ast.Ident)
		if ok && h.info.ObjectOf(id) == keyVar {
			found = call
			return false
		}
		return true
	})
	return found, found != nil
}

func (a *Analyzer) analyzePathHelperCall(
	frame helperFrame,
	call *ast.CallExpr,
	cf *CodeFacts,
	seenParam map[string]bool,
) {
	h := frame.decl
	pname, schema, ok := a.pathParamFromHelper(frame, call)
	if !ok || seenParam["path/"+pname] {
		return
	}
	seenParam["path/"+pname] = true
	cf.Params = append(cf.Params, facts.ParamFact{
		Name:     pname,
		Location: "path",
		Required: true,
		Schema:   schema,
		Span:     spanOf(h.fset, call.Pos()),
	})
}

func (a *Analyzer) pathParamFromHelper(
	frame helperFrame,
	call *ast.CallExpr,
) (string, facts.Type, bool) {
	h := frame.decl
	if !frameCallPassesGinContext(frame, call) {
		return "", facts.Type{}, false
	}
	fn := calledFuncObject(h.info, call.Fun)
	callee, ok := a.moduleOwnedCallee(fn)
	if !ok {
		return "", facts.Type{}, false
	}
	sig, ok := gotypes.Unalias(h.info.TypeOf(call.Fun)).(*gotypes.Signature)
	if !ok || sig.Params() == nil {
		return "", facts.Type{}, false
	}
	schema, ok := queryHelperSchema(h.info.TypeOf(call), call)
	if !ok {
		return "", facts.Type{}, false
	}
	calleeFrame := helperFrame{decl: callee, bindings: helperCallBindings(frame, call, fn)}
	for i := 0; i < len(call.Args) && i < sig.Params().Len(); i++ {
		name, ok := stringArg(call, i)
		if !ok {
			continue
		}
		if helperReadsGinParamWithVar(calleeFrame, sig.Params().At(i)) {
			return name, schema, true
		}
	}
	return "", facts.Type{}, false
}

func helperReadsGinParamWithVar(frame helperFrame, keyVar *gotypes.Var) bool {
	h := frame.decl
	if h.decl == nil || h.decl.Body == nil || keyVar == nil {
		return false
	}
	found := false
	ast.Inspect(h.decl.Body, func(n ast.Node) bool {
		if found {
			return false
		}
		call, ok := n.(*ast.CallExpr)
		if !ok {
			return true
		}
		name, recvPkg, ok := routes.GinMethod(h.info, call)
		if !ok || recvPkg != routes.GinPkgPath || !isRoutedGinContextCall(frame, call) || name != "Param" || len(call.Args) == 0 {
			return true
		}
		id, ok := call.Args[0].(*ast.Ident)
		if ok && h.info.ObjectOf(id) == keyVar {
			found = true
			return false
		}
		return true
	})
	return found
}

func (a *Analyzer) analyzeDelegatedResponses(
	caller helperFrame,
	call *ast.CallExpr,
	route routes.Route,
	cf *CodeFacts,
	seenStatus map[uint16]bool,
	provisionalStatus map[uint16]bool,
	diags *diag.Accumulator,
	seenHelpers map[string]bool,
	inheritedContentTypeHint string,
) {
	if !frameCallPassesResponseContext(caller, call) {
		return
	}
	fn := calledFuncObject(caller.decl.info, call.Fun)
	callee, ok := a.moduleOwnedCallee(fn)
	if !ok {
		return
	}
	key := caller.decl.identityKey() + "@" + strconv.FormatInt(int64(call.Pos()), 10) + "->" + callee.identityKey()
	if seenHelpers[key] {
		return
	}
	seenHelpers[key] = true
	frame := helperFrame{decl: callee, bindings: helperCallBindings(caller, call, fn)}

	contentTypeHint := inheritedContentTypeHint
	ast.Inspect(callee.decl.Body, func(n ast.Node) bool {
		nested, ok := n.(*ast.CallExpr)
		if !ok {
			return true
		}
		name, recvPkg, ok := routes.GinMethod(callee.info, nested)
		if !ok || recvPkg != routes.GinPkgPath || !isRoutedGinContextCall(frame, nested) {
			if isGinResponseWriterCall(frame, nested, "WriteHeader") {
				a.analyzeStatusInFrame(frame, nested, route, cf, seenStatus, provisionalStatus, true, diags)
			}
			if isHTTPRedirectCall(frame, nested) {
				a.analyzeRedirectInFrame(frame, nested, 3, route, cf, seenStatus, provisionalStatus, diags)
			}
			a.analyzeDelegatedResponses(frame, nested, route, cf, seenStatus, provisionalStatus, diags, seenHelpers, contentTypeHint)
			return true
		}
		switch name {
		case "JSON", "AbortWithStatusJSON", "AbortWithStatusPureJSON", "IndentedJSON", "PureJSON", "AsciiJSON":
			a.analyzeJSONInFrame(frame, nested, route, cf, seenStatus, provisionalStatus, diags)
		case "String", "HTML", "SecureJSON", "JSONP", "XML", "YAML", "TOML", "ProtoBuf", "BSON":
			a.analyzeOpaqueResponseInFrame(frame, nested, name, route, cf, seenStatus, provisionalStatus, diags)
		case "Status":
			a.analyzeStatusInFrame(frame, nested, route, cf, seenStatus, provisionalStatus, true, diags)
		case "AbortWithStatus", "AbortWithError":
			a.analyzeStatusInFrame(frame, nested, route, cf, seenStatus, provisionalStatus, false, diags)
		case "Header":
			if key, ok := stringArg(nested, 0); ok && strings.EqualFold(key, "Content-Type") {
				if value, ok := frameStringValue(frame, nested.Args[1]); ok {
					contentTypeHint = value
				}
			}
		case "File", "FileFromFS", "FileAttachment":
			a.analyzeBinaryStatus(cf, seenStatus, provisionalStatus, 200, contentTypeHint)
		case "Data":
			a.analyzeDataInFrame(frame, nested, route, cf, seenStatus, provisionalStatus, diags)
		case "DataFromReader":
			a.analyzeDataFromReaderInFrame(frame, nested, route, cf, seenStatus, provisionalStatus, diags)
		case "Redirect":
			a.analyzeRedirectInFrame(frame, nested, 0, route, cf, seenStatus, provisionalStatus, diags)
		case "SSEvent":
			a.addSSEResponse(cf, seenStatus, provisionalStatus)
		case "Stream":
			if streamCallContainsSSEvent(frame, nested) {
				a.addSSEResponse(cf, seenStatus, provisionalStatus)
			}
		case "Render", "Negotiate":
			a.reportUnresolvedGinResponse(frame, nested, name, route, diags)
		}
		return true
	})
}

func (a *Analyzer) bodyFromGenericJSONHelper(
	caller helperFrame,
	call *ast.CallExpr,
) (*facts.TypeRef, []facts.SchemaFact, bool) {
	h := caller.decl
	if !frameCallPassesGinContext(caller, call) {
		return nil, nil, false
	}
	fn := calledFuncObject(h.info, call.Fun)
	callee, ok := a.moduleOwnedCallee(fn)
	if !ok {
		return nil, nil, false
	}
	calleeFrame := helperFrame{decl: callee, bindings: helperCallBindings(caller, call, fn)}
	if !helperBindsJSONTypeParam(calleeFrame) {
		return nil, nil, false
	}
	typeArgs := callTypeArgs(h.info, call)
	if len(typeArgs) != 1 {
		return nil, nil, false
	}
	id, ok := a.namedTypeID(typeArgs[0])
	if !ok {
		return nil, nil, false
	}
	return &facts.TypeRef{RefID: id}, nil, true
}

func helperBindsJSONTypeParam(frame helperFrame) bool {
	h := frame.decl
	if h.decl == nil || h.decl.Body == nil {
		return false
	}
	found := false
	ast.Inspect(h.decl.Body, func(n ast.Node) bool {
		if found {
			return false
		}
		call, ok := n.(*ast.CallExpr)
		if !ok {
			return true
		}
		name, recvPkg, ok := routes.GinMethod(h.info, call)
		if ok && recvPkg == routes.GinPkgPath && isRoutedGinContextCall(frame, call) &&
			ginCallBindsJSON(h.info, call, name) && bindArgIsTypeParam(h.info, call) {
			found = true
			return false
		}
		return true
	})
	return found
}

func ginCallBindsJSON(info *gotypes.Info, call *ast.CallExpr, method string) bool {
	switch method {
	case "ShouldBindJSON", "BindJSON", "ShouldBindBodyWithJSON":
		return true
	case "ShouldBindWith", "BindWith", "MustBindWith", "ShouldBindBodyWith":
		return explicitBindingName(info, call) == "JSON"
	default:
		return false
	}
}

func bindArgIsTypeParam(info *gotypes.Info, call *ast.CallExpr) bool {
	if info == nil || call == nil || len(call.Args) == 0 {
		return false
	}
	unary, ok := call.Args[0].(*ast.UnaryExpr)
	if !ok || unary.Op != token.AND {
		return false
	}
	_, ok = gotypes.Unalias(info.TypeOf(unary.X)).(*gotypes.TypeParam)
	return ok
}

func callTypeArgs(info *gotypes.Info, call *ast.CallExpr) []gotypes.Type {
	if info == nil || call == nil {
		return nil
	}
	var exprs []ast.Expr
	switch fun := call.Fun.(type) {
	case *ast.IndexExpr:
		exprs = []ast.Expr{fun.Index}
	case *ast.IndexListExpr:
		exprs = fun.Indices
	default:
		return nil
	}
	out := make([]gotypes.Type, 0, len(exprs))
	for _, expr := range exprs {
		t := info.TypeOf(expr)
		if t == nil {
			return nil
		}
		out = append(out, t)
	}
	return out
}

func nestedQueryHelperOutranks(frame helperFrame, helper *ast.CallExpr, query *ast.CallExpr) bool {
	found := false
	currentPriority := queryHelperPriority(frame.decl.info, helper, query)
	ast.Inspect(helper, func(n ast.Node) bool {
		if found {
			return false
		}
		call, ok := n.(*ast.CallExpr)
		if !ok || call == helper || call == query {
			return true
		}
		if nestedQuery, ok := firstQueryCall(frame, call); ok && nestedQuery == query {
			if name, recvPkg, ok := routes.GinMethod(frame.decl.info, call); ok && recvPkg == routes.GinPkgPath &&
				isRoutedGinContextCall(frame, call) && isGinQueryMethod(name) {
				return true
			}
			if queryHelperPriority(frame.decl.info, call, query) > currentPriority {
				found = true
				return false
			}
		}
		return true
	})
	return found
}

func queryHelperPriority(info *gotypes.Info, helper *ast.CallExpr, query *ast.CallExpr) int {
	if info == nil || helper == nil {
		return 0
	}
	schema, ok := queryHelperSchema(info.TypeOf(helper), helper)
	if !ok {
		return 0
	}
	if !isPrimitiveStringType(schema) {
		return 4
	}
	if queryDefaultValue(info, query) != nil || queryHelperDefault(info, helper, query) != nil || helperReturnsError(info, helper) {
		return 3
	}
	name := strings.ToLower(selectorName(helper.Fun))
	if name != "trimspace" && (strings.Contains(name, "optional") || strings.Contains(name, "required")) {
		return 2
	}
	return 1
}

func isPrimitiveStringType(schema facts.Type) bool {
	if schema.Type != facts.TypePrimitive {
		return false
	}
	prim, ok := schema.Of.(*facts.Prim)
	return ok && prim.Prim == facts.PrimString
}

func helperReturnsError(info *gotypes.Info, helper *ast.CallExpr) bool {
	if info == nil || helper == nil {
		return false
	}
	t := info.TypeOf(helper)
	if tuple, ok := gotypes.Unalias(t).(*gotypes.Tuple); ok && tuple.Len() > 1 {
		last := tuple.At(tuple.Len() - 1)
		return last != nil && isErrorType(last.Type())
	}
	return false
}

func firstQueryCall(frame helperFrame, root ast.Expr) (*ast.CallExpr, bool) {
	var found *ast.CallExpr
	ast.Inspect(root, func(n ast.Node) bool {
		if found != nil {
			return false
		}
		call, ok := n.(*ast.CallExpr)
		if !ok {
			return true
		}
		name, recvPkg, ok := routes.GinMethod(frame.decl.info, call)
		if ok && recvPkg == routes.GinPkgPath && isRoutedGinContextCall(frame, call) && isGinQueryMethod(name) {
			found = call
			return false
		}
		return true
	})
	return found, found != nil
}

func isGinQueryMethod(name string) bool {
	switch name {
	case "Query", "DefaultQuery", "GetQuery", "QueryArray", "GetQueryArray", "QueryMap", "GetQueryMap":
		return true
	default:
		return false
	}
}

func queryDefaultValue(info *gotypes.Info, query *ast.CallExpr) *facts.LiteralValue {
	if query == nil || selectorName(query.Fun) != "DefaultQuery" || len(query.Args) < 2 {
		return nil
	}
	return literalValue(info, query.Args[1])
}

func queryHelperSchema(t gotypes.Type, helper *ast.CallExpr) (facts.Type, bool) {
	if t == nil {
		if selectorName(helper.Fun) == "TrimSpace" {
			return facts.PrimitiveType(facts.StringPrim()), true
		}
		return facts.Type{}, false
	}
	if tuple, ok := gotypes.Unalias(t).(*gotypes.Tuple); ok && tuple.Len() > 0 {
		t = tuple.At(0).Type()
	}
	if ptr, ok := gotypes.Unalias(t).(*gotypes.Pointer); ok {
		t = ptr.Elem()
	}
	if slice, ok := gotypes.Unalias(t).(*gotypes.Slice); ok {
		elem, ok := queryHelperSchema(slice.Elem(), helper)
		if !ok {
			return facts.Type{}, false
		}
		return facts.ArrayType(elem), true
	}
	if array, ok := gotypes.Unalias(t).(*gotypes.Array); ok {
		elem, ok := queryHelperSchema(array.Elem(), helper)
		if !ok {
			return facts.Type{}, false
		}
		return facts.ArrayType(elem), true
	}
	if mapped, ok := gotypes.Unalias(t).(*gotypes.Map); ok {
		key, keyOK := queryHelperSchema(mapped.Key(), helper)
		value, valueOK := queryHelperSchema(mapped.Elem(), helper)
		if !keyOK || !valueOK {
			return facts.Type{}, false
		}
		return facts.MapTypeOf(key, value), true
	}
	if named, ok := gotypes.Unalias(t).(*gotypes.Named); ok {
		if obj := named.Obj(); obj != nil && obj.Pkg() != nil {
			if obj.Pkg().Path() == "github.com/google/uuid" && obj.Name() == "UUID" {
				return facts.WellKnownType(facts.WellKnownUUID), true
			}
			if obj.Pkg().Path() == "time" && obj.Name() == "Time" {
				return facts.WellKnownType(facts.WellKnownDateTime), true
			}
		}
		t = named.Underlying()
	}
	if basic, ok := gotypes.Unalias(t).(*gotypes.Basic); ok {
		switch basic.Kind() {
		case gotypes.String:
			return facts.PrimitiveType(facts.StringPrim()), true
		case gotypes.Bool:
			return facts.PrimitiveType(facts.BoolPrim()), true
		case gotypes.Int, gotypes.Int8, gotypes.Int16, gotypes.Int32, gotypes.Int64:
			return facts.PrimitiveType(facts.IntPrim(64, true)), true
		case gotypes.Uint, gotypes.Uint8, gotypes.Uint16, gotypes.Uint32, gotypes.Uint64:
			return facts.PrimitiveType(facts.IntPrim(64, false)), true
		case gotypes.Float32:
			return facts.PrimitiveType(facts.FloatPrim(32)), true
		case gotypes.Float64:
			return facts.PrimitiveType(facts.FloatPrim(64)), true
		}
	}
	if selectorName(helper.Fun) == "TrimSpace" {
		return facts.PrimitiveType(facts.StringPrim()), true
	}
	return facts.Type{}, false
}

func queryHelperRequiredFromCallee(info *gotypes.Info, helper *ast.CallExpr, callee handlerDecl, query *ast.CallExpr) bool {
	lowerName := strings.ToLower(selectorName(helper.Fun))
	if strings.Contains(lowerName, "optional") {
		return false
	}
	if queryHelperDefaultFromArgs(info, helper, signatureOf(info, helper.Fun)) != nil {
		return false
	}
	if queryDefaultValue(callee.info, query) != nil {
		return false
	}
	if selectorName(query.Fun) == "DefaultQuery" || selectorName(query.Fun) == "GetQuery" {
		return false
	}
	if strings.Contains(lowerName, "required") {
		return true
	}
	if helperEmptyStringTolerant(callee, query) {
		return false
	}
	return helperReturnsError(info, helper)
}

func queryHelperRequiredFromDirectCallee(info *gotypes.Info, helper *ast.CallExpr, callee handlerDecl, query *ast.CallExpr) bool {
	lowerName := strings.ToLower(selectorName(helper.Fun))
	if strings.Contains(lowerName, "optional") {
		return false
	}
	if queryHelperDefault(info, helper, query) != nil {
		return false
	}
	if queryDefaultValue(info, query) != nil {
		return false
	}
	if selectorName(query.Fun) == "DefaultQuery" || selectorName(query.Fun) == "GetQuery" {
		return false
	}
	if strings.Contains(lowerName, "required") {
		return true
	}
	sig := signatureOf(info, helper.Fun)
	if sig != nil && sig.Params() != nil {
		for i, arg := range helper.Args {
			if i >= sig.Params().Len() || !exprContainsCall(arg, query) {
				continue
			}
			if helperParamEmptyStringTolerant(callee, sig.Params().At(i)) {
				return false
			}
		}
	}
	return helperReturnsError(info, helper)
}

func signatureOf(info *gotypes.Info, expr ast.Expr) *gotypes.Signature {
	sig, _ := gotypes.Unalias(info.TypeOf(expr)).(*gotypes.Signature)
	return sig
}

func queryHelperDefault(info *gotypes.Info, helper *ast.CallExpr, query *ast.CallExpr) *facts.LiteralValue {
	sig, ok := gotypes.Unalias(info.TypeOf(helper.Fun)).(*gotypes.Signature)
	if !ok || sig.Params() == nil {
		return nil
	}
	afterQuery := query == nil
	for i, arg := range helper.Args {
		if !afterQuery {
			if arg == query || exprContainsCall(arg, query) {
				afterQuery = true
			}
			continue
		}
		if i >= sig.Params().Len() || !isDefaultParamName(sig.Params().At(i).Name()) {
			continue
		}
		if value := literalValue(info, arg); value != nil {
			return value
		}
	}
	return nil
}

func queryHelperDefaultFromArgs(info *gotypes.Info, helper *ast.CallExpr, sig *gotypes.Signature) *facts.LiteralValue {
	if sig == nil || sig.Params() == nil {
		return nil
	}
	for i, arg := range helper.Args {
		if i >= sig.Params().Len() || !isDefaultParamName(sig.Params().At(i).Name()) {
			continue
		}
		if value := literalValue(info, arg); value != nil {
			return value
		}
	}
	return nil
}

func helperEmptyStringTolerant(h handlerDecl, query *ast.CallExpr) bool {
	queryVars := queryResultVars(h, query)
	found := false
	ast.Inspect(h.decl.Body, func(n ast.Node) bool {
		if found {
			return false
		}
		ifStmt, ok := n.(*ast.IfStmt)
		if !ok || !exprChecksEmptyString(h.info, ifStmt.Cond, queryVars) {
			return true
		}
		for _, stmt := range ifStmt.Body.List {
			ret, ok := stmt.(*ast.ReturnStmt)
			if !ok || len(ret.Results) == 0 {
				continue
			}
			if returnTreatsEmptyStringAsOptional(ret) {
				found = true
				return false
			}
		}
		return true
	})
	return found
}

func helperParamEmptyStringTolerant(h handlerDecl, param *gotypes.Var) bool {
	if h.decl == nil || h.decl.Body == nil || param == nil {
		return false
	}
	queryVars := map[gotypes.Object]bool{param: true}
	found := false
	ast.Inspect(h.decl.Body, func(n ast.Node) bool {
		if found {
			return false
		}
		ifStmt, ok := n.(*ast.IfStmt)
		if !ok || !exprChecksEmptyString(h.info, ifStmt.Cond, queryVars) {
			return true
		}
		for _, stmt := range ifStmt.Body.List {
			ret, ok := stmt.(*ast.ReturnStmt)
			if !ok || len(ret.Results) == 0 {
				continue
			}
			if returnTreatsEmptyStringAsOptional(ret) {
				found = true
				return false
			}
		}
		return true
	})
	return found
}

func returnTreatsEmptyStringAsOptional(ret *ast.ReturnStmt) bool {
	if ret == nil || len(ret.Results) < 2 || !isNilIdent(ret.Results[len(ret.Results)-1]) {
		return false
	}
	for _, result := range ret.Results[:len(ret.Results)-1] {
		if isZeroValueExpr(result) {
			return true
		}
	}
	return false
}

func isZeroValueExpr(expr ast.Expr) bool {
	if isNilIdent(expr) {
		return true
	}
	switch value := expr.(type) {
	case *ast.BasicLit:
		switch value.Kind {
		case token.INT, token.FLOAT:
			return value.Value == "0" || value.Value == "0.0"
		case token.STRING:
			return isEmptyStringLiteral(value)
		}
	case *ast.Ident:
		return value.Name == "false"
	}
	return false
}

func queryResultVars(h handlerDecl, query *ast.CallExpr) map[gotypes.Object]bool {
	out := map[gotypes.Object]bool{}
	ast.Inspect(h.decl.Body, func(n ast.Node) bool {
		assign, ok := n.(*ast.AssignStmt)
		if !ok {
			return true
		}
		for i, rhs := range assign.Rhs {
			if i >= len(assign.Lhs) || !exprContainsCall(rhs, query) {
				continue
			}
			id, ok := assign.Lhs[i].(*ast.Ident)
			if ok {
				if obj := h.info.ObjectOf(id); obj != nil {
					out[obj] = true
				}
			}
		}
		return true
	})
	return out
}

func exprChecksEmptyString(info *gotypes.Info, expr ast.Expr, queryVars map[gotypes.Object]bool) bool {
	switch node := expr.(type) {
	case *ast.BinaryExpr:
		if node.Op == token.EQL || node.Op == token.NEQ {
			return (exprIsQueryValue(info, node.X, queryVars) && isEmptyStringLiteral(node.Y)) ||
				(isEmptyStringLiteral(node.X) && exprIsQueryValue(info, node.Y, queryVars))
		}
		return exprChecksEmptyString(info, node.X, queryVars) || exprChecksEmptyString(info, node.Y, queryVars)
	case *ast.ParenExpr:
		return exprChecksEmptyString(info, node.X, queryVars)
	}
	return false
}

func exprIsQueryValue(info *gotypes.Info, expr ast.Expr, queryVars map[gotypes.Object]bool) bool {
	if call, ok := expr.(*ast.CallExpr); ok {
		if selectorName(call.Fun) == "TrimSpace" && len(call.Args) == 1 {
			return exprIsQueryValue(info, call.Args[0], queryVars)
		}
		name, recvPkg, ok := routes.GinMethod(info, call)
		return ok && recvPkg == routes.GinPkgPath && isGinQueryMethod(name)
	}
	id, ok := expr.(*ast.Ident)
	return ok && queryVars[info.ObjectOf(id)]
}

func isNilIdent(expr ast.Expr) bool {
	id, ok := expr.(*ast.Ident)
	return ok && id.Name == "nil"
}

func exprContainsCall(expr ast.Expr, target *ast.CallExpr) bool {
	if expr == nil || target == nil {
		return false
	}
	found := false
	ast.Inspect(expr, func(n ast.Node) bool {
		if found {
			return false
		}
		call, ok := n.(*ast.CallExpr)
		if ok && call == target {
			found = true
			return false
		}
		return true
	})
	return found
}

func isDefaultParamName(name string) bool {
	lower := strings.ToLower(name)
	return strings.Contains(lower, "default") || strings.Contains(lower, "fallback")
}

func literalValue(info *gotypes.Info, expr ast.Expr) *facts.LiteralValue {
	if value := constValueOf(info, expr); value != nil {
		return literalValueFromConstant(value)
	}
	switch value := expr.(type) {
	case *ast.BasicLit:
		switch value.Kind {
		case token.STRING:
			unquoted, err := strconv.Unquote(value.Value)
			if err != nil {
				return nil
			}
			return &facts.LiteralValue{Type: "string", Value: unquoted}
		case token.INT, token.FLOAT:
			return &facts.LiteralValue{Type: "number", Value: value.Value}
		}
	case *ast.Ident:
		if value.Name == "true" {
			return &facts.LiteralValue{Type: "bool", Value: true}
		}
		if value.Name == "false" {
			return &facts.LiteralValue{Type: "bool", Value: false}
		}
	}
	return nil
}

func constValueOf(info *gotypes.Info, expr ast.Expr) constant.Value {
	if info == nil || expr == nil {
		return nil
	}
	if tv, ok := info.Types[expr]; ok && tv.Value != nil {
		return tv.Value
	}
	if ident := leafIdent(expr); ident != nil {
		if c, ok := info.ObjectOf(ident).(*gotypes.Const); ok {
			return c.Val()
		}
	}
	return nil
}

func literalValueFromConstant(value constant.Value) *facts.LiteralValue {
	switch value.Kind() {
	case constant.String:
		return &facts.LiteralValue{Type: "string", Value: constant.StringVal(value)}
	case constant.Bool:
		return &facts.LiteralValue{Type: "bool", Value: constant.BoolVal(value)}
	case constant.Int:
		return &facts.LiteralValue{Type: "number", Value: value.ExactString()}
	case constant.Float:
		number := value.ExactString()
		if strings.Contains(number, "/") {
			if f, ok := constant.Float64Val(value); ok {
				number = strconv.FormatFloat(f, 'g', -1, 64)
			}
		}
		return &facts.LiteralValue{Type: "number", Value: number}
	default:
		return nil
	}
}

func firstLiteral(values ...*facts.LiteralValue) *facts.LiteralValue {
	for _, value := range values {
		if value != nil {
			return value
		}
	}
	return nil
}

func isErrorType(t gotypes.Type) bool {
	named, ok := gotypes.Unalias(t).(*gotypes.Named)
	if !ok || named.Obj() == nil {
		return false
	}
	return named.Obj().Name() == "error" && named.Obj().Pkg() == nil
}

func selectorName(expr ast.Expr) string {
	switch fun := expr.(type) {
	case *ast.SelectorExpr:
		return fun.Sel.Name
	case *ast.Ident:
		return fun.Name
	default:
		return ""
	}
}

// bindRequestType resolves ShouldBindJSON(&x), ShouldBindJSON(ptr), and
// ShouldBindJSON(new(T)) to the bound named type. Gin accepts all of these
// pointer-bearing shapes; restricting extraction to the address-of syntax would
// silently lose an otherwise statically known body.
func (a *Analyzer) bindRequestType(info *gotypes.Info, call *ast.CallExpr) (*facts.TypeRef, gotypes.Type, bool) {
	if info == nil || len(call.Args) < 1 {
		return nil, nil, false
	}
	bound := info.TypeOf(call.Args[0])
	if bound == nil {
		return nil, nil, false
	}
	if pointer, ok := gotypes.Unalias(bound).(*gotypes.Pointer); ok {
		bound = pointer.Elem()
	}
	id, ok := a.namedTypeID(bound)
	if !ok {
		return nil, nil, false
	}
	return &facts.TypeRef{RefID: id}, bound, true
}

func bindContentType(method string, info *gotypes.Info, call *ast.CallExpr, bound gotypes.Type) string {
	switch explicitBindingName(info, call) {
	case "FormMultipart":
		return "multipart/form-data"
	case "Form", "FormPost":
		return "application/x-www-form-urlencoded"
	case "JSON":
		return "application/json"
	}
	if typeContainsMultipartFile(bound) {
		return "multipart/form-data"
	}
	if typeHasFormTag(bound) {
		return "application/x-www-form-urlencoded"
	}
	if method == "Bind" || method == "ShouldBind" {
		return ""
	}
	return ""
}

func explicitBindingName(info *gotypes.Info, call *ast.CallExpr) string {
	if info == nil || len(call.Args) < 2 {
		return ""
	}
	switch arg := call.Args[1].(type) {
	case *ast.SelectorExpr:
		object := info.ObjectOf(arg.Sel)
		if object == nil || object.Pkg() == nil || object.Pkg().Path() != routes.GinPkgPath+"/binding" {
			return ""
		}
		return object.Name()
	case *ast.Ident:
		if object := info.ObjectOf(arg); object != nil && object.Pkg() != nil && object.Pkg().Path() == routes.GinPkgPath+"/binding" {
			return object.Name()
		}
		return ""
	default:
		return ""
	}
}

func unsupportedGinBodyBindingReason(method string) string {
	return method + " uses a non-JSON wire format whose field naming cannot be derived from gnr8's JSON/form schema"
}

const rawGinBodyReason = "raw request bytes do not state a media type or schema"

func formField(name string, schema facts.Type, required bool) facts.FieldFact {
	return facts.FieldFact{
		JSONName:                  name,
		SerializerMayOmit:         !required,
		DeserializerAcceptsAbsent: !required,
		DeserializerAcceptsNull:   false,
		SerializerMayEmitNull:     false,
		ValidatorRequiresPresence: required,
		ValidatorRejectsNull:      false,
		Schema:                    schema,
	}
}

func addMultipartFileField(
	formFields map[string]facts.FieldFact,
	manualFormFields map[string]bool,
	formHasFile *bool,
	name string,
) {
	formFields[name] = formField(name, facts.PrimitiveType(facts.BytesPrim()), true)
	manualFormFields[name] = true
	*formHasFile = true
}

// formMapUnrepresentable is why a `PostFormMap`/`GetPostFormMap` read states no field.
//
// Those accessors collect the parts whose names are spelled `field[key]`, and a form
// body field carries a schema and nothing else — there is no serialization fact beside
// it, and the document emits no `encoding` object — so a map-typed field would publish
// OpenAPI's default form/explode expansion, which drops the `field[` prefix the server
// reads by. A read whose wire shape the artifacts cannot state is reported, never
// published under a shape that contradicts it.
const formMapUnrepresentable = "form map accessor reads `field[key]` parts, which a form body field cannot state"

func formAccessSchema(method string) facts.Type {
	stringType := facts.PrimitiveType(facts.StringPrim())
	if method == "PostFormArray" || method == "GetPostFormArray" {
		return facts.ArrayType(stringType)
	}
	return stringType
}

func isFormContentType(contentType string) bool {
	return contentType == "multipart/form-data" || contentType == "application/x-www-form-urlencoded"
}

func (a *Analyzer) addBoundFormFields(
	frame helperFrame,
	call *ast.CallExpr,
	fields map[string]facts.FieldFact,
	route routes.Route,
	diags *diag.Accumulator,
) (string, bool) {
	bound := boundTypeFromCall(frame, call)
	params, ok := a.parametersFromBoundType(bound, "form", frame.decl.fset, route, diags, map[string]bool{})
	if !ok {
		return "", false
	}
	for _, param := range params {
		field := formField(param.Name, param.Schema, param.Required)
		if param.Default != nil {
			field.Meta = &facts.FieldMeta{Default: param.Default}
		}
		existing, exists := fields[param.Name]
		if !exists {
			fields[param.Name] = field
			continue
		}
		if !reflect.DeepEqual(existing.Schema, field.Schema) {
			existingSpecificity := parameterSchemaSpecificity(existing.Schema)
			incomingSpecificity := parameterSchemaSpecificity(field.Schema)
			switch {
			case incomingSpecificity > existingSpecificity:
				existing.Schema = field.Schema
			case incomingSpecificity == existingSpecificity:
				if diags != nil {
					diags.RequestBodyUnresolved(
						param.Name,
						route.Method,
						untypedRouteLabel(route),
						"conflicting extracted schemas for form field "+param.Name,
						param.Span.File,
						param.Span.StartLine,
					)
				}
			}
		}
		existing.ValidatorRequiresPresence = existing.ValidatorRequiresPresence || field.ValidatorRequiresPresence
		existing.DeserializerAcceptsAbsent = !existing.ValidatorRequiresPresence
		existing.SerializerMayOmit = existing.DeserializerAcceptsAbsent
		if existing.Meta == nil {
			existing.Meta = field.Meta
		}
		fields[param.Name] = existing
	}
	refID, _ := a.namedTypeID(bound)
	return refID, true
}

func syntheticFormSchemaIdentity(handler string) (id string, name string) {
	base := exportedIdentifier(handler)
	if base == "" {
		base = "Request"
	}
	name = base + "FormRequest"
	return "__synthetic." + name, name
}

func syntheticRawRequestSchemaIdentity(handler string) (id string, name string) {
	base := exportedIdentifier(handler)
	if base == "" {
		base = "Request"
	}
	name = base + "RawRequest"
	return "__synthetic." + name, name
}

func syntheticResponseSchemaIdentity(handler string, status uint16) (id string, name string) {
	base := exportedIdentifier(handler)
	if base == "" {
		base = "Response"
	}
	name = base + strconv.FormatUint(uint64(status), 10) + "Response"
	return "__synthetic." + name, name
}

func exportedIdentifier(name string) string {
	if name == "" {
		return ""
	}
	return strings.ToUpper(name[:1]) + name[1:]
}

func typeContainsMultipartFile(t gotypes.Type) bool {
	return typeContainsMultipartFileSeen(t, map[string]bool{})
}

func typeContainsMultipartFileSeen(t gotypes.Type, seen map[string]bool) bool {
	if t == nil {
		return false
	}
	key := t.String()
	if seen[key] {
		return false
	}
	seen[key] = true
	switch u := gotypes.Unalias(t).(type) {
	case *gotypes.Pointer:
		return typeContainsMultipartFileSeen(u.Elem(), seen)
	case *gotypes.Slice:
		return typeContainsMultipartFileSeen(u.Elem(), seen)
	case *gotypes.Array:
		return typeContainsMultipartFileSeen(u.Elem(), seen)
	case *gotypes.Named:
		obj := u.Obj()
		if obj != nil && obj.Pkg() != nil && obj.Pkg().Path() == "mime/multipart" && obj.Name() == "FileHeader" {
			return true
		}
		return typeContainsMultipartFileSeen(u.Underlying(), seen)
	case *gotypes.Struct:
		for i := 0; i < u.NumFields(); i++ {
			if typeContainsMultipartFileSeen(u.Field(i).Type(), seen) {
				return true
			}
		}
	}
	return false
}

func typeHasFormTag(t gotypes.Type) bool {
	return typeHasFormTagSeen(t, map[string]bool{})
}

func typeHasFormTagSeen(t gotypes.Type, seen map[string]bool) bool {
	if t == nil {
		return false
	}
	key := t.String()
	if seen[key] {
		return false
	}
	seen[key] = true
	switch u := gotypes.Unalias(t).(type) {
	case *gotypes.Pointer:
		return typeHasFormTagSeen(u.Elem(), seen)
	case *gotypes.Named:
		return typeHasFormTagSeen(u.Underlying(), seen)
	case *gotypes.Struct:
		for i := 0; i < u.NumFields(); i++ {
			tag := reflect.StructTag(u.Tag(i))
			if raw, ok := tag.Lookup("form"); ok && raw != "" && raw != "-" {
				return true
			}
			if u.Field(i).Embedded() && typeHasFormTagSeen(u.Field(i).Type(), seen) {
				return true
			}
		}
	}
	return false
}

// analyzeJSON resolves a Gin JSON renderer's (status, body) arguments: status
// from go/constant, body from the named type of y. A dynamic/unresolvable body
// emits a WARN (D-05) and records the status with a nil body so the response is
// never silently dropped.
func (a *Analyzer) analyzeJSON(
	h handlerDecl,
	call *ast.CallExpr,
	route routes.Route,
	cf *CodeFacts,
	seenStatus map[uint16]bool,
	provisionalStatus map[uint16]bool,
	diags *diag.Accumulator,
) {
	a.analyzeJSONInFrame(helperFrame{decl: h}, call, route, cf, seenStatus, provisionalStatus, diags)
}

func (a *Analyzer) analyzeJSONInFrame(
	frame helperFrame,
	call *ast.CallExpr,
	route routes.Route,
	cf *CodeFacts,
	seenStatus map[uint16]bool,
	provisionalStatus map[uint16]bool,
	diags *diag.Accumulator,
) {
	h := frame.decl
	if len(call.Args) < 2 {
		return
	}
	status, ok := responseStatusInFrame(frame, call, 0)
	if !ok {
		file, line := positionOf(h.fset, call.Pos())
		diags.DynamicResponse(route.Method, untypedRouteLabel(route), route.Handler, "non-constant HTTP status", file, line)
		return
	}

	var body *facts.TypeRef
	if id, schema, ok := a.syntheticJSONResponse(h, call.Args[1], route.Handler, status); ok {
		body = &facts.TypeRef{RefID: id}
		cf.Schemas = append(cf.Schemas, schema)
	} else if id, ok := a.namedTypeID(frameTypeOf(frame, call.Args[1])); ok {
		body = &facts.TypeRef{RefID: id}
	} else {
		file, line := positionOf(h.fset, call.Pos())
		diags.DynamicResponse(route.Method, untypedRouteLabel(route), route.Handler, "response body does not resolve to a named type", file, line)
	}
	file, line := positionOf(h.fset, call.Pos())
	a.addJSONResponse(cf, seenStatus, provisionalStatus, facts.ResponseFact{
		Status:       status,
		Body:         body,
		ContentTypes: []string{"application/json"},
	}, route, diags, file, line)
}

func (a *Analyzer) analyzeStatus(
	h handlerDecl,
	call *ast.CallExpr,
	route routes.Route,
	cf *CodeFacts,
	seenStatus map[uint16]bool,
	provisionalStatus map[uint16]bool,
	provisional bool,
	diags *diag.Accumulator,
) {
	a.analyzeStatusInFrame(helperFrame{decl: h}, call, route, cf, seenStatus, provisionalStatus, provisional, diags)
}

func (a *Analyzer) analyzeStatusInFrame(
	frame helperFrame,
	call *ast.CallExpr,
	route routes.Route,
	cf *CodeFacts,
	seenStatus map[uint16]bool,
	provisionalStatus map[uint16]bool,
	provisional bool,
	diags *diag.Accumulator,
) {
	h := frame.decl
	if len(call.Args) < 1 {
		return
	}
	status, ok := responseStatusInFrame(frame, call, 0)
	if !ok {
		file, line := positionOf(h.fset, call.Pos())
		diags.DynamicResponse(route.Method, untypedRouteLabel(route), route.Handler, "non-constant HTTP status", file, line)
		return
	}
	a.addResponse(cf, seenStatus, provisionalStatus, facts.ResponseFact{Status: status}, provisional)
}

// ginOpaqueRendererMediaTypes names the media types each opaque renderer writes
// in the selected Gin release.
//
// One table serves the handler body and the bounded-helper traversal, so a renderer
// cannot answer one media type through a direct call and another through a helper.
// Its callers switch on exactly these names; the bool distinguishes a media type
// the selected Gin release states from one gnr8 cannot determine.
//
// Render and Negotiate are deliberately absent: they choose their serializer from a
// value or from the request's Accept header, so no media type is stated in the source.
// Their callers emit an unresolved diagnostic rather than giving the operation a
// guessed response.
func ginOpaqueRendererMediaTypes(method, ginVersion string) ([]string, bool) {
	switch method {
	case "String":
		return []string{"text/plain"}, true
	case "HTML":
		return []string{"text/html"}, true
	case "SecureJSON":
		return []string{"application/json"}, true
	case "JSONP":
		// Context.JSONP renders ordinary JSON when callback is absent and
		// padded JavaScript when it is present.
		return []string{"application/json", "application/javascript"}, true
	case "XML":
		return []string{"application/xml"}, true
	case "YAML":
		contentType, ok := ginYAMLRendererMediaType(ginVersion)
		if !ok {
			return nil, false
		}
		return []string{contentType}, true
	case "TOML":
		return []string{"application/toml"}, true
	case "ProtoBuf":
		return []string{"application/x-protobuf"}, true
	case "BSON":
		return []string{"application/bson"}, true
	}
	return nil, false
}

// ginYAMLRendererMediaType follows the selected Gin module's one versioned
// behavior change: releases through v1.9 write application/x-yaml, while v1.10
// and later v1 releases write application/yaml. A version outside the v1 module
// line states no known answer and is diagnosed by the caller rather than guessed.
func ginYAMLRendererMediaType(version string) (string, bool) {
	const prefix = "v1."
	if !strings.HasPrefix(version, prefix) {
		return "", false
	}
	remainder := strings.TrimPrefix(version, prefix)
	minorText, _, found := strings.Cut(remainder, ".")
	if !found {
		return "", false
	}
	minor, err := strconv.Atoi(minorText)
	if err != nil {
		return "", false
	}
	if minor >= 10 {
		return "application/yaml", true
	}
	return "application/x-yaml", true
}

// analyzeOpaqueResponse records renderers whose exact wire bytes cannot be
// represented by gnr8's typed JSON response model. Keeping the body opaque
// preserves the status and media type without pretending another serializer's
// output follows the source type's JSON shape.
func (a *Analyzer) analyzeOpaqueResponse(
	h handlerDecl,
	call *ast.CallExpr,
	method string,
	route routes.Route,
	cf *CodeFacts,
	seenStatus map[uint16]bool,
	provisionalStatus map[uint16]bool,
	diags *diag.Accumulator,
) {
	a.analyzeOpaqueResponseInFrame(helperFrame{decl: h}, call, method, route, cf, seenStatus, provisionalStatus, diags)
}

func (a *Analyzer) analyzeOpaqueResponseInFrame(
	frame helperFrame,
	call *ast.CallExpr,
	method string,
	route routes.Route,
	cf *CodeFacts,
	seenStatus map[uint16]bool,
	provisionalStatus map[uint16]bool,
	diags *diag.Accumulator,
) {
	h := frame.decl
	if len(call.Args) < 1 {
		return
	}
	contentTypes, mediaTypeKnown := ginOpaqueRendererMediaTypes(method, a.ginVersion)
	if !mediaTypeKnown {
		if diags != nil {
			file, line := positionOf(h.fset, call.Pos())
			diags.DynamicResponse(
				route.Method,
				untypedRouteLabel(route),
				route.Handler,
				method+" response media type is not known for Gin "+strconv.Quote(a.ginVersion),
				file,
				line,
			)
		}
		return
	}
	status, ok := responseStatusInFrame(frame, call, 0)
	if !ok {
		file, line := positionOf(h.fset, call.Pos())
		diags.DynamicResponse(route.Method, untypedRouteLabel(route), route.Handler, "non-constant HTTP status", file, line)
		return
	}
	a.addResponse(cf, seenStatus, provisionalStatus, facts.ResponseFact{
		Status:       status,
		BodyKind:     "binary",
		ContentType:  contentTypes[0],
		ContentTypes: contentTypes,
	}, false)
}

func (a *Analyzer) reportUnresolvedGinResponse(
	frame helperFrame,
	call *ast.CallExpr,
	method string,
	route routes.Route,
	diags *diag.Accumulator,
) {
	if diags == nil {
		return
	}
	file, line := positionOf(frame.decl.fset, call.Pos())
	diags.ResponseSchemaUnresolved(
		route.Method,
		untypedRouteLabel(route),
		route.Handler,
		method+" selects its renderer or media type at runtime; response omitted rather than guessed",
		file,
		line,
	)
}

func (a *Analyzer) analyzeBinaryStatus(
	cf *CodeFacts,
	seenStatus map[uint16]bool,
	provisionalStatus map[uint16]bool,
	status uint16,
	contentType string,
) {
	a.addResponse(cf, seenStatus, provisionalStatus, facts.ResponseFact{
		Status:       status,
		BodyKind:     "binary",
		ContentType:  responseContentType(contentType),
		ContentTypes: responseContentTypes(responseContentType(contentType)),
	}, false)
}

func (a *Analyzer) addSSEResponse(
	cf *CodeFacts,
	seenStatus map[uint16]bool,
	provisionalStatus map[uint16]bool,
) {
	a.addResponse(cf, seenStatus, provisionalStatus, facts.ResponseFact{
		Status:       200,
		BodyKind:     "sse",
		ContentType:  "text/event-stream",
		ContentTypes: []string{"text/event-stream"},
	}, false)
}

func streamCallContainsSSEvent(frame helperFrame, stream *ast.CallExpr) bool {
	found := false
	for _, arg := range stream.Args {
		ast.Inspect(arg, func(n ast.Node) bool {
			if found {
				return false
			}
			call, ok := n.(*ast.CallExpr)
			if !ok {
				return true
			}
			name, recvPkg, ok := routes.GinMethod(frame.decl.info, call)
			if ok && recvPkg == routes.GinPkgPath && name == "SSEvent" && isRoutedGinContextCall(frame, call) {
				found = true
				return false
			}
			return true
		})
	}
	return found
}

func (a *Analyzer) analyzeData(
	h handlerDecl,
	call *ast.CallExpr,
	route routes.Route,
	cf *CodeFacts,
	seenStatus map[uint16]bool,
	provisionalStatus map[uint16]bool,
	diags *diag.Accumulator,
) {
	a.analyzeDataInFrame(helperFrame{decl: h}, call, route, cf, seenStatus, provisionalStatus, diags)
}

func (a *Analyzer) analyzeDataInFrame(
	frame helperFrame,
	call *ast.CallExpr,
	route routes.Route,
	cf *CodeFacts,
	seenStatus map[uint16]bool,
	provisionalStatus map[uint16]bool,
	diags *diag.Accumulator,
) {
	h := frame.decl
	if len(call.Args) < 3 {
		return
	}
	status, ok := responseStatusInFrame(frame, call, 0)
	if !ok {
		file, line := positionOf(h.fset, call.Pos())
		diags.DynamicResponse(route.Method, untypedRouteLabel(route), route.Handler, "non-constant HTTP status", file, line)
		return
	}
	if !isByteSlice(frameTypeOf(frame, call.Args[2])) {
		file, line := positionOf(h.fset, call.Pos())
		diags.ResponseSchemaUnresolved(route.Method, untypedRouteLabel(route), route.Handler, "unsupported binary response pattern: Gin Data payload is not []byte (GO-05)", file, line)
		return
	}
	contentType := "application/octet-stream"
	if value, ok := a.stringValueInFrame(frame, call.Args[1]); ok {
		contentType = responseContentType(value)
	} else {
		file, line := positionOf(h.fset, call.Pos())
		diags.ResponseMediaTypeUnresolved(route.Method, untypedRouteLabel(route), "unsupported binary response pattern: Gin Data content type is dynamic; defaulting to application/octet-stream (GO-05)", file, line)
	}
	a.addResponse(cf, seenStatus, provisionalStatus, facts.ResponseFact{
		Status:       status,
		BodyKind:     "binary",
		ContentType:  contentType,
		ContentTypes: responseContentTypes(contentType),
	}, false)
}

func (a *Analyzer) analyzeDataFromReader(
	h handlerDecl,
	call *ast.CallExpr,
	route routes.Route,
	cf *CodeFacts,
	seenStatus map[uint16]bool,
	provisionalStatus map[uint16]bool,
	diags *diag.Accumulator,
) {
	a.analyzeDataFromReaderInFrame(helperFrame{decl: h}, call, route, cf, seenStatus, provisionalStatus, diags)
}

func (a *Analyzer) analyzeDataFromReaderInFrame(
	frame helperFrame,
	call *ast.CallExpr,
	route routes.Route,
	cf *CodeFacts,
	seenStatus map[uint16]bool,
	provisionalStatus map[uint16]bool,
	diags *diag.Accumulator,
) {
	h := frame.decl
	if len(call.Args) < 3 {
		return
	}
	status, ok := responseStatusInFrame(frame, call, 0)
	if !ok {
		file, line := positionOf(h.fset, call.Pos())
		diags.DynamicResponse(route.Method, untypedRouteLabel(route), route.Handler, "non-constant HTTP status", file, line)
		return
	}
	contentType := "application/octet-stream"
	if value, ok := a.stringValueInFrame(frame, call.Args[2]); ok {
		contentType = responseContentType(value)
	} else {
		file, line := positionOf(h.fset, call.Pos())
		diags.ResponseMediaTypeUnresolved(route.Method, untypedRouteLabel(route), "unsupported binary response pattern: Gin DataFromReader content type is dynamic; defaulting to application/octet-stream (GO-05)", file, line)
	}
	a.addResponse(cf, seenStatus, provisionalStatus, facts.ResponseFact{
		Status:       status,
		BodyKind:     "binary",
		ContentType:  contentType,
		ContentTypes: responseContentTypes(contentType),
	}, false)
}

func (a *Analyzer) analyzeRedirect(
	h handlerDecl,
	call *ast.CallExpr,
	statusIndex int,
	route routes.Route,
	cf *CodeFacts,
	seenStatus map[uint16]bool,
	provisionalStatus map[uint16]bool,
	diags *diag.Accumulator,
) {
	if call == nil || statusIndex >= len(call.Args) {
		return
	}
	status, ok := statusOf(h.info, call.Args[statusIndex])
	if !ok || status < 300 || status >= 400 {
		if diags != nil {
			file, line := positionOf(h.fset, call.Pos())
			diags.DynamicResponse(
				route.Method,
				untypedRouteLabel(route),
				route.Handler,
				"redirect status must be a constant 3xx HTTP status",
				file,
				line,
			)
		}
		return
	}
	a.addResponse(cf, seenStatus, provisionalStatus, facts.ResponseFact{
		Status:   status,
		BodyKind: "empty",
	}, false)
}

func (a *Analyzer) analyzeRedirectInFrame(
	frame helperFrame,
	call *ast.CallExpr,
	statusIndex int,
	route routes.Route,
	cf *CodeFacts,
	seenStatus map[uint16]bool,
	provisionalStatus map[uint16]bool,
	diags *diag.Accumulator,
) {
	if call == nil || statusIndex >= len(call.Args) {
		return
	}
	status, ok := statusOf(frame.decl.info, call.Args[statusIndex])
	if !ok {
		status, ok = statusFromLiteral(frameLiteralValue(frame, call.Args[statusIndex]))
	}
	if !ok || status < 300 || status >= 400 {
		if diags != nil {
			file, line := positionOf(frame.decl.fset, call.Pos())
			diags.DynamicResponse(
				route.Method,
				untypedRouteLabel(route),
				route.Handler,
				"redirect status must be a constant 3xx HTTP status",
				file,
				line,
			)
		}
		return
	}
	a.addResponse(cf, seenStatus, provisionalStatus, facts.ResponseFact{
		Status:   status,
		BodyKind: "empty",
	}, false)
}

func statusFromLiteral(value *facts.LiteralValue) (uint16, bool) {
	if value == nil || value.Type != "number" {
		return 0, false
	}
	text, ok := value.Value.(string)
	if !ok {
		return 0, false
	}
	integer, err := strconv.ParseInt(text, 10, 64)
	if err != nil {
		return 0, false
	}
	return httpStatusInRange(integer)
}

func isHTTPRedirectCall(frame helperFrame, call *ast.CallExpr) bool {
	if call == nil || len(call.Args) < 1 || !isGinResponseWriterExpr(frame, call.Args[0]) {
		return false
	}
	function := calledFuncObject(frame.decl.info, call.Fun)
	return function != nil && function.Pkg() != nil &&
		function.Pkg().Path() == "net/http" && function.Name() == "Redirect"
}

type responseHeaderSet map[string]facts.ResponseHeaderFact

type responseHeaderFlow struct {
	next       responseHeaderSet
	continues  bool
	returns    responseHeaderSet
	hasReturns bool
}

type responseHeaderCollector struct {
	analyzer    *Analyzer
	byStatus    map[uint16]responseHeaderSet
	stack       map[string]bool
	route       routes.Route
	diagnostics *diag.Accumulator
	// A helper reached from two call sites is walked twice, so an unresolved name is
	// reported once per source position rather than once per walk.
	reported map[token.Pos]bool
}

func (a *Analyzer) collectResponseHeadersByStatus(
	h handlerDecl,
	route routes.Route,
	diags *diag.Accumulator,
) map[uint16][]facts.ResponseHeaderFact {
	collector := responseHeaderCollector{
		analyzer:    a,
		byStatus:    map[uint16]responseHeaderSet{},
		stack:       map[string]bool{},
		route:       route,
		diagnostics: diags,
		reported:    map[token.Pos]bool{},
	}
	collector.analyzeFunction(
		helperFrame{decl: h, bindings: map[gotypes.Object]helperBinding{}},
		responseHeaderSet{},
		0,
	)
	out := make(map[uint16][]facts.ResponseHeaderFact, len(collector.byStatus))
	for status, byName := range collector.byStatus {
		headers := make([]facts.ResponseHeaderFact, 0, len(byName))
		for _, header := range byName {
			headers = append(headers, header)
		}
		sort.Slice(headers, func(i, j int) bool { return headers[i].Name < headers[j].Name })
		out[status] = headers
	}
	return out
}

func (c *responseHeaderCollector) analyzeFunction(
	frame helperFrame,
	inherited responseHeaderSet,
	depth int,
) responseHeaderSet {
	if frame.decl.decl == nil || frame.decl.decl.Body == nil || frame.decl.info == nil || depth >= maxContextHelperDepth {
		return cloneResponseHeaderSet(inherited)
	}
	key := frame.decl.identityKey()
	if c.stack[key] {
		return cloneResponseHeaderSet(inherited)
	}
	c.stack[key] = true
	defer delete(c.stack, key)
	flow := c.analyzeStatements(frame, frame.decl.decl.Body.List, inherited, depth)
	exits := responseHeaderSet{}
	if flow.continues {
		mergeResponseHeaderSets(exits, flow.next)
	}
	if flow.hasReturns {
		mergeResponseHeaderSets(exits, flow.returns)
	}
	return exits
}

func (c *responseHeaderCollector) analyzeStatements(
	frame helperFrame,
	statements []ast.Stmt,
	inherited responseHeaderSet,
	depth int,
) responseHeaderFlow {
	current := cloneResponseHeaderSet(inherited)
	flow := responseHeaderFlow{next: current, continues: true, returns: responseHeaderSet{}}
	for _, statement := range statements {
		if !flow.continues {
			break
		}
		step := c.analyzeStatement(frame, statement, current, depth)
		if step.hasReturns {
			mergeResponseHeaderSets(flow.returns, step.returns)
			flow.hasReturns = true
		}
		flow.continues = step.continues
		current = step.next
		flow.next = current
	}
	return flow
}

func (c *responseHeaderCollector) analyzeStatement(
	frame helperFrame,
	statement ast.Stmt,
	inherited responseHeaderSet,
	depth int,
) responseHeaderFlow {
	current := cloneResponseHeaderSet(inherited)
	flow := responseHeaderFlow{next: current, continues: true, returns: responseHeaderSet{}}
	switch stmt := statement.(type) {
	case *ast.BlockStmt:
		return c.analyzeStatements(frame, stmt.List, current, depth)
	case *ast.ReturnStmt:
		for _, result := range stmt.Results {
			c.analyzeNodeCalls(frame, result, current, depth)
		}
		flow.continues = false
		flow.returns = current
		flow.hasReturns = true
		return flow
	case *ast.IfStmt:
		if stmt.Init != nil {
			c.analyzeNodeCalls(frame, stmt.Init, current, depth)
		}
		c.analyzeNodeCalls(frame, stmt.Cond, current, depth)
		body := c.analyzeStatements(frame, stmt.Body.List, current, depth)
		other := responseHeaderFlow{
			next:      cloneResponseHeaderSet(current),
			continues: true,
			returns:   responseHeaderSet{},
		}
		if stmt.Else != nil {
			other = c.analyzeElse(frame, stmt.Else, current, depth)
		}
		flow.next = responseHeaderSet{}
		flow.continues = body.continues || other.continues
		if body.continues {
			mergeResponseHeaderSets(flow.next, body.next)
		}
		if other.continues {
			mergeResponseHeaderSets(flow.next, other.next)
		}
		flow.returns = responseHeaderSet{}
		flow.hasReturns = body.hasReturns || other.hasReturns
		if body.hasReturns {
			mergeResponseHeaderSets(flow.returns, body.returns)
		}
		if other.hasReturns {
			mergeResponseHeaderSets(flow.returns, other.returns)
		}
		return flow
	case *ast.ForStmt:
		if stmt.Init != nil {
			c.analyzeNodeCalls(frame, stmt.Init, current, depth)
		}
		if stmt.Cond != nil {
			c.analyzeNodeCalls(frame, stmt.Cond, current, depth)
		}
		body := c.analyzeStatements(frame, stmt.Body.List, current, depth)
		if stmt.Post != nil && body.continues {
			c.analyzeNodeCalls(frame, stmt.Post, body.next, depth)
		}
		if body.continues {
			mergeResponseHeaderSets(current, body.next)
		}
		flow.next = current
		flow.returns = body.returns
		flow.hasReturns = body.hasReturns
		return flow
	case *ast.RangeStmt:
		c.analyzeNodeCalls(frame, stmt.X, current, depth)
		body := c.analyzeStatements(frame, stmt.Body.List, current, depth)
		if body.continues {
			mergeResponseHeaderSets(current, body.next)
		}
		flow.next = current
		flow.returns = body.returns
		flow.hasReturns = body.hasReturns
		return flow
	case *ast.SwitchStmt:
		if stmt.Init != nil {
			c.analyzeNodeCalls(frame, stmt.Init, current, depth)
		}
		if stmt.Tag != nil {
			c.analyzeNodeCalls(frame, stmt.Tag, current, depth)
		}
		return c.analyzeCaseClauses(frame, stmt.Body.List, current, depth)
	case *ast.TypeSwitchStmt:
		if stmt.Init != nil {
			c.analyzeNodeCalls(frame, stmt.Init, current, depth)
		}
		if stmt.Assign != nil {
			c.analyzeNodeCalls(frame, stmt.Assign, current, depth)
		}
		return c.analyzeCaseClauses(frame, stmt.Body.List, current, depth)
	default:
		c.analyzeNodeCalls(frame, statement, current, depth)
		return flow
	}
}

func (c *responseHeaderCollector) analyzeElse(
	frame helperFrame,
	node ast.Stmt,
	inherited responseHeaderSet,
	depth int,
) responseHeaderFlow {
	if block, ok := node.(*ast.BlockStmt); ok {
		return c.analyzeStatements(frame, block.List, inherited, depth)
	}
	return c.analyzeStatement(frame, node, inherited, depth)
}

func (c *responseHeaderCollector) analyzeCaseClauses(
	frame helperFrame,
	clauses []ast.Stmt,
	inherited responseHeaderSet,
	depth int,
) responseHeaderFlow {
	flow := responseHeaderFlow{next: responseHeaderSet{}, returns: responseHeaderSet{}}
	hasDefault := false
	for _, statement := range clauses {
		clause, ok := statement.(*ast.CaseClause)
		if !ok {
			continue
		}
		if len(clause.List) == 0 {
			hasDefault = true
		}
		for _, expression := range clause.List {
			c.analyzeNodeCalls(frame, expression, inherited, depth)
		}
		branch := c.analyzeStatements(frame, clause.Body, inherited, depth)
		if branch.continues {
			flow.continues = true
			mergeResponseHeaderSets(flow.next, branch.next)
		}
		if branch.hasReturns {
			flow.hasReturns = true
			mergeResponseHeaderSets(flow.returns, branch.returns)
		}
	}
	if !hasDefault {
		flow.continues = true
		mergeResponseHeaderSets(flow.next, inherited)
	}
	return flow
}

func (c *responseHeaderCollector) analyzeNodeCalls(
	frame helperFrame,
	node ast.Node,
	headers responseHeaderSet,
	depth int,
) {
	if node == nil {
		return
	}
	ast.Inspect(node, func(child ast.Node) bool {
		call, ok := child.(*ast.CallExpr)
		if !ok {
			return true
		}
		name, recvPkg, ginCall := routes.GinMethod(frame.decl.info, call)
		if ginCall && recvPkg == routes.GinPkgPath && isRoutedGinContextCall(frame, call) {
			switch name {
			case "Header":
				if header, ok := frameCallStringArg(frame, call, 0); ok {
					addResponseHeader(headers, header)
				} else {
					c.reportUnresolvedHeaderName(frame, call.Pos(), "Header")
				}
				return true
			case "SetCookie", "SetCookieData":
				addResponseHeader(headers, "Set-Cookie")
				return true
			}
			c.recordGinResponse(frame, call, name, headers)
			return true
		}
		if isHTTPSetCookieCall(frame, call) {
			addResponseHeader(headers, "Set-Cookie")
			return true
		}
		if isGinResponseWriterCall(frame, call, "WriteHeader") {
			if status, ok := responseStatusInFrame(frame, call, 0); ok {
				c.record(status, cloneResponseHeaderSet(headers))
			}
			return true
		}
		if isHTTPRedirectCall(frame, call) {
			if status, ok := responseStatusInFrame(frame, call, 3); ok && status >= 300 && status < 400 {
				responseHeaders := cloneResponseHeaderSet(headers)
				addResponseHeader(responseHeaders, "Location")
				c.record(status, responseHeaders)
			}
			return true
		}
		if responseHeaderMutation(frame, call) {
			if header, ok := frameCallStringArg(frame, call, 0); ok {
				addResponseHeader(headers, header)
			} else {
				c.reportUnresolvedHeaderName(frame, call.Pos(), selectorName(call.Fun))
			}
			return true
		}
		fn := calledFuncObject(frame.decl.info, call.Fun)
		callee, ok := c.analyzer.moduleOwnedCallee(fn)
		if !ok || !frameCallPassesResponseContext(frame, call) {
			return true
		}
		next := helperFrame{decl: callee, bindings: helperCallBindings(frame, call, fn)}
		mergeResponseHeaderSets(headers, c.analyzeFunction(next, headers, depth+1))
		return true
	})
}

func (c *responseHeaderCollector) recordGinResponse(
	frame helperFrame,
	call *ast.CallExpr,
	name string,
	headers responseHeaderSet,
) {
	status := uint16(0)
	ok := false
	switch name {
	case "JSON", "AbortWithStatusJSON", "AbortWithStatusPureJSON", "IndentedJSON", "PureJSON", "AsciiJSON",
		"String", "HTML", "SecureJSON", "JSONP", "XML", "YAML", "TOML", "ProtoBuf", "BSON",
		"Status", "AbortWithStatus", "AbortWithError", "Data", "DataFromReader", "Redirect":
		status, ok = responseStatusInFrame(frame, call, 0)
	case "File", "FileFromFS", "FileAttachment", "SSEvent":
		status, ok = 200, true
	case "Stream":
		status, ok = 200, streamCallContainsSSEvent(frame, call)
	}
	if !ok {
		return
	}
	responseHeaders := cloneResponseHeaderSet(headers)
	switch name {
	case "Redirect":
		if status < 300 || status >= 400 {
			return
		}
		addResponseHeader(responseHeaders, "Location")
	case "Data", "File", "FileFromFS":
		addResponseHeader(responseHeaders, "Content-Type")
	case "FileAttachment":
		addResponseHeader(responseHeaders, "Content-Type")
		addResponseHeader(responseHeaders, "Content-Disposition")
	case "DataFromReader":
		addResponseHeader(responseHeaders, "Content-Type")
		if len(call.Args) > 1 && nonNegativeIntegerConstant(frame.decl.info, call.Args[1]) {
			addResponseHeader(responseHeaders, "Content-Length")
		}
		if len(call.Args) > 4 {
			extra, resolved := stringMapLiteralKeys(frame, call.Args[4])
			for _, header := range extra {
				addResponseHeader(responseHeaders, header)
			}
			if !resolved {
				c.reportUnresolvedHeaderName(frame, call.Args[4].Pos(), "DataFromReader")
			}
		}
	}
	c.record(status, responseHeaders)
}

// reportUnresolvedHeaderName records a response header write whose name is not a
// constant. The header is dropped rather than guessed (rule 3), so the omission
// has to be visible or the generated contract silently loses it.
func (c *responseHeaderCollector) reportUnresolvedHeaderName(
	frame helperFrame,
	pos token.Pos,
	subject string,
) {
	if c.diagnostics == nil || c.reported[pos] {
		return
	}
	c.reported[pos] = true
	file, line := positionOf(frame.decl.fset, pos)
	c.diagnostics.ResponseHeaderUnresolved(
		c.route.Method,
		untypedRouteLabel(c.route),
		subject+" writes a response header under a name that is not a constant",
		file,
		line,
	)
}

func (c *responseHeaderCollector) record(status uint16, headers responseHeaderSet) {
	if len(headers) == 0 {
		return
	}
	if c.byStatus[status] == nil {
		c.byStatus[status] = responseHeaderSet{}
	}
	mergeResponseHeaderSets(c.byStatus[status], headers)
}

func responseStatusInFrame(frame helperFrame, call *ast.CallExpr, index int) (uint16, bool) {
	if call == nil || index >= len(call.Args) {
		return 0, false
	}
	if status, ok := statusOf(frame.decl.info, call.Args[index]); ok {
		return status, true
	}
	return statusFromLiteral(frameLiteralValue(frame, call.Args[index]))
}

func addResponseHeader(headers responseHeaderSet, name string) {
	if name == "" {
		return
	}
	schema := facts.PrimitiveType(facts.StringPrim())
	if strings.EqualFold(name, "Content-Length") {
		schema = facts.PrimitiveType(facts.IntPrim(64, false))
	}
	headers[strings.ToLower(name)] = facts.ResponseHeaderFact{Name: name, Schema: schema}
}

func cloneResponseHeaderSet(headers responseHeaderSet) responseHeaderSet {
	clone := make(responseHeaderSet, len(headers))
	mergeResponseHeaderSets(clone, headers)
	return clone
}

func mergeResponseHeaderSets(target, source responseHeaderSet) {
	for name, header := range source {
		target[name] = header
	}
}

func nonNegativeIntegerConstant(info *gotypes.Info, expr ast.Expr) bool {
	value, ok := info.Types[expr]
	if !ok || value.Value == nil || value.Value.Kind() != constant.Int {
		return false
	}
	integer, exact := constant.Int64Val(value.Value)
	return exact && integer >= 0
}

// stringMapLiteralKeys reads the keys of a literal string map. The second result
// reports whether the whole map was readable: an explicit nil states "no extra
// headers", a literal whose keys evaluate to constants states exactly those, and
// anything else is a name typed source cannot state.
//
// Keys go through the frame's constant evaluator rather than a literal-only read,
// so a named constant is as statically known as the string it was declared from.
func stringMapLiteralKeys(frame helperFrame, expr ast.Expr) ([]string, bool) {
	if isNilIdent(expr) {
		return nil, true
	}
	literal, ok := expr.(*ast.CompositeLit)
	if !ok {
		return nil, false
	}
	keys := make([]string, 0, len(literal.Elts))
	resolved := true
	for _, element := range literal.Elts {
		pair, ok := element.(*ast.KeyValueExpr)
		if !ok {
			resolved = false
			continue
		}
		if key, ok := frameStringValue(frame, pair.Key); ok {
			keys = append(keys, key)
		} else {
			resolved = false
		}
	}
	return keys, resolved
}

// responseHeaderMutation reports whether call writes a header on the map the
// response is actually sent with.
//
// The receiver's type is a necessary condition, never a sufficient one:
// `c.Request.Header` and a local `http.Header` have exactly the same type as
// `c.Writer.Header()`, so classifying by type alone states inbound and scratch
// headers as part of the outbound contract. The map has to be provably the
// writer's own.
func responseHeaderMutation(frame helperFrame, call *ast.CallExpr) bool {
	selector, ok := call.Fun.(*ast.SelectorExpr)
	if !ok || selector.Sel == nil || (selector.Sel.Name != "Set" && selector.Sel.Name != "Add") {
		return false
	}
	if !isNamedType(frameTypeOf(frame, selector.X), "net/http", "Header") {
		return false
	}
	return responseWriterHeaderExpr(frame, selector.X)
}

// responseWriterHeaderExpr reports whether expr is a response writer's own header
// map: `<writer>.Header()` directly, or a local that provably holds one.
func responseWriterHeaderExpr(frame helperFrame, expr ast.Expr) bool {
	return ginResponseWriterHeader.proves(frame, expr)
}

func isResponseWriterHeaderCall(frame helperFrame, call *ast.CallExpr) bool {
	selector, ok := call.Fun.(*ast.SelectorExpr)
	if !ok || selector.Sel == nil || selector.Sel.Name != "Header" || len(call.Args) != 0 {
		return false
	}
	return isResponseWriterType(frameTypeOf(frame, selector.X)) &&
		isGinResponseWriterExpr(frame, selector.X)
}

// isResponseWriterType states the necessary condition every writer check shares:
// the receiver is a response writer at all. It is never sufficient on its own,
// which is exactly what isGinResponseWriterExpr adds.
func isResponseWriterType(t gotypes.Type) bool {
	return isNamedType(t, "net/http", "ResponseWriter") ||
		isNamedType(t, routes.GinPkgPath, "ResponseWriter")
}

// valueProvenance proves that an expression denotes one specific value the routed
// operation owns. Three values are tracked — the routed Gin context, its response
// writer, and that writer's own header map — and all need the same answer to the same Go
// question: does this local provably hold it? Deriving that twice is how one
// spelling ends up recognized in one place and dropped in the other, so the
// dataflow lives here once and each value states only what makes it that value.
type valueProvenance struct {
	// root reports whether expr denotes the value without following any local. It
	// never sees a bare identifier; proves handles those.
	root func(frame helperFrame, expr ast.Expr) bool
	// carries reports whether a type could hold the value at all. It is a filter that
	// keeps the body walk off unrelated identifiers; it never proves anything.
	carries func(gotypes.Type) bool
	// bound reports whether a caller bound this parameter to the value.
	bound func(helperBinding) bool
	// initial reports whether an unbound parameter begins with the value. Only the
	// routed handler's own Gin-context parameter has such an initial value.
	initial func(frame helperFrame, object gotypes.Object) bool
}

func (p valueProvenance) proves(frame helperFrame, expr ast.Expr) bool {
	return p.provesWith(frame, expr, nil, nil)
}

// provesWith carries the function's immutable assignment map once resolved, so an
// alias chain resolves without rebuilding it at every hop. visiting is allocated
// lazily only when an alias chain recurses through local assignments.
func (p valueProvenance) provesWith(
	frame helperFrame,
	expr ast.Expr,
	locals *assignedLocals,
	visiting map[gotypes.Object]bool,
) bool {
	if paren, ok := expr.(*ast.ParenExpr); ok {
		return p.provesWith(frame, paren.X, locals, visiting)
	}
	ident, ok := expr.(*ast.Ident)
	if !ok {
		return expr != nil && p.root(frame, expr)
	}
	if frame.decl.info == nil {
		return false
	}
	object := frame.decl.info.ObjectOf(ident)
	// The type is a filter, never the answer: it keeps the body walk below off the
	// identifiers that cannot hold the value, and provenance still decides.
	if object == nil || !p.carries(frameTypeOf(frame, ident)) {
		return false
	}
	if locals == nil {
		locals = assignedLocalsOf(frame)
	}
	initiallyProven := p.initial != nil && p.initial(frame, object)
	if binding, exists := frame.bindings[object]; exists {
		// The argument is the parameter's initial value. It must hold the proved
		// value, and every assignment inside the helper must keep holding it.
		if !p.bound(binding) {
			return false
		}
		initiallyProven = true
	}
	return p.provesAssignedValue(frame, object, locals, visiting, initiallyProven)
}

// provesAssignedValue reports whether object provably holds the value: its initial
// value is proved by the caller, or it has at least one assignment; every assignment
// holds the value; and the chain that establishes it is acyclic.
//
// Requiring every assignment is what makes an alias safe to follow. `v := w` inherits
// w's answer, so it inherits w's disqualification too: one assignment this analysis
// cannot read as the value drops the local and every alias reading from it. The cost
// of dropping one is a fact gnr8 does not state, while the cost of keeping one is a
// fact attributed to an operation that never had it.
func (p valueProvenance) provesAssignedValue(
	frame helperFrame,
	object gotypes.Object,
	locals *assignedLocals,
	visiting map[gotypes.Object]bool,
	initiallyProven bool,
) bool {
	values := locals.values[object]
	if locals.rebound[object] || (!initiallyProven && len(values) == 0) || visiting[object] {
		return false
	}
	if len(values) == 0 {
		return true
	}
	if visiting == nil {
		visiting = make(map[gotypes.Object]bool, 4)
	}
	visiting[object] = true
	defer delete(visiting, object)
	for _, value := range values {
		if !p.provesWith(frame, value, locals, visiting) {
			return false
		}
	}
	return true
}

// assignedLocals is one function's immutable assignment map, read for whichever
// value is being proved. values holds paired assignments and declaration
// initializers for locals or parameters; rebound marks an assignment this analysis
// cannot pair with a value (`w, err := f()`, a range assignment, an
// increment/decrement, or an address escape), which can never prove anything.
type assignedLocals struct {
	values  map[gotypes.Object][]ast.Expr
	rebound map[gotypes.Object]bool
}

func assignedLocalsOf(frame helperFrame) *assignedLocals {
	if cell := frame.decl.localsCell; cell != nil {
		if !cell.computed {
			cell.locals = computeAssignedLocals(frame.decl)
			cell.computed = true
		}
		return cell.locals
	}
	return computeAssignedLocals(frame.decl)
}

func computeAssignedLocals(decl handlerDecl) *assignedLocals {
	locals := &assignedLocals{
		values:  map[gotypes.Object][]ast.Expr{},
		rebound: map[gotypes.Object]bool{},
	}
	if decl.decl == nil || decl.decl.Body == nil || decl.info == nil {
		return locals
	}
	record := func(target ast.Expr, value ast.Expr, resolved bool) {
		for {
			paren, ok := target.(*ast.ParenExpr)
			if !ok {
				break
			}
			target = paren.X
		}
		ident, ok := target.(*ast.Ident)
		if !ok || ident.Name == "_" {
			return
		}
		object := decl.info.ObjectOf(ident)
		if object == nil {
			return
		}
		if !resolved {
			locals.rebound[object] = true
			return
		}
		locals.values[object] = append(locals.values[object], value)
	}
	ast.Inspect(decl.decl.Body, func(node ast.Node) bool {
		switch statement := node.(type) {
		case *ast.AssignStmt:
			paired := len(statement.Lhs) == len(statement.Rhs)
			for index, target := range statement.Lhs {
				if paired {
					record(target, statement.Rhs[index], true)
				} else {
					record(target, nil, false)
				}
			}
		case *ast.ValueSpec:
			if len(statement.Values) == 0 {
				return true
			}
			paired := len(statement.Names) == len(statement.Values)
			for index, name := range statement.Names {
				if paired {
					record(name, statement.Values[index], true)
				} else {
					record(name, nil, false)
				}
			}
		case *ast.RangeStmt:
			// Range values are selected at runtime, so assigning one to a
			// writer/header local cannot prove the operation-owned value.
			if statement.Key != nil {
				record(statement.Key, nil, false)
			}
			if statement.Value != nil {
				record(statement.Value, nil, false)
			}
		case *ast.IncDecStmt:
			record(statement.X, nil, false)
		case *ast.UnaryExpr:
			// Once a local's address escapes, another call or closure may replace
			// it without an assignment that is visible in this function.
			if statement.Op == token.AND {
				record(statement.X, nil, false)
			}
		}
		return true
	})
	return locals
}

// ginResponseWriter is the routed Gin context's own response writer: `c.Writer`
// itself, a parameter a caller bound to it, or a local holding one. An unrelated
// `http.ResponseWriter` says nothing about this operation, so provenance is proved
// rather than assumed from the type.
var ginResponseWriter = valueProvenance{
	root: func(frame helperFrame, expr ast.Expr) bool {
		selector, ok := expr.(*ast.SelectorExpr)
		return ok && selector.Sel != nil && selector.Sel.Name == "Writer" &&
			isRoutedGinContextExpr(frame, selector.X)
	},
	carries: isResponseWriterType,
	bound:   func(binding helperBinding) bool { return binding.responseWriter },
}

// ginResponseWriterHeader is that writer's own header map. `c.Request.Header` and a
// scratch `http.Header` have the same type, so the map has to be provably the
// writer's. No caller binds a header map to a parameter, so no binding proves one.
var ginResponseWriterHeader = valueProvenance{
	root: func(frame helperFrame, expr ast.Expr) bool {
		call, ok := expr.(*ast.CallExpr)
		return ok && isResponseWriterHeaderCall(frame, call)
	},
	carries: func(t gotypes.Type) bool { return isNamedType(t, "net/http", "Header") },
	bound:   func(helperBinding) bool { return false },
}

// routedGinContext is the context value supplied to the registered handler. A
// second value of the same *gin.Context type is unrelated to the operation, just
// as a second http.ResponseWriter is. Helpers inherit this value only through a
// proved call argument, and reassignments obey the same all-assignments rule as
// writer and header aliases.
var routedGinContext = valueProvenance{
	root:    func(helperFrame, ast.Expr) bool { return false },
	carries: isGinContextType,
	bound:   func(binding helperBinding) bool { return binding.ginContext },
	initial: func(frame helperFrame, object gotypes.Object) bool {
		if len(frame.bindings) != 0 || frame.decl.decl == nil || frame.decl.decl.Type == nil || frame.decl.info == nil {
			return false
		}
		params := frame.decl.decl.Type.Params
		if params == nil {
			return false
		}
		for _, field := range params.List {
			for _, name := range field.Names {
				if frame.decl.info.ObjectOf(name) == object {
					return isGinContextType(object.Type())
				}
			}
		}
		return false
	},
}

func isRoutedGinContextExpr(frame helperFrame, expr ast.Expr) bool {
	return routedGinContext.proves(frame, expr)
}

func isRoutedGinContextCall(frame helperFrame, call *ast.CallExpr) bool {
	selector, ok := call.Fun.(*ast.SelectorExpr)
	return ok && isRoutedGinContextExpr(frame, selector.X)
}

func isGinResponseWriterExpr(frame helperFrame, expr ast.Expr) bool {
	return ginResponseWriter.proves(frame, expr)
}

var routedRequestBody = valueProvenance{
	root: func(frame helperFrame, expr ast.Expr) bool {
		body, ok := expr.(*ast.SelectorExpr)
		if !ok || body.Sel == nil || body.Sel.Name != "Body" {
			return false
		}
		request, ok := body.X.(*ast.SelectorExpr)
		return ok && request.Sel != nil && request.Sel.Name == "Request" &&
			isRoutedGinContextExpr(frame, request.X)
	},
	// Provenance, not the exact interface, is the deciding fact: an io.Reader
	// parameter and net/http's io.ReadCloser both carry the same routed body
	// through a wrapper, so neither one may be demanded. What every carrier does
	// share is that `c.Request.Body` is assignable to it, and an io.ReadCloser is
	// only assignable to an interface — which is the filter this needs, and which
	// keeps the assignment walk off every unrelated identifier in the body.
	carries: func(t gotypes.Type) bool {
		if t == nil {
			return false
		}
		_, ok := gotypes.Unalias(t).Underlying().(*gotypes.Interface)
		return ok
	},
	bound: func(binding helperBinding) bool { return binding.requestBody },
}

func isRoutedRequestBodyExpr(frame helperFrame, expr ast.Expr) bool {
	return routedRequestBody.proves(frame, expr)
}

var routedJSONDecoder = valueProvenance{
	root: func(frame helperFrame, expr ast.Expr) bool {
		call, ok := expr.(*ast.CallExpr)
		if !ok || len(call.Args) != 1 || !isRoutedRequestBodyExpr(frame, call.Args[0]) {
			return false
		}
		function := calledFuncObject(frame.decl.info, call.Fun)
		return function != nil && function.Pkg() != nil &&
			function.Pkg().Path() == "encoding/json" && function.Name() == "NewDecoder"
	},
	carries: func(t gotypes.Type) bool {
		if pointer, ok := gotypes.Unalias(t).(*gotypes.Pointer); ok {
			t = pointer.Elem()
		}
		return isNamedType(t, "encoding/json", "Decoder")
	},
	bound: func(binding helperBinding) bool { return binding.jsonDecoder },
}

func isRoutedJSONDecoderExpr(frame helperFrame, expr ast.Expr) bool {
	return routedJSONDecoder.proves(frame, expr)
}

func isGinResponseWriterCall(frame helperFrame, call *ast.CallExpr, method string) bool {
	selector, ok := call.Fun.(*ast.SelectorExpr)
	if !ok || selector.Sel == nil || selector.Sel.Name != method {
		return false
	}
	return isResponseWriterType(frameTypeOf(frame, selector.X)) &&
		isGinResponseWriterExpr(frame, selector.X)
}

func isHTTPSetCookieCall(frame helperFrame, call *ast.CallExpr) bool {
	if call == nil || len(call.Args) < 2 || !isGinResponseWriterExpr(frame, call.Args[0]) {
		return false
	}
	function := calledFuncObject(frame.decl.info, call.Fun)
	return function != nil && function.Pkg() != nil &&
		function.Pkg().Path() == "net/http" && function.Name() == "SetCookie"
}

func frameCallPassesResponseContext(frame helperFrame, call *ast.CallExpr) bool {
	if frameCallPassesGinContext(frame, call) {
		return true
	}
	for _, argument := range call.Args {
		if isGinResponseWriterExpr(frame, argument) {
			return true
		}
	}
	return false
}

func (a *Analyzer) addResponse(
	cf *CodeFacts,
	seenStatus map[uint16]bool,
	provisionalStatus map[uint16]bool,
	response facts.ResponseFact,
	provisional bool,
) {
	response = responsePermittedByStatus(response)
	if seenStatus[response.Status] {
		if provisionalStatus[response.Status] && !provisional {
			for i := range cf.Responses {
				if cf.Responses[i].Status == response.Status {
					cf.Responses[i] = response
					break
				}
			}
			provisionalStatus[response.Status] = false
		}
		return
	}
	seenStatus[response.Status] = true
	provisionalStatus[response.Status] = provisional
	cf.Responses = append(cf.Responses, response)
}

func (a *Analyzer) addJSONResponse(
	cf *CodeFacts,
	seenStatus map[uint16]bool,
	provisionalStatus map[uint16]bool,
	response facts.ResponseFact,
	route routes.Route,
	diags *diag.Accumulator,
	file string,
	line uint32,
) {
	response = responsePermittedByStatus(response)
	if !seenStatus[response.Status] {
		a.addResponse(cf, seenStatus, provisionalStatus, response, false)
		return
	}
	idx := responseIndex(cf.Responses, response.Status)
	if idx < 0 {
		return
	}
	if provisionalStatus[response.Status] {
		cf.Responses[idx] = response
		provisionalStatus[response.Status] = false
		return
	}
	if response.Status < 200 || response.Status > 299 {
		return
	}
	existing := cf.Responses[idx]
	existingPriority := successResponsePriority(existing)
	newPriority := successResponsePriority(response)
	switch {
	case newPriority > existingPriority:
		cf.Responses[idx] = response
	case newPriority == existingPriority && newPriority >= 3 && response.Body != nil && existing.Body != nil && response.Body.RefID != existing.Body.RefID:
		if diags != nil {
			diags.ResponseSchemaUnresolved(route.Method, untypedRouteLabel(route), route.Handler, "conflicting typed success responses for "+route.Handler+" status "+strconv.FormatUint(uint64(response.Status), 10)+"; keeping first response body "+existing.Body.RefID+" (GO-05)", file, line)
		}
	}
}

// responsePermittedByStatus mirrors the HTTP rule Gin applies before invoking a
// renderer. Informational, 204, and 304 responses never carry a message body, so
// a JSON/XML/binary argument at one of those statuses is not a body contract.
func responsePermittedByStatus(response facts.ResponseFact) facts.ResponseFact {
	status := response.Status
	if (status >= 100 && status < 200) || status == http.StatusNoContent || status == http.StatusNotModified {
		response.Body = nil
		response.BodyKind = ""
		response.ContentType = ""
		response.ContentTypes = nil
	}
	return response
}

func responseIndex(responses []facts.ResponseFact, status uint16) int {
	for i := range responses {
		if responses[i].Status == status {
			return i
		}
	}
	return -1
}

func successResponsePriority(response facts.ResponseFact) int {
	if response.Body == nil {
		return 0
	}
	if isErrorishRef(response.Body.RefID) {
		return 1
	}
	if strings.HasPrefix(response.Body.RefID, "__synthetic.") {
		return 2
	}
	return 3
}

func isErrorishRef(ref string) bool {
	parts := strings.Split(ref, ".")
	name := strings.ToLower(parts[len(parts)-1])
	return strings.Contains(name, "error") || strings.Contains(name, "problem") || strings.Contains(name, "failure")
}

func responseContentType(contentType string) string {
	if contentType == "" {
		return "application/octet-stream"
	}
	return contentType
}

func responseContentTypes(contentType string) []string {
	if contentType == "" {
		return nil
	}
	return []string{contentType}
}

func (a *Analyzer) stringValueOf(h handlerDecl, expr ast.Expr) (string, bool) {
	return a.stringValueOfSeen(h, expr, map[string]bool{})
}

func (a *Analyzer) stringValueInFrame(frame helperFrame, expr ast.Expr) (string, bool) {
	if value, ok := frameStringValue(frame, expr); ok {
		return value, true
	}
	return a.stringValueOf(frame.decl, expr)
}

func (a *Analyzer) callStringArg(h handlerDecl, call *ast.CallExpr, index int) (string, bool) {
	if call == nil || index < 0 || index >= len(call.Args) {
		return "", false
	}
	return a.stringValueOf(h, call.Args[index])
}

func (a *Analyzer) stringValueOfSeen(h handlerDecl, expr ast.Expr, seen map[string]bool) (string, bool) {
	if lit, ok := expr.(*ast.BasicLit); ok && lit.Kind == token.STRING {
		value, err := strconv.Unquote(lit.Value)
		if err == nil {
			return value, true
		}
		return strings.Trim(lit.Value, "`\""), true
	}
	if tv, ok := h.info.Types[expr]; ok && tv.Value != nil && tv.Value.Kind() == constant.String {
		return constant.StringVal(tv.Value), true
	}
	if ident := leafIdent(expr); ident != nil {
		if c, ok := h.info.ObjectOf(ident).(*gotypes.Const); ok && c.Val() != nil && c.Val().Kind() == constant.String {
			return constant.StringVal(c.Val()), true
		}
	}
	call, ok := expr.(*ast.CallExpr)
	if !ok || len(call.Args) != 0 {
		return "", false
	}
	if _, ok := call.Fun.(*ast.Ident); !ok {
		return "", false
	}
	fn := calledFuncObject(h.info, call.Fun)
	callee, ok := a.moduleOwnedCallee(fn)
	if !ok {
		return "", false
	}
	key := funcObjectKey(fn)
	if key == "" || seen[key] {
		return "", false
	}
	seen[key] = true
	if len(callee.decl.Body.List) != 1 {
		return "", false
	}
	ret, ok := callee.decl.Body.List[0].(*ast.ReturnStmt)
	if !ok || len(ret.Results) != 1 {
		return "", false
	}
	return a.stringValueOfSeen(callee, ret.Results[0], seen)
}

func calledFuncObject(info *gotypes.Info, fun ast.Expr) *gotypes.Func {
	if info == nil {
		return nil
	}
	switch f := fun.(type) {
	case *ast.IndexExpr:
		return calledFuncObject(info, f.X)
	case *ast.IndexListExpr:
		return calledFuncObject(info, f.X)
	case *ast.Ident:
		fn, _ := info.ObjectOf(f).(*gotypes.Func)
		return fn
	case *ast.SelectorExpr:
		if sel := info.Selections[f]; sel != nil {
			fn, _ := sel.Obj().(*gotypes.Func)
			return fn
		}
		fn, _ := info.ObjectOf(f.Sel).(*gotypes.Func)
		return fn
	default:
		return nil
	}
}

func (a *Analyzer) nativeRequestBodies(frame helperFrame, handler string) nativeBodyAnalysis {
	analysis := nativeBodyAnalysis{resolved: map[token.Pos]bool{}}
	a.analyzeNativeBodyFrame(
		frame,
		handler,
		0,
		map[string]bool{},
		nil,
		nil,
		nil,
		&analysis,
	)
	return analysis
}

func (a *Analyzer) analyzeNativeBodyFrame(
	frame helperFrame,
	handler string,
	depth int,
	stack map[string]bool,
	inheritedRaw map[gotypes.Object][]rawBodyRead,
	inheritedDecoders map[token.Pos]bool,
	inheritedMediaTypes []string,
	analysis *nativeBodyAnalysis,
) {
	h := frame.decl
	if analysis == nil || h.decl == nil || h.decl.Body == nil || h.info == nil || depth > maxContextHelperDepth {
		return
	}
	rawValues := rawBodyValues(frame, inheritedRaw, analysis)
	decoderReads := recordJSONDecoderReads(frame, analysis)
	// A decoder built here can be decoded in a helper the caller hands it to, so
	// the reads a decode in this frame answers for include the ones it inherited.
	pendingDecoders := map[token.Pos]bool{}
	for pos := range inheritedDecoders {
		pendingDecoders[pos] = true
	}
	for pos := range decoderReads {
		pendingDecoders[pos] = true
	}
	// The media types in force at a call are read only by the calls that carry a
	// body fact, and reading them walks the whole function. Deriving that for
	// every call in the body — nearly all of which state nothing about the request
	// — makes analysis quadratic in handler size, so both the per-frame content-
	// type locals and the per-call answer are derived on first demand.
	var contentTypeVars map[gotypes.Object]bool
	contentTypeVarsRead := false
	mediaTypesAt := func(call *ast.CallExpr) []string {
		if !contentTypeVarsRead {
			contentTypeVars = requestContentTypeVars(frame)
			contentTypeVarsRead = true
		}
		return staticRequestMediaTypesAt(frame, call, contentTypeVars, inheritedMediaTypes)
	}

	ast.Inspect(h.decl.Body, func(node ast.Node) bool {
		if _, ok := node.(*ast.FuncLit); ok {
			return false
		}
		call, ok := node.(*ast.CallExpr)
		if !ok {
			return true
		}
		function := calledFuncObject(h.info, call.Fun)
		if isJSONDecoderDecodeCall(frame, call, function) {
			for pos := range pendingDecoders {
				analysis.resolved[pos] = true
			}
			if ref, ok := a.namedRequestTypeRef(frame, call.Args[0]); ok {
				analysis.evidence = append(analysis.evidence, requestBodyEvidence{
					ref:          ref,
					contentTypes: mergeUniqueStrings([]string{"application/json"}, mediaTypesAt(call)),
					subject:      "encoding/json.Decoder.Decode",
					fset:         h.fset,
					pos:          call.Pos(),
				})
			} else {
				file, line := positionOf(h.fset, call.Pos())
				analysis.issues = append(analysis.issues, rawBodyRead{
					subject: "encoding/json.Decoder.Decode",
					file:    file,
					line:    line,
					pos:     call.Pos(),
					reason:  "JSON decoder target does not resolve to a named schema",
				})
			}
			return true
		}
		if isEncodingJSONCall(function, "Unmarshal") && len(call.Args) >= 2 {
			sources := rawSourcesForExpr(frame, call.Args[0], rawValues)
			if len(sources) == 0 {
				return true
			}
			if ref, ok := a.namedRequestTypeRef(frame, call.Args[1]); ok {
				for _, source := range sources {
					analysis.resolved[source.pos] = true
				}
				analysis.evidence = append(analysis.evidence, requestBodyEvidence{
					ref:          ref,
					contentTypes: mergeUniqueStrings([]string{"application/json"}, mediaTypesAt(call)),
					subject:      "encoding/json.Unmarshal",
					fset:         h.fset,
					pos:          call.Pos(),
				})
			} else {
				for _, source := range sources {
					analysis.resolved[source.pos] = true
				}
				file, line := positionOf(h.fset, call.Pos())
				analysis.issues = append(analysis.issues, rawBodyRead{
					subject: "encoding/json.Unmarshal",
					file:    file,
					line:    line,
					pos:     call.Pos(),
					reason:  "JSON unmarshal target does not resolve to a named schema",
				})
			}
			return true
		}

		callee, hasCallee := a.moduleOwnedCallee(function)
		childRaw := rawBindingsForHelperCall(frame, call, function, rawValues)
		passesDecoder := frameCallPassesJSONDecoder(frame, call)
		if hasCallee && (frameCallPassesGinContext(frame, call) || frameCallPassesRequestBody(frame, call) ||
			passesDecoder || len(childRaw) > 0) {
			key := callee.identityKey()
			if !stack[key] {
				stack[key] = true
				beforeEvidence := len(analysis.evidence)
				beforeResolved := len(analysis.resolved)
				childDecoders := map[token.Pos]bool{}
				if passesDecoder {
					childDecoders = pendingDecoders
				}
				a.analyzeNativeBodyFrame(
					helperFrameForCall(frame, call, function, callee),
					handler,
					depth+1,
					stack,
					childRaw,
					childDecoders,
					mediaTypesAt(call),
					analysis,
				)
				delete(stack, key)
				if len(analysis.evidence) > beforeEvidence || len(analysis.resolved) > beforeResolved {
					for index := beforeEvidence; index < len(analysis.evidence); index++ {
						analysis.evidence[index].subject = selectorName(call.Fun)
						analysis.evidence[index].fset = h.fset
						analysis.evidence[index].pos = call.Pos()
					}
					return true
				}
			}
		}

		if hasCallee || function == nil || function.Pkg() == nil ||
			!moduleOwnsPackage(a.modulePrefix, function.Pkg().Path()) {
			return true
		}
		sources := rawSourcesPassedUnchanged(frame, call, rawValues)
		if len(sources) == 0 {
			return true
		}
		for _, source := range sources {
			analysis.resolved[source.pos] = true
		}
		mediaTypes := mediaTypesAt(call)
		id, name := syntheticRawRequestSchemaIdentity(handler)
		schema := facts.SchemaFact{
			ID:   id,
			Name: name,
			Body: facts.PrimitiveType(facts.BytesPrim()),
			Span: spanOf(h.fset, call.Pos()),
		}
		analysis.evidence = append(analysis.evidence, requestBodyEvidence{
			ref:          facts.TypeRef{RefID: id},
			schema:       &schema,
			contentTypes: mediaTypes,
			subject:      selectorName(call.Fun),
			fset:         h.fset,
			pos:          call.Pos(),
		})
		if len(mediaTypes) == 0 {
			file, line := positionOf(h.fset, call.Pos())
			analysis.issues = append(analysis.issues, rawBodyRead{
				subject: selectorName(call.Fun),
				file:    file,
				line:    line,
				pos:     call.Pos(),
				reason:  "raw binary body type is known, but its media type is not statically established",
			})
		}
		return true
	})
}

func (a *Analyzer) namedRequestTypeRef(frame helperFrame, expr ast.Expr) (facts.TypeRef, bool) {
	t := frameTypeOf(frame, expr)
	if pointer, ok := gotypes.Unalias(t).(*gotypes.Pointer); ok {
		t = pointer.Elem()
	}
	id, ok := a.namedTypeID(t)
	return facts.TypeRef{RefID: id}, ok
}

// recordJSONDecoderReads defers every decoder this frame opens over the routed
// body and returns their positions for the decode bookkeeping. A decoder is a
// byte read of the request exactly as GetRawData is, so it is deferred on the
// same terms: reported only when the operation ends with no body at all, so one
// operation is never told a body is both stated and unresolved.
func recordJSONDecoderReads(frame helperFrame, analysis *nativeBodyAnalysis) map[token.Pos]bool {
	positions := map[token.Pos]bool{}
	if frame.decl.decl == nil || frame.decl.decl.Body == nil {
		return positions
	}
	ast.Inspect(frame.decl.decl.Body, func(node ast.Node) bool {
		if _, ok := node.(*ast.FuncLit); ok {
			return false
		}
		call, ok := node.(*ast.CallExpr)
		if !ok || len(call.Args) != 1 || positions[call.Pos()] ||
			!isRoutedRequestBodyExpr(frame, call.Args[0]) ||
			!isEncodingJSONCall(calledFuncObject(frame.decl.info, call.Fun), "NewDecoder") {
			return true
		}
		positions[call.Pos()] = true
		file, line := positionOf(frame.decl.fset, call.Pos())
		analysis.reads = append(analysis.reads, rawBodyRead{
			subject: "encoding/json.NewDecoder",
			file:    file,
			line:    line,
			pos:     call.Pos(),
			reason:  "JSON decoder reads the routed request body but no named decode target is statically established",
		})
		return true
	})
	return positions
}

func isJSONDecoderDecodeCall(frame helperFrame, call *ast.CallExpr, function *gotypes.Func) bool {
	if call == nil || len(call.Args) != 1 || !isEncodingJSONCall(function, "Decode") {
		return false
	}
	selector, ok := call.Fun.(*ast.SelectorExpr)
	return ok && isRoutedJSONDecoderExpr(frame, selector.X)
}

func isEncodingJSONCall(function *gotypes.Func, name string) bool {
	return function != nil && function.Pkg() != nil &&
		function.Pkg().Path() == "encoding/json" && function.Name() == name
}

func rawBodyValues(
	frame helperFrame,
	inherited map[gotypes.Object][]rawBodyRead,
	analysis *nativeBodyAnalysis,
) map[gotypes.Object][]rawBodyRead {
	h := frame.decl
	if h.decl == nil || h.decl.Body == nil || h.info == nil {
		return inherited
	}
	type assignment struct {
		expr  ast.Expr
		reads []rawBodyRead
	}
	assignments := map[gotypes.Object][]assignment{}
	invalid := map[gotypes.Object]bool{}
	readByPos := map[token.Pos]rawBodyRead{}
	recordRead := func(expr ast.Expr) []rawBodyRead {
		call, subject, ok := rawRequestReadCall(frame, expr)
		if !ok {
			return nil
		}
		read, exists := readByPos[call.Pos()]
		if !exists {
			file, line := positionOf(h.fset, call.Pos())
			read = rawBodyRead{subject: subject, file: file, line: line, pos: call.Pos(), reason: rawGinBodyReason}
			readByPos[call.Pos()] = read
			analysis.reads = append(analysis.reads, read)
		}
		return []rawBodyRead{read}
	}
	assign := func(target ast.Expr, source ast.Expr, reads []rawBodyRead) {
		// `for i := range xs` states no value and `for range xs` states neither,
		// so an absent target writes nothing and invalidates nothing.
		if target == nil {
			return
		}
		id, ok := target.(*ast.Ident)
		if !ok || id.Name == "_" {
			ast.Inspect(target, func(node ast.Node) bool {
				if ident, ok := node.(*ast.Ident); ok {
					if object := h.info.ObjectOf(ident); object != nil {
						invalid[object] = true
					}
				}
				return true
			})
			return
		}
		object := h.info.ObjectOf(id)
		if object == nil {
			return
		}
		assignments[object] = append(assignments[object], assignment{expr: source, reads: reads})
	}
	ast.Inspect(h.decl.Body, func(node ast.Node) bool {
		if _, ok := node.(*ast.FuncLit); ok {
			return false
		}
		switch current := node.(type) {
		case *ast.AssignStmt:
			if len(current.Rhs) == 1 && len(current.Lhs) > 0 {
				reads := recordRead(current.Rhs[0])
				assign(current.Lhs[0], current.Rhs[0], reads)
				for _, target := range current.Lhs[1:] {
					assign(target, nil, nil)
				}
			} else if len(current.Lhs) == len(current.Rhs) {
				for index := range current.Lhs {
					assign(current.Lhs[index], current.Rhs[index], recordRead(current.Rhs[index]))
				}
			} else {
				for _, target := range current.Lhs {
					assign(target, nil, nil)
				}
			}
		case *ast.ValueSpec:
			if len(current.Values) == 1 && len(current.Names) > 0 {
				reads := recordRead(current.Values[0])
				assign(current.Names[0], current.Values[0], reads)
				for _, target := range current.Names[1:] {
					assign(target, nil, nil)
				}
			} else if len(current.Names) == len(current.Values) {
				for index := range current.Names {
					assign(current.Names[index], current.Values[index], recordRead(current.Values[index]))
				}
			} else {
				for _, target := range current.Names {
					assign(target, nil, nil)
				}
			}
		case *ast.RangeStmt:
			assign(current.Key, nil, nil)
			assign(current.Value, nil, nil)
		case *ast.IncDecStmt:
			assign(current.X, nil, nil)
		case *ast.CallExpr:
			recordRead(current)
		}
		return true
	})

	values := map[gotypes.Object][]rawBodyRead{}
	for pass := 0; pass <= len(assignments); pass++ {
		next := map[gotypes.Object][]rawBodyRead{}
		for object, reads := range inherited {
			if !invalid[object] && len(assignments[object]) == 0 {
				next[object] = append([]rawBodyRead(nil), reads...)
			}
		}
		for object, writes := range assignments {
			if invalid[object] {
				continue
			}
			reads := append([]rawBodyRead(nil), inherited[object]...)
			proven := true
			for _, write := range writes {
				sources := write.reads
				if len(sources) == 0 && write.expr != nil {
					if rawExprObject(frame, write.expr) == object {
						continue
					}
					sources = rawSourcesForExpr(frame, write.expr, values)
				}
				if len(sources) == 0 {
					proven = false
					break
				}
				reads = appendUniqueRawReads(reads, sources...)
			}
			if proven && len(reads) > 0 {
				next[object] = reads
			}
		}
		if rawBodyValueMapsEqual(values, next) {
			return next
		}
		values = next
	}
	return values
}

func rawExprObject(frame helperFrame, expr ast.Expr) gotypes.Object {
	for {
		paren, ok := expr.(*ast.ParenExpr)
		if !ok {
			break
		}
		expr = paren.X
	}
	id, ok := expr.(*ast.Ident)
	if !ok || frame.decl.info == nil {
		return nil
	}
	return frame.decl.info.ObjectOf(id)
}

func appendUniqueRawReads(reads []rawBodyRead, additions ...rawBodyRead) []rawBodyRead {
	seen := make(map[token.Pos]bool, len(reads)+len(additions))
	for _, read := range reads {
		seen[read.pos] = true
	}
	for _, read := range additions {
		if !seen[read.pos] {
			seen[read.pos] = true
			reads = append(reads, read)
		}
	}
	return reads
}

func rawBodyValueMapsEqual(left, right map[gotypes.Object][]rawBodyRead) bool {
	if len(left) != len(right) {
		return false
	}
	for object, leftReads := range left {
		rightReads, ok := right[object]
		if !ok || len(leftReads) != len(rightReads) {
			return false
		}
		for index := range leftReads {
			if leftReads[index].pos != rightReads[index].pos {
				return false
			}
		}
	}
	return true
}

func rawRequestReadCall(frame helperFrame, expr ast.Expr) (*ast.CallExpr, string, bool) {
	call, ok := expr.(*ast.CallExpr)
	if !ok {
		return nil, "", false
	}
	if isGinGetRawDataCall(frame, call) {
		return call, "GetRawData", true
	}
	function := calledFuncObject(frame.decl.info, call.Fun)
	if function != nil && function.Pkg() != nil && function.Pkg().Path() == "io" &&
		function.Name() == "ReadAll" && len(call.Args) == 1 && isRoutedRequestBodyExpr(frame, call.Args[0]) {
		return call, "io.ReadAll(Request.Body)", true
	}
	return nil, "", false
}

func isGinGetRawDataCall(frame helperFrame, expr ast.Expr) bool {
	call, ok := expr.(*ast.CallExpr)
	if !ok {
		return false
	}
	name, recvPkg, ok := routes.GinMethod(frame.decl.info, call)
	return ok && recvPkg == routes.GinPkgPath && name == "GetRawData" && isRoutedGinContextCall(frame, call)
}

func rawSourcesForExpr(frame helperFrame, expr ast.Expr, values map[gotypes.Object][]rawBodyRead) []rawBodyRead {
	for {
		paren, ok := expr.(*ast.ParenExpr)
		if !ok {
			break
		}
		expr = paren.X
	}
	id, ok := expr.(*ast.Ident)
	if !ok || frame.decl.info == nil {
		return nil
	}
	return values[frame.decl.info.ObjectOf(id)]
}

func exprUsesObject(info *gotypes.Info, expr ast.Expr, targets map[gotypes.Object]bool) bool {
	found := false
	ast.Inspect(expr, func(node ast.Node) bool {
		if found {
			return false
		}
		ident, ok := node.(*ast.Ident)
		if ok && targets[info.ObjectOf(ident)] {
			found = true
			return false
		}
		return true
	})
	return found
}

func rawSourcesPassedUnchanged(frame helperFrame, call *ast.CallExpr, values map[gotypes.Object][]rawBodyRead) []rawBodyRead {
	seen := map[token.Pos]bool{}
	out := []rawBodyRead{}
	for _, argument := range call.Args {
		for _, read := range rawSourcesForExpr(frame, argument, values) {
			if !seen[read.pos] {
				seen[read.pos] = true
				out = append(out, read)
			}
		}
	}
	return out
}

func rawBindingsForHelperCall(
	frame helperFrame,
	call *ast.CallExpr,
	function *gotypes.Func,
	values map[gotypes.Object][]rawBodyRead,
) map[gotypes.Object][]rawBodyRead {
	out := map[gotypes.Object][]rawBodyRead{}
	if function == nil {
		return out
	}
	signature, ok := gotypes.Unalias(function.Type()).(*gotypes.Signature)
	if !ok || signature.Params() == nil {
		return out
	}
	for index, argument := range call.Args {
		if index >= signature.Params().Len() {
			break
		}
		if reads := rawSourcesForExpr(frame, argument, values); len(reads) > 0 {
			out[signature.Params().At(index)] = reads
		}
	}
	return out
}

func frameCallPassesRequestBody(frame helperFrame, call *ast.CallExpr) bool {
	if call == nil {
		return false
	}
	for _, argument := range call.Args {
		if isRoutedRequestBodyExpr(frame, argument) {
			return true
		}
	}
	return false
}

// frameCallPassesJSONDecoder reports whether a call hands a helper the decoder
// already reading the routed body. The decoder is the read, so the call carries
// the request fact exactly as passing the body itself does.
func frameCallPassesJSONDecoder(frame helperFrame, call *ast.CallExpr) bool {
	if call == nil {
		return false
	}
	for _, argument := range call.Args {
		if isRoutedJSONDecoderExpr(frame, argument) {
			return true
		}
	}
	return false
}

func staticRequestMediaTypesAt(
	frame helperFrame,
	target *ast.CallExpr,
	contentTypeVars map[gotypes.Object]bool,
	inherited []string,
) []string {
	h := frame.decl
	if h.decl == nil || h.decl.Body == nil || h.info == nil || target == nil {
		return inherited
	}
	mediaTypes, found := requestMediaTypesInStatements(
		frame,
		h.decl.Body.List,
		target,
		contentTypeVars,
		mergeUniqueStrings(nil, inherited),
	)
	if !found {
		return inherited
	}
	return mediaTypes
}

func requestMediaTypesInStatements(
	frame helperFrame,
	statements []ast.Stmt,
	target *ast.CallExpr,
	contentTypeVars map[gotypes.Object]bool,
	current []string,
) ([]string, bool) {
	for _, statement := range statements {
		if nodeContainsExactCall(statement, target) {
			return requestMediaTypesInStatement(frame, statement, target, contentTypeVars, current)
		}
		if restriction, ok := requestMediaTypesAfterGuard(frame, statement, contentTypeVars); ok {
			current = restrictRequestMediaTypes(current, restriction)
		}
	}
	return current, false
}

func requestMediaTypesInStatement(
	frame helperFrame,
	statement ast.Stmt,
	target *ast.CallExpr,
	contentTypeVars map[gotypes.Object]bool,
	current []string,
) ([]string, bool) {
	switch value := statement.(type) {
	case *ast.BlockStmt:
		return requestMediaTypesInStatements(frame, value.List, target, contentTypeVars, current)
	case *ast.IfStmt:
		if value.Init != nil && nodeContainsExactCall(value.Init, target) || nodeContainsExactCall(value.Cond, target) {
			return current, true
		}
		if nodeContainsExactCall(value.Body, target) {
			if restriction, ok := requestMediaTypesForCondition(frame, value.Cond, contentTypeVars, true); ok {
				current = restrictRequestMediaTypes(current, restriction)
			}
			return requestMediaTypesInStatements(frame, value.Body.List, target, contentTypeVars, current)
		}
		if value.Else != nil && nodeContainsExactCall(value.Else, target) {
			if restriction, ok := requestMediaTypesForCondition(frame, value.Cond, contentTypeVars, false); ok {
				current = restrictRequestMediaTypes(current, restriction)
			}
			return requestMediaTypesInStatement(frame, value.Else, target, contentTypeVars, current)
		}
	case *ast.SwitchStmt:
		if value.Init != nil && nodeContainsExactCall(value.Init, target) ||
			value.Tag != nil && nodeContainsExactCall(value.Tag, target) {
			return current, true
		}
		if !isRequestContentTypeExpr(frame, value.Tag, contentTypeVars) || value.Body == nil {
			return current, true
		}
		for _, item := range value.Body.List {
			clause, ok := item.(*ast.CaseClause)
			if !ok || !nodeContainsExactCall(clause, target) {
				continue
			}
			if restriction, exact := staticMediaTypesForExpressions(frame, clause.List); exact {
				current = restrictRequestMediaTypes(current, restriction)
			}
			return requestMediaTypesInStatements(frame, clause.Body, target, contentTypeVars, current)
		}
	case *ast.ForStmt:
		if nodeContainsExactCall(value.Body, target) {
			return requestMediaTypesInStatements(frame, value.Body.List, target, contentTypeVars, current)
		}
	case *ast.RangeStmt:
		if nodeContainsExactCall(value.Body, target) {
			return requestMediaTypesInStatements(frame, value.Body.List, target, contentTypeVars, current)
		}
	case *ast.LabeledStmt:
		return requestMediaTypesInStatement(frame, value.Stmt, target, contentTypeVars, current)
	}
	return current, true
}

func requestMediaTypesAfterGuard(
	frame helperFrame,
	statement ast.Stmt,
	contentTypeVars map[gotypes.Object]bool,
) ([]string, bool) {
	switch value := statement.(type) {
	case *ast.IfStmt:
		if value.Else == nil && statementsEndWithReturn(value.Body.List) {
			return requestMediaTypesForCondition(frame, value.Cond, contentTypeVars, false)
		}
	case *ast.SwitchStmt:
		if !isRequestContentTypeExpr(frame, value.Tag, contentTypeVars) || value.Body == nil {
			return nil, false
		}
		defaultTerminates := false
		accepted := []string{}
		for _, item := range value.Body.List {
			clause, ok := item.(*ast.CaseClause)
			if !ok {
				return nil, false
			}
			if len(clause.List) == 0 {
				defaultTerminates = statementsEndWithReturn(clause.Body)
				continue
			}
			if statementsContainFallthrough(clause.Body) {
				return nil, false
			}
			if !statementsEndWithReturn(clause.Body) {
				mediaTypes, exact := staticMediaTypesForExpressions(frame, clause.List)
				if !exact {
					return nil, false
				}
				accepted = append(accepted, mediaTypes...)
			}
		}
		if defaultTerminates && len(accepted) > 0 {
			return mergeUniqueStrings(nil, accepted), true
		}
	}
	return nil, false
}

func requestMediaTypesForCondition(
	frame helperFrame,
	expr ast.Expr,
	contentTypeVars map[gotypes.Object]bool,
	truth bool,
) ([]string, bool) {
	if paren, ok := expr.(*ast.ParenExpr); ok {
		return requestMediaTypesForCondition(frame, paren.X, contentTypeVars, truth)
	}
	if unary, ok := expr.(*ast.UnaryExpr); ok && unary.Op == token.NOT {
		return requestMediaTypesForCondition(frame, unary.X, contentTypeVars, !truth)
	}
	binary, ok := expr.(*ast.BinaryExpr)
	if !ok {
		return nil, false
	}
	if binary.Op == token.LAND || binary.Op == token.LOR {
		left, leftOK := requestMediaTypesForCondition(frame, binary.X, contentTypeVars, truth)
		right, rightOK := requestMediaTypesForCondition(frame, binary.Y, contentTypeVars, truth)
		if !leftOK || !rightOK {
			return nil, false
		}
		union := binary.Op == token.LOR && truth || binary.Op == token.LAND && !truth
		if union {
			return mergeUniqueStrings(left, right), true
		}
		return intersectRequestMediaTypes(left, right), true
	}
	if binary.Op != token.EQL && binary.Op != token.NEQ {
		return nil, false
	}
	var literal ast.Expr
	switch {
	case isRequestContentTypeExpr(frame, binary.X, contentTypeVars):
		literal = binary.Y
	case isRequestContentTypeExpr(frame, binary.Y, contentTypeVars):
		literal = binary.X
	default:
		return nil, false
	}
	equalityHolds := binary.Op == token.EQL && truth || binary.Op == token.NEQ && !truth
	if !equalityHolds {
		return nil, false
	}
	return staticMediaTypesForExpressions(frame, []ast.Expr{literal})
}

func staticMediaTypesForExpressions(frame helperFrame, expressions []ast.Expr) ([]string, bool) {
	if len(expressions) == 0 {
		return nil, false
	}
	out := []string{}
	for _, expr := range expressions {
		value, ok := frameStringValue(frame, expr)
		if !ok {
			return nil, false
		}
		if mediaType, ok := staticMediaType(value); ok {
			out = append(out, mediaType)
		} else {
			return nil, false
		}
	}
	return mergeUniqueStrings(nil, out), true
}

func restrictRequestMediaTypes(current, restriction []string) []string {
	if len(current) == 0 {
		return mergeUniqueStrings(nil, restriction)
	}
	return intersectRequestMediaTypes(current, restriction)
}

func intersectRequestMediaTypes(left, right []string) []string {
	rightSet := make(map[string]bool, len(right))
	for _, value := range right {
		rightSet[value] = true
	}
	out := []string{}
	for _, value := range left {
		if rightSet[value] {
			out = append(out, value)
		}
	}
	return mergeUniqueStrings(nil, out)
}

func nodeContainsExactCall(node ast.Node, target *ast.CallExpr) bool {
	// A statement's optional parts (a tagless switch's `Tag`, an absent `Init`)
	// arrive here as a nil node, and ast.Inspect panics on one.
	if node == nil {
		return false
	}
	found := false
	ast.Inspect(node, func(current ast.Node) bool {
		if found {
			return false
		}
		if _, ok := current.(*ast.FuncLit); ok {
			return false
		}
		if current == target {
			found = true
			return false
		}
		return true
	})
	return found
}

func statementsEndWithReturn(statements []ast.Stmt) bool {
	if len(statements) == 0 {
		return false
	}
	_, ok := statements[len(statements)-1].(*ast.ReturnStmt)
	return ok
}

func statementsContainFallthrough(statements []ast.Stmt) bool {
	for _, statement := range statements {
		branch, ok := statement.(*ast.BranchStmt)
		if ok && branch.Tok == token.FALLTHROUGH {
			return true
		}
	}
	return false
}

func requestContentTypeVars(frame helperFrame) map[gotypes.Object]bool {
	h := frame.decl
	assignments := map[gotypes.Object][]ast.Expr{}
	record := func(target ast.Expr, source ast.Expr) {
		if id, ok := target.(*ast.Ident); ok && id.Name != "_" {
			if object := h.info.ObjectOf(id); object != nil {
				assignments[object] = append(assignments[object], source)
			}
		}
	}
	ast.Inspect(h.decl.Body, func(node ast.Node) bool {
		if _, ok := node.(*ast.FuncLit); ok {
			return false
		}
		switch value := node.(type) {
		case *ast.AssignStmt:
			if len(value.Lhs) != len(value.Rhs) {
				for _, target := range value.Lhs {
					record(target, nil)
				}
				return true
			}
			for index, target := range value.Lhs {
				record(target, value.Rhs[index])
			}
		case *ast.ValueSpec:
			if len(value.Names) != len(value.Values) {
				for _, target := range value.Names {
					record(target, nil)
				}
				return true
			}
			for index, target := range value.Names {
				record(target, value.Values[index])
			}
		}
		return true
	})
	vars := map[gotypes.Object]bool{}
	for pass := 0; pass <= len(assignments); pass++ {
		next := map[gotypes.Object]bool{}
		for object, writes := range assignments {
			if len(writes) == 0 {
				continue
			}
			proven := true
			for _, source := range writes {
				if source == nil || !isRequestContentTypeExpr(frame, source, vars) {
					proven = false
					break
				}
			}
			if proven {
				next[object] = true
			}
		}
		if len(next) == len(vars) {
			equal := true
			for object := range next {
				if !vars[object] {
					equal = false
					break
				}
			}
			if equal {
				return next
			}
		}
		vars = next
	}
	return vars
}

func isRequestContentTypeExpr(frame helperFrame, expr ast.Expr, vars map[gotypes.Object]bool) bool {
	if expr == nil {
		return false
	}
	if paren, ok := expr.(*ast.ParenExpr); ok {
		return isRequestContentTypeExpr(frame, paren.X, vars)
	}
	if id, ok := expr.(*ast.Ident); ok && frame.decl.info != nil {
		return vars[frame.decl.info.ObjectOf(id)]
	}
	call, ok := expr.(*ast.CallExpr)
	if !ok {
		return false
	}
	name, recvPkg, ginCall := routes.GinMethod(frame.decl.info, call)
	if ginCall && recvPkg == routes.GinPkgPath && isRoutedGinContextCall(frame, call) {
		if name == "ContentType" {
			return true
		}
		if name == "GetHeader" {
			key, ok := frameCallStringArg(frame, call, 0)
			return ok && strings.EqualFold(key, "Content-Type")
		}
	}
	key, matched, resolved := requestHeaderGetInFrame(frame, call)
	return matched && resolved && strings.EqualFold(key, "Content-Type")
}

func staticMediaType(value string) (string, bool) {
	mediaType, _, err := mime.ParseMediaType(value)
	if err != nil || !strings.Contains(mediaType, "/") || strings.Contains(mediaType, "*") {
		return "", false
	}
	return strings.ToLower(mediaType), true
}

func mergeUniqueStrings(groups ...[]string) []string {
	seen := map[string]bool{}
	out := []string{}
	for _, group := range groups {
		for _, value := range group {
			if value == "" || seen[value] {
				continue
			}
			seen[value] = true
			out = append(out, value)
		}
	}
	sort.Strings(out)
	return out
}

func isByteSlice(t gotypes.Type) bool {
	if t == nil {
		return false
	}
	if named, ok := gotypes.Unalias(t).(*gotypes.Named); ok {
		t = named.Underlying()
	}
	slice, ok := gotypes.Unalias(t).(*gotypes.Slice)
	if !ok {
		return false
	}
	basic, ok := gotypes.Unalias(slice.Elem()).(*gotypes.Basic)
	return ok && basic.Kind() == gotypes.Uint8
}

func (a *Analyzer) syntheticJSONResponse(
	h handlerDecl,
	expr ast.Expr,
	handler string,
	status uint16,
) (string, facts.SchemaFact, bool) {
	if schema, ok := a.arrayResponseSchema(h.info.TypeOf(expr), handler, status, h.fset, expr.Pos()); ok {
		return schema.ID, schema, true
	}
	if !isGinH(h.info.TypeOf(expr)) {
		return "", facts.SchemaFact{}, false
	}
	schema := a.ginHResponseSchema(h, expr, handler, status)
	return schema.ID, schema, true
}

func (a *Analyzer) arrayResponseSchema(
	t gotypes.Type,
	handler string,
	status uint16,
	fset *token.FileSet,
	pos token.Pos,
) (facts.SchemaFact, bool) {
	var elem gotypes.Type
	switch u := gotypes.Unalias(t).(type) {
	case *gotypes.Slice:
		elem = u.Elem()
	case *gotypes.Array:
		elem = u.Elem()
	default:
		return facts.SchemaFact{}, false
	}
	elemType, ok := a.responseType(elem)
	if !ok {
		return facts.SchemaFact{}, false
	}
	id, name := syntheticResponseSchemaIdentity(handler, status)
	return facts.SchemaFact{
		ID:   id,
		Name: name,
		Body: facts.ArrayType(elemType),
		Span: spanOf(fset, pos),
	}, true
}

func (a *Analyzer) ginHResponseSchema(
	h handlerDecl,
	expr ast.Expr,
	handler string,
	status uint16,
) facts.SchemaFact {
	id, name := syntheticResponseSchemaIdentity(handler, status)
	body := facts.MapTypeOf(facts.PrimitiveType(facts.StringPrim()), facts.AnyType())
	if lit, ok := expr.(*ast.CompositeLit); ok {
		if fields, ok := ginHLiteralFields(lit); ok {
			body = facts.ObjectType(fields)
		}
	}
	return facts.SchemaFact{
		ID:   id,
		Name: name,
		Body: body,
		Span: spanOf(h.fset, expr.Pos()),
	}
}

func ginHLiteralFields(lit *ast.CompositeLit) ([]facts.FieldFact, bool) {
	fields := make([]facts.FieldFact, 0, len(lit.Elts))
	for _, elt := range lit.Elts {
		kv, ok := elt.(*ast.KeyValueExpr)
		if !ok {
			return nil, false
		}
		key, ok := stringKey(kv.Key)
		if !ok {
			return nil, false
		}
		schema, ok := literalSchema(kv.Value)
		if !ok {
			return nil, false
		}
		fields = append(fields, facts.FieldFact{
			JSONName:                  key,
			SerializerMayOmit:         false,
			DeserializerAcceptsAbsent: false,
			DeserializerAcceptsNull:   false,
			SerializerMayEmitNull:     false,
			ValidatorRequiresPresence: false,
			ValidatorRejectsNull:      false,
			Schema:                    schema,
		})
	}
	return fields, true
}

func stringKey(expr ast.Expr) (string, bool) {
	lit, ok := expr.(*ast.BasicLit)
	if !ok || lit.Kind != token.STRING {
		return "", false
	}
	value, err := strconv.Unquote(lit.Value)
	if err != nil {
		return "", false
	}
	return value, true
}

func literalSchema(expr ast.Expr) (facts.Type, bool) {
	switch value := expr.(type) {
	case *ast.BasicLit:
		switch value.Kind {
		case token.STRING:
			return facts.PrimitiveType(facts.StringPrim()), true
		case token.INT:
			return facts.PrimitiveType(facts.IntPrim(64, true)), true
		case token.FLOAT:
			return facts.PrimitiveType(facts.FloatPrim(64)), true
		}
	case *ast.Ident:
		if value.Name == "true" || value.Name == "false" {
			return facts.PrimitiveType(facts.BoolPrim()), true
		}
	}
	return facts.Type{}, false
}

func (a *Analyzer) responseType(t gotypes.Type) (facts.Type, bool) {
	if t == nil {
		return facts.Type{}, false
	}
	if p, ok := gotypes.Unalias(t).(*gotypes.Pointer); ok {
		t = p.Elem()
	}
	if id, ok := a.namedTypeID(t); ok {
		return facts.NamedType(id), true
	}
	if basic, ok := gotypes.Unalias(t).(*gotypes.Basic); ok {
		switch basic.Kind() {
		case gotypes.String:
			return facts.PrimitiveType(facts.StringPrim()), true
		case gotypes.Bool:
			return facts.PrimitiveType(facts.BoolPrim()), true
		case gotypes.Int, gotypes.Int8, gotypes.Int16, gotypes.Int32, gotypes.Int64:
			return facts.PrimitiveType(facts.IntPrim(64, true)), true
		case gotypes.Uint, gotypes.Uint8, gotypes.Uint16, gotypes.Uint32, gotypes.Uint64:
			return facts.PrimitiveType(facts.IntPrim(64, false)), true
		case gotypes.Float32:
			return facts.PrimitiveType(facts.FloatPrim(32)), true
		case gotypes.Float64:
			return facts.PrimitiveType(facts.FloatPrim(64)), true
		}
	}
	return facts.Type{}, false
}

func isGinH(t gotypes.Type) bool {
	named, ok := gotypes.Unalias(t).(*gotypes.Named)
	if !ok || named.Obj() == nil || named.Obj().Pkg() == nil {
		return false
	}
	return named.Obj().Pkg().Path() == routes.GinPkgPath && named.Obj().Name() == "H"
}

// statusOf resolves an HTTP status argument to its numeric value via go/constant.
// Handles http.StatusXxx selectors and any const expression whose value is an int.
//
// The resolved value is bounds-checked to a sane HTTP status range (100..=599)
// before narrowing to uint16: a non-exact or out-of-range constant (e.g.
// c.JSON(70000, x), which would otherwise wrap silently to 4464) returns
// ok=false so the caller emits a dynamic-response diagnostic instead of emitting
// a corrupted status (GO-06).
func statusOf(info *gotypes.Info, arg ast.Expr) (uint16, bool) {
	tv, ok := info.Types[arg]
	if ok && tv.Value != nil && tv.Value.Kind() == constant.Int {
		if v, exact := constant.Int64Val(tv.Value); exact {
			return httpStatusInRange(v)
		}
	}
	// Fallback: resolve the identifier to a *types.Const and read its value.
	ident := leafIdent(arg)
	if ident == nil {
		return 0, false
	}
	c, ok := info.ObjectOf(ident).(*gotypes.Const)
	if !ok || c.Val() == nil || c.Val().Kind() != constant.Int {
		return 0, false
	}
	v, exact := constant.Int64Val(c.Val())
	if !exact {
		return 0, false
	}
	return httpStatusInRange(v)
}

// httpStatusInRange narrows a resolved int64 status to uint16 only when it is a
// valid HTTP status code (100..=599); otherwise it reports ok=false so the
// out-of-range value is diagnosed as a dynamic response rather than truncated.
func httpStatusInRange(v int64) (uint16, bool) {
	if v < 100 || v > 599 {
		return 0, false
	}
	return uint16(v), true
}

// namedTypeID returns the package-qualified schema id of a named (struct/enum)
// type, matching the schema-id format from 02-01 so the ref points at the same
// schema. Pointers/composite-literal types unwrap to their named type.
func (a *Analyzer) namedTypeID(t gotypes.Type) (string, bool) {
	if t == nil {
		return "", false
	}
	if p, ok := gotypes.Unalias(t).(*gotypes.Pointer); ok {
		t = p.Elem()
	}
	named, ok := gotypes.Unalias(t).(*gotypes.Named)
	if !ok {
		return "", false
	}
	obj := named.Obj()
	if obj == nil || obj.Pkg() == nil {
		return "", false
	}
	return a.qualifiedSchemaID(obj.Pkg().Path(), obj.Name()), true
}

// qualifiedSchemaID mirrors types.schemaID exactly so a handler-inferred request/
// response ref points at the same schema the type extractor (02-01) emitted: the
// module path prefix is trimmed to a module-relative package path, then
// ".TypeName" (e.g. "internal/common/dto.CreateGoalInput"). The module prefix is
// read from the Analyzer's per-invocation context (WR-03), not a package global.
func (a *Analyzer) qualifiedSchemaID(pkgPath, name string) string {
	rel := pkgPath
	if a.modulePrefix != "" && strings.HasPrefix(pkgPath, a.modulePrefix) {
		rel = strings.TrimPrefix(pkgPath, a.modulePrefix)
		rel = strings.TrimPrefix(rel, "/")
	}
	if rel == "" {
		return name
	}
	return rel + "." + name
}

// --- param builders ------------------------------------------------------

func pathParam(name string, fset *token.FileSet, pos token.Pos) facts.ParamFact {
	return facts.ParamFact{
		Name:     name,
		Location: "path",
		Required: true,
		Schema:   facts.PrimitiveType(facts.StringPrim()),
		Span:     spanOf(fset, pos),
	}
}

// queryParam builds a query parameter from a c.Query("name") read. Type defaults
// to string and required starts false; queryRequiredness may replace that initial
// value only when native control flow proves it (AGENTS.md rules 1 & 3).
func queryParam(name string, fset *token.FileSet, pos token.Pos) facts.ParamFact {
	return facts.ParamFact{
		Name:     name,
		Location: "query",
		Required: false,
		Schema:   facts.PrimitiveType(facts.StringPrim()),
		Span:     spanOf(fset, pos),
	}
}

func queryParamFromGinCall(info *gotypes.Info, method, name string, fset *token.FileSet, call *ast.CallExpr) facts.ParamFact {
	param := queryParam(name, fset, call.Pos())
	if method == "DefaultQuery" {
		param.Default = queryDefaultValue(info, call)
	}
	return param
}

func requestParameter(
	name string,
	location string,
	required bool,
	schema facts.Type,
	fset *token.FileSet,
	pos token.Pos,
) facts.ParamFact {
	return facts.ParamFact{
		Name:     name,
		Location: location,
		Required: required,
		Schema:   schema,
		Span:     spanOf(fset, pos),
	}
}

func (a *Analyzer) addExtractedParameter(
	cf *CodeFacts,
	seen map[string]bool,
	resolved map[string]bool,
	param facts.ParamFact,
	isResolved bool,
	route routes.Route,
	diags *diag.Accumulator,
) {
	if param.Location == "header" && isOpenAPIRepresentationHeader(param.Name) {
		if strings.EqualFold(param.Name, "Authorization") {
			key := param.Location + "/authorization"
			if !seen[key] && diags != nil {
				seen[key] = true
				diags.AuthorizationSecurityMissing(
					route.Method,
					untypedRouteLabel(route),
					param.Span.File,
					param.Span.StartLine,
				)
			}
		}
		return
	}
	key := param.Location + "/" + param.Name
	wasResolved := resolved[key]
	if isResolved {
		resolved[key] = true
	}
	if !seen[key] {
		seen[key] = true
		cf.Params = append(cf.Params, param)
		return
	}
	index := -1
	for i := range cf.Params {
		if cf.Params[i].Location == param.Location && cf.Params[i].Name == param.Name {
			index = i
			break
		}
	}
	if index < 0 {
		cf.Params = append(cf.Params, param)
		return
	}
	existing := &cf.Params[index]
	// Resolution and schema specificity are independent facts about one parameter:
	// the read that settles requiredness may still carry the bare `string` schema
	// (a direct c.Query proved by control flow), while the read that leaves
	// requiredness open may be the one that proved the type (strconv.Atoi around
	// that same c.Query). Letting either fact overwrite the other loses one of them.
	if !wasResolved && isResolved {
		if parameterSchemaSpecificity(existing.Schema) > parameterSchemaSpecificity(param.Schema) {
			param.Schema = existing.Schema
			param.Span = existing.Span
		}
		if param.Constraints == nil {
			param.Constraints = existing.Constraints
		}
		if param.ItemConstraints == nil {
			param.ItemConstraints = existing.ItemConstraints
		}
		param.Default = firstLiteral(param.Default, existing.Default)
		if param.Style == "" {
			param.Style = existing.Style
			param.Explode = existing.Explode
		}
		*existing = param
		return
	}
	if wasResolved && !isResolved {
		if parameterSchemaSpecificity(param.Schema) > parameterSchemaSpecificity(existing.Schema) {
			existing.Schema = param.Schema
			existing.Span = param.Span
		}
		mergeParameterConstraintFacts(existing, param, route, diags)
		if existing.Default == nil {
			existing.Default = param.Default
		}
		if existing.Style == "" {
			existing.Style = param.Style
			existing.Explode = param.Explode
		}
		return
	}
	if !reflect.DeepEqual(existing.Schema, param.Schema) {
		existingSpecificity := parameterSchemaSpecificity(existing.Schema)
		incomingSpecificity := parameterSchemaSpecificity(param.Schema)
		switch {
		case incomingSpecificity > existingSpecificity:
			existing.Schema = param.Schema
			existing.Span = param.Span
		case incomingSpecificity < existingSpecificity:
			// A raw string access is compatible evidence for a value that a
			// surrounding parser or typed binder refines more precisely: the
			// refined schema stays, and the merges below still take what the raw
			// read proved about requiredness, defaults, and serialization. Return
			// here instead and the answer depends on which read the walk reached
			// first, which is not a property of the handler.
		default:
			if diags != nil {
				diags.RequestParameterUnresolved(
					param.Name,
					route.Method,
					untypedRouteLabel(route),
					"conflicting extracted schemas for "+key,
					param.Span.File,
					param.Span.StartLine,
				)
			}
			return
		}
	}
	existing.Required = existing.Required || param.Required
	mergeParameterConstraintFacts(existing, param, route, diags)
	if existing.Default == nil {
		existing.Default = param.Default
	} else if param.Default != nil && !reflect.DeepEqual(existing.Default, param.Default) && diags != nil {
		diags.RequestParameterUnresolved(
			param.Name,
			route.Method,
			untypedRouteLabel(route),
			"conflicting extracted defaults for "+key,
			param.Span.File,
			param.Span.StartLine,
		)
	}
	if existing.Style == "" {
		existing.Style = param.Style
	} else if param.Style != "" && existing.Style != param.Style && diags != nil {
		diags.RequestParameterUnresolved(
			param.Name,
			route.Method,
			untypedRouteLabel(route),
			"conflicting extracted serialization styles for "+key,
			param.Span.File,
			param.Span.StartLine,
		)
	}
	if existing.Explode == nil {
		existing.Explode = param.Explode
	} else if param.Explode != nil && *existing.Explode != *param.Explode && diags != nil {
		diags.RequestParameterUnresolved(
			param.Name,
			route.Method,
			untypedRouteLabel(route),
			"conflicting extracted explode values for "+key,
			param.Span.File,
			param.Span.StartLine,
		)
	}
	existing.AllowReserved = existing.AllowReserved || param.AllowReserved
}

func mergeParameterConstraintFacts(
	existing *facts.ParamFact,
	incoming facts.ParamFact,
	route routes.Route,
	diags *diag.Accumulator,
) {
	if existing == nil {
		return
	}
	merge := func(label string, destination **facts.Constraints, source *facts.Constraints) {
		if source == nil {
			return
		}
		if *destination == nil {
			*destination = source
			return
		}
		if !reflect.DeepEqual(*destination, source) && diags != nil {
			diags.RequestParameterUnresolved(
				incoming.Name,
				route.Method,
				untypedRouteLabel(route),
				"conflicting extracted "+label+" constraints for "+incoming.Location+"/"+incoming.Name,
				incoming.Span.File,
				incoming.Span.StartLine,
			)
		}
	}
	merge("parameter", &existing.Constraints, incoming.Constraints)
	merge("item", &existing.ItemConstraints, incoming.ItemConstraints)
}

// OpenAPI defines Accept, Content-Type, and Authorization through response/request media types and
// security schemes. Emitting implementation reads of those headers as ordinary parameters creates a
// duplicate, contradictory public contract (and Content-Type is explicitly ignored as a Header
// Parameter by the specification).
func isOpenAPIRepresentationHeader(name string) bool {
	return strings.EqualFold(name, "Accept") ||
		strings.EqualFold(name, "Content-Type") ||
		strings.EqualFold(name, "Authorization")
}

func parameterSchemaSpecificity(schema facts.Type) int {
	if isPrimitiveStringType(schema) || schema.Type == facts.TypeAny {
		return 0
	}
	return 1
}

func parameterFromGinAccess(
	info *gotypes.Info,
	method string,
	name string,
	fset *token.FileSet,
	call *ast.CallExpr,
	hint parameterHint,
) facts.ParamFact {
	schema := facts.PrimitiveType(facts.StringPrim())
	required := false
	param := requestParameter(name, "query", required, schema, fset, call.Pos())
	switch method {
	case "DefaultQuery":
		param.Default = queryDefaultValue(info, call)
	case "QueryArray", "GetQueryArray":
		param.Schema = facts.ArrayType(facts.PrimitiveType(facts.StringPrim()))
		param.Style = "form"
		param.Explode = boolPointer(true)
	case "QueryMap", "GetQueryMap":
		param.Schema = facts.MapTypeOf(
			facts.PrimitiveType(facts.StringPrim()),
			facts.PrimitiveType(facts.StringPrim()),
		)
		param.Style = "deepObject"
		param.Explode = boolPointer(true)
	}
	if hint.schemaKnown && hint.schema != nil {
		param.Schema = *hint.schema
	}
	if hint.requiredKnown {
		param.Required = hint.required
	}
	if hint.defaultValue != nil {
		param.Default = hint.defaultValue
	}
	if param.Schema.Type == facts.TypeArray && param.Style == "" {
		param.Style = "form"
		param.Explode = boolPointer(true)
	}
	return param
}

func boolPointer(value bool) *bool {
	return &value
}

func (a *Analyzer) addBoundParameters(
	frame helperFrame,
	call *ast.CallExpr,
	location string,
	cf *CodeFacts,
	seen map[string]bool,
	resolved map[string]bool,
	route routes.Route,
	diags *diag.Accumulator,
) {
	bound := boundTypeFromCall(frame, call)
	params, ok := a.parametersFromBoundType(bound, location, frame.decl.fset, route, diags, map[string]bool{})
	if !ok {
		if diags != nil {
			file, line := positionOf(frame.decl.fset, call.Pos())
			diags.RequestParameterUnresolved(
				selectorName(call.Fun),
				route.Method,
				untypedRouteLabel(route),
				"unable to resolve "+location+" binding DTO",
				file,
				line,
			)
		}
		return
	}
	for _, param := range params {
		a.addExtractedParameter(cf, seen, resolved, param, true, route, diags)
	}
}

func (a *Analyzer) parametersFromBoundType(
	t gotypes.Type,
	location string,
	fset *token.FileSet,
	route routes.Route,
	diags *diag.Accumulator,
	seen map[string]bool,
) ([]facts.ParamFact, bool) {
	if t == nil {
		return nil, false
	}
	if pointer, ok := gotypes.Unalias(t).(*gotypes.Pointer); ok {
		t = pointer.Elem()
	}
	if named, ok := gotypes.Unalias(t).(*gotypes.Named); ok {
		key := named.String()
		if seen[key] {
			return nil, true
		}
		seen[key] = true
		t = named.Underlying()
	}
	structure, ok := gotypes.Unalias(t).(*gotypes.Struct)
	if !ok {
		return nil, false
	}
	out := []facts.ParamFact{}
	for index := 0; index < structure.NumFields(); index++ {
		field := structure.Field(index)
		if field.Embedded() {
			nested, nestedOK := a.parametersFromBoundType(field.Type(), location, fset, route, diags, seen)
			if nestedOK {
				out = append(out, nested...)
			}
			continue
		}
		tag := reflect.StructTag(structure.Tag(index))
		name, options, skip := parameterWireName(tag, field.Name(), location)
		if skip {
			continue
		}
		file, line := positionOf(fset, field.Pos())
		schema, schemaOK := a.parameterType(field.Type(), tag)
		if !schemaOK {
			if diags != nil {
				if location == "form" {
					diags.RequestBodyUnresolved(
						field.Name(),
						route.Method,
						untypedRouteLabel(route),
						"unsupported form binding field type: "+field.Type().String(),
						file,
						line,
					)
				} else {
					diags.RequestParameterUnresolved(
						field.Name(),
						route.Method,
						untypedRouteLabel(route),
						"unsupported "+location+" binding field type: "+field.Type().String(),
						file,
						line,
					)
				}
			}
			continue
		}
		schema = schemaWithParameterConstraints(schema, tag, name, route, diags, file, line)
		param := requestParameter(
			name,
			location,
			// Field scope only: a `required` behind `dive`/`keys` constrains the values
			// inside a repeated parameter, not whether the parameter must be sent.
			location == "path" ||
				tags.HasFieldToken(tag.Get("binding"), "required") ||
				tags.HasFieldToken(tag.Get("validate"), "required"),
			schema,
			fset,
			field.Pos(),
		)
		param.Constraints, param.ItemConstraints = parameterValidationConstraints(
			schema,
			tag,
			name,
			route,
			diags,
			file,
			line,
		)
		if defaultText, exists := parameterDefault(tag, options); exists {
			if schema.Type == facts.TypeArray || schema.Type == facts.TypeMap || schema.Type == facts.TypeObject {
				if diags != nil {
					if location == "form" {
						diags.RequestBodyUnresolved(
							name,
							route.Method,
							untypedRouteLabel(route),
							"structured form field default cannot be represented losslessly",
							file,
							line,
						)
					} else {
						diags.RequestParameterUnresolved(
							name,
							route.Method,
							untypedRouteLabel(route),
							"structured parameter default cannot be represented losslessly",
							file,
							line,
						)
					}
				}
			} else {
				param.Default = literalForParameter(defaultText, schema)
			}
		}
		if location != "form" {
			param.Description = a.fieldDescription(field)
		}
		if reason := applyParameterSerialization(&param, tag, options); reason != "" && diags != nil {
			diags.RequestParameterUnresolved(
				name,
				route.Method,
				untypedRouteLabel(route),
				reason,
				file,
				line,
			)
		}
		out = append(out, param)
	}
	return out, true
}

func parameterWireName(tag reflect.StructTag, fallback, location string) (string, []string, bool) {
	key := "form"
	switch location {
	case "header":
		key = "header"
	case "path":
		key = "uri"
	}
	raw, ok := tag.Lookup(key)
	if !ok || raw == "" {
		return fallback, nil, false
	}
	parts := strings.Split(raw, ",")
	name := strings.TrimSpace(parts[0])
	if name == "-" {
		return "", nil, true
	}
	if name == "" {
		name = fallback
	}
	return name, parts[1:], false
}

func (a *Analyzer) parameterType(t gotypes.Type, tag reflect.StructTag) (facts.Type, bool) {
	if t == nil {
		return facts.Type{}, false
	}
	switch value := gotypes.Unalias(t).(type) {
	case *gotypes.Pointer:
		return a.parameterType(value.Elem(), tag)
	case *gotypes.Slice:
		element, ok := a.parameterType(value.Elem(), reflect.StructTag(""))
		if !ok {
			return facts.Type{}, false
		}
		return facts.ArrayType(element), true
	case *gotypes.Array:
		element, ok := a.parameterType(value.Elem(), reflect.StructTag(""))
		if !ok {
			return facts.Type{}, false
		}
		return facts.ArrayType(element), true
	case *gotypes.Map:
		key, keyOK := a.parameterType(value.Key(), reflect.StructTag(""))
		item, itemOK := a.parameterType(value.Elem(), reflect.StructTag(""))
		if !keyOK || !itemOK {
			return facts.Type{}, false
		}
		return facts.MapTypeOf(key, item), true
	case *gotypes.Named:
		object := value.Obj()
		if object != nil && object.Pkg() != nil {
			switch {
			case object.Pkg().Path() == "github.com/google/uuid" && object.Name() == "UUID":
				return facts.WellKnownType(facts.WellKnownUUID), true
			case object.Pkg().Path() == "time" && object.Name() == "Time":
				if tag.Get("time_format") == "2006-01-02" {
					return facts.WellKnownType(facts.WellKnownDate), true
				}
				return facts.WellKnownType(facts.WellKnownDateTime), true
			case object.Pkg().Path() == "mime/multipart" && object.Name() == "FileHeader":
				return facts.PrimitiveType(facts.BytesPrim()), true
			}
			if _, basic := gotypes.Unalias(value.Underlying()).(*gotypes.Basic); basic {
				if members := a.namedStringEnumMembers(value); len(members) > 0 {
					return facts.EnumType(members), true
				}
				return a.parameterType(value.Underlying(), tag)
			}
			if _, structure := gotypes.Unalias(value.Underlying()).(*gotypes.Struct); structure {
				return facts.NamedType(a.qualifiedSchemaID(object.Pkg().Path(), object.Name())), true
			}
		}
		return a.parameterType(value.Underlying(), tag)
	case *gotypes.Basic:
		switch value.Kind() {
		case gotypes.String:
			return facts.PrimitiveType(facts.StringPrim()), true
		case gotypes.Bool:
			return facts.PrimitiveType(facts.BoolPrim()), true
		case gotypes.Int8:
			return facts.PrimitiveType(facts.IntPrim(8, true)), true
		case gotypes.Int16:
			return facts.PrimitiveType(facts.IntPrim(16, true)), true
		case gotypes.Int32:
			return facts.PrimitiveType(facts.IntPrim(32, true)), true
		case gotypes.Int, gotypes.Int64:
			return facts.PrimitiveType(facts.IntPrim(64, true)), true
		case gotypes.Uint8:
			return facts.PrimitiveType(facts.IntPrim(8, false)), true
		case gotypes.Uint16:
			return facts.PrimitiveType(facts.IntPrim(16, false)), true
		case gotypes.Uint32:
			return facts.PrimitiveType(facts.IntPrim(32, false)), true
		case gotypes.Uint, gotypes.Uint64:
			return facts.PrimitiveType(facts.IntPrim(64, false)), true
		case gotypes.Float32:
			return facts.PrimitiveType(facts.FloatPrim(32)), true
		case gotypes.Float64:
			return facts.PrimitiveType(facts.FloatPrim(64)), true
		}
	}
	return facts.Type{}, false
}

func (a *Analyzer) packageStringEnumConsts(pkg *gotypes.Package) map[*gotypes.TypeName][]*gotypes.Const {
	if indexed, ok := a.enumConstsByPkg[pkg]; ok {
		return indexed
	}

	indexed := map[*gotypes.TypeName][]*gotypes.Const{}
	scope := pkg.Scope()
	for _, name := range scope.Names() {
		constantObject, ok := scope.Lookup(name).(*gotypes.Const)
		if !ok || constantObject.Val() == nil || constantObject.Val().Kind() != constant.String {
			continue
		}
		namedType, ok := gotypes.Unalias(constantObject.Type()).(*gotypes.Named)
		if !ok || namedType.Obj() == nil {
			continue
		}
		indexed[namedType.Obj()] = append(indexed[namedType.Obj()], constantObject)
	}

	if a.enumConstsByPkg == nil {
		a.enumConstsByPkg = map[*gotypes.Package]map[*gotypes.TypeName][]*gotypes.Const{}
	}
	a.enumConstsByPkg[pkg] = indexed
	return indexed
}

func (a *Analyzer) namedStringEnumMembers(named *gotypes.Named) []string {
	if named == nil || named.Obj() == nil || named.Obj().Pkg() == nil {
		return nil
	}
	basic, ok := gotypes.Unalias(named.Underlying()).(*gotypes.Basic)
	if !ok || basic.Kind() != gotypes.String {
		return nil
	}
	consts := a.packageStringEnumConsts(named.Obj().Pkg())[named.Obj()]
	if len(consts) == 0 {
		return []string{}
	}
	out := make([]string, 0, len(consts))
	for _, constantObject := range consts {
		if !gotypes.Identical(constantObject.Type(), named) {
			continue
		}
		out = append(out, constant.StringVal(constantObject.Val()))
	}
	return out
}

// parameterRuleTarget names the one schema an enum or string format refines. A
// bound parameter carries its facts in `facts.ParamFact.Schema` and nowhere else,
// so a rule that cannot name which schema it refines cannot be applied.
type parameterRuleTarget int

const (
	// parameterRuleTargetNone is a rule that reaches no schema on this parameter.
	parameterRuleTargetNone parameterRuleTarget = iota
	// parameterRuleTargetSelf is the parameter's own schema.
	parameterRuleTargetSelf
	// parameterRuleTargetElement is an array's element or a map's value.
	parameterRuleTargetElement
)

// parameterRuleTargets is iterated instead of the grouping map, whose order Go randomizes.
//
// Only one of these can hold rules for any given parameter: parameterRuleTargetOf answers
// Self only for a scalar and Element only for a container, and the schema is one or
// the other. The loop does not lean on that, so a future target — a constrained map
// key, once a document can carry one — needs a line here and nothing else.
var parameterRuleTargets = [...]parameterRuleTarget{parameterRuleTargetSelf, parameterRuleTargetElement}

func (t parameterRuleTarget) label() string {
	switch t {
	case parameterRuleTargetSelf:
		return "the parameter itself"
	case parameterRuleTargetElement:
		return "the values inside the parameter"
	}
	return "nothing"
}

// parameterEnumRule is one enum a bound parameter's tag states, paired with the
// scope it was written at. text quotes the rule the way the author wrote it, tag key
// included, so a diagnostic about two of them points at two distinct places in the
// source even when the rules themselves are spelled identically.
type parameterEnumRule struct {
	scope  tags.Scope
	nested bool
	values []string
	text   string
}

// parameterRuleTargetOf resolves the one schema a rule written at the given scope replaces.
// Every scope has a single destination: nothing is attempted twice and nothing is
// recovered on failure, so the tag's own shape decides where its members land.
//
// A scope that reaches no schema is dropped in silence, which is already what a
// post-`dive` rule gets on a schema field. Two scopes reach nothing here. A `dive`
// on a scalar names a value the parameter does not have. `keys`…`endkeys` names one
// it does have, but an OpenAPI object key is a string and gnr8 does not yet emit
// `propertyNames` to constrain it, so lowering rejects a map whose key is anything
// but a plain string (`lower::is_openapi_map_key`) — a well-formed tag must not
// abort generation, so the rule is read and discarded until the document can carry
// it.
//
// Field scope on a container lowers to what the container holds. That is a rule
// rather than a rescue: `facts.Type` has no room for an enum beside an array or a
// map, so the members can only be describing the values, and reading them that way
// is one deterministic answer, not a choice between two.
func parameterRuleTargetOf(schema facts.Type, scope tags.Scope) parameterRuleTarget {
	container := schema.Type == facts.TypeArray || schema.Type == facts.TypeMap
	switch scope {
	case tags.ScopeField:
		if container {
			return parameterRuleTargetElement
		}
		return parameterRuleTargetSelf
	case tags.ScopeElement:
		if container {
			return parameterRuleTargetElement
		}
	}
	return parameterRuleTargetNone
}

func schemaWithEnum(schema facts.Type, values []string, target parameterRuleTarget) facts.Type {
	switch target {
	case parameterRuleTargetSelf:
		return facts.EnumType(values)
	case parameterRuleTargetElement:
		if schema.Type == facts.TypeArray {
			return facts.ArrayType(facts.EnumType(values))
		}
		if mapped, ok := schema.Of.(*facts.MapType); ok && mapped != nil {
			return facts.MapTypeOf(mapped.Key, facts.EnumType(values))
		}
	}
	return schema
}

// schemaWithParameterConstraints places each enum or well-known string format a
// bound parameter's enforced validation tags state onto the value that tag names.
//
// Two rules that land on the same value are a contradiction the extractor refuses to
// settle. Choosing between them would be a precedence rule, and a fact stated twice
// has no winner even when both spellings agree, so both are dropped and the
// parameter is reported rather than published with a guess.
func schemaWithParameterConstraints(
	schema facts.Type,
	tag reflect.StructTag,
	name string,
	route routes.Route,
	diags *diag.Accumulator,
	file string,
	line uint32,
) facts.Type {
	statedEnums := map[parameterRuleTarget][]parameterEnumRule{}
	for _, rule := range parameterEnumRules(tag) {
		if rule.nested {
			if diags != nil {
				diags.RequestParameterUnresolved(
					name,
					route.Method,
					untypedRouteLabel(route),
					"validation rule "+rule.text+" targets a nested value below the parameter IR's item layer",
					file,
					line,
				)
			}
			continue
		}
		target := parameterRuleTargetOf(schema, rule.scope)
		if target == parameterRuleTargetNone {
			continue
		}
		statedEnums[target] = append(statedEnums[target], rule)
	}
	statedFormats := map[parameterRuleTarget][]parameterFormatRule{}
	for _, rule := range parameterFormatRules(tag) {
		if rule.nested {
			if diags != nil {
				diags.RequestParameterUnresolved(
					name,
					route.Method,
					untypedRouteLabel(route),
					"validation rule "+rule.text+" targets a nested value below the parameter IR's item layer",
					file,
					line,
				)
			}
			continue
		}
		target := parameterRuleTargetOf(schema, rule.scope)
		if target == parameterRuleTargetNone {
			continue
		}
		statedFormats[target] = append(statedFormats[target], rule)
	}
	for _, target := range parameterRuleTargets {
		enumRules := statedEnums[target]
		formatRules := statedFormats[target]
		if len(enumRules) > 0 && len(formatRules) > 0 {
			if diags != nil {
				diags.RequestParameterAmbiguous(
					name,
					route.Method,
					untypedRouteLabel(route),
					"enum and format both constrain "+target.label()+" ("+renderEnumRules(enumRules)+", "+renderFormatRules(formatRules)+")",
					file,
					line,
				)
			}
			continue
		}
		switch {
		case len(enumRules) > 1:
			if diags != nil {
				diags.RequestParameterAmbiguous(
					name,
					route.Method,
					untypedRouteLabel(route),
					"enum stated more than once for "+target.label()+" ("+renderEnumRules(enumRules)+")",
					file,
					line,
				)
			}
		case len(enumRules) == 1:
			schema = schemaWithEnum(schema, enumRules[0].values, target)
		}
		switch {
		case len(formatRules) > 1:
			if diags != nil {
				diags.RequestParameterAmbiguous(
					name,
					route.Method,
					untypedRouteLabel(route),
					"format stated more than once for "+target.label()+" ("+renderFormatRules(formatRules)+")",
					file,
					line,
				)
			}
		case len(formatRules) == 1:
			var applied bool
			schema, applied = schemaWithWellKnownFormat(schema, formatRules[0].format, target)
			if !applied && diags != nil {
				diags.RequestParameterUnresolved(
					name,
					route.Method,
					untypedRouteLabel(route),
					"format "+strconv.Quote(formatRules[0].format)+" requires a string parameter at "+target.label(),
					file,
					line,
				)
			}
		}
	}
	return schema
}

type parameterFormatRule struct {
	scope  tags.Scope
	nested bool
	format string
	text   string
}

func parameterFormatRules(tag reflect.StructTag) []parameterFormatRule {
	rules := []parameterFormatRule{}
	for _, key := range []string{"binding", "validate"} {
		for _, token := range tags.Scoped(tag.Get(key)) {
			format := ""
			switch token.Text {
			case "uuid":
				format = facts.WellKnownUUID
			case "uri":
				format = facts.WellKnownURI
			}
			if format != "" {
				rules = append(rules, parameterFormatRule{scope: token.Scope, nested: token.Nested, format: format, text: quoteTagRule(key, token.Text)})
			}
		}
	}
	return rules
}

func schemaWithWellKnownFormat(schema facts.Type, format string, target parameterRuleTarget) (facts.Type, bool) {
	formatted := facts.WellKnownType(format)
	switch target {
	case parameterRuleTargetSelf:
		if isPrimitiveStringType(schema) {
			return formatted, true
		}
		return schema, schema.Type == facts.TypeWellKnown && schema.Of == format
	case parameterRuleTargetElement:
		if schema.Type == facts.TypeArray {
			element, ok := schema.Of.(*facts.Type)
			if ok && element != nil {
				updated, applied := schemaWithWellKnownFormat(*element, format, parameterRuleTargetSelf)
				if applied {
					return facts.ArrayType(updated), true
				}
			}
		}
		if mapped, ok := schema.Of.(*facts.MapType); ok && mapped != nil {
			updated, applied := schemaWithWellKnownFormat(mapped.Value, format, parameterRuleTargetSelf)
			if applied {
				return facts.MapTypeOf(mapped.Key, updated), true
			}
		}
	}
	return schema, false
}

func renderFormatRules(rules []parameterFormatRule) string {
	spellings := make([]string, 0, len(rules))
	for _, rule := range rules {
		spellings = append(spellings, rule.text)
	}
	return strings.Join(spellings, ", ")
}

// parameterEnumRules reads every enum a bound parameter's tag states. A `oneof` rule
// under `binding` or `validate` is the one source: they are one validation vocabulary
// written under two keys, read by the validator that enforces the constraint, so both
// are read as peers — neither outranks the other, and stating the enum in both is a
// contradiction rather than a preference.
func parameterEnumRules(tag reflect.StructTag) []parameterEnumRule {
	rules := []parameterEnumRule{}
	for _, key := range []string{"binding", "validate"} {
		for _, token := range tags.Scoped(tag.Get(key)) {
			value, ok := strings.CutPrefix(token.Text, "oneof=")
			if !ok {
				continue
			}
			if values := strings.Fields(strings.ReplaceAll(value, "|", " ")); len(values) > 0 {
				rules = append(rules, parameterEnumRule{scope: token.Scope, nested: token.Nested, values: values, text: quoteTagRule(key, token.Text)})
			}
		}
	}
	return rules
}

// quoteTagRule renders one rule as the author wrote it — `binding:"oneof=a b"` — so
// two rules that differ only in which tag key carries them still read as two.
func quoteTagRule(key, rule string) string {
	return key + `:"` + rule + `"`
}

func renderEnumRules(rules []parameterEnumRule) string {
	spellings := make([]string, 0, len(rules))
	for _, rule := range rules {
		spellings = append(spellings, rule.text)
	}
	return strings.Join(spellings, ", ")
}

type parameterConstraintRule struct {
	target  parameterRuleTarget
	keyword string
	size    *uint64
	number  *string
	text    string
}

// parameterValidationConstraints carries the validation rules that refine a
// parameter schema without changing its Go type. Field-scope rules apply to the
// parameter itself; rules after one dive apply to the array item or map value.
// The wire facts intentionally carry exactly one item layer: a second dive is
// not distinguishable in the shared tag scope and is therefore diagnosed by the
// rule-to-schema check instead of being guessed onto an arbitrary depth.
func parameterValidationConstraints(
	schema facts.Type,
	tag reflect.StructTag,
	name string,
	route routes.Route,
	diags *diag.Accumulator,
	file string,
	line uint32,
) (*facts.Constraints, *facts.Constraints) {
	bySlot := map[string][]parameterConstraintRule{}
	for _, key := range []string{"binding", "validate"} {
		for _, token := range tags.Scoped(tag.Get(key)) {
			ruleName, value, hasValue := strings.Cut(token.Text, "=")
			ruleName = strings.TrimSpace(ruleName)
			value = strings.TrimSpace(value)
			if ruleName == "required" && token.Scope == tags.ScopeField {
				continue
			}
			if parameterConstraintTokenHandledElsewhere(ruleName) {
				continue
			}
			if token.Nested {
				if diags != nil {
					diags.RequestParameterUnresolved(
						name,
						route.Method,
						untypedRouteLabel(route),
						"validation rule "+quoteTagRule(key, token.Text)+" targets a nested value below the parameter IR's item layer",
						file,
						line,
					)
				}
				continue
			}
			target, targetSchema, ok := parameterConstraintTarget(schema, token.Scope)
			if !ok {
				if diags != nil {
					diags.RequestParameterUnresolved(
						name,
						route.Method,
						untypedRouteLabel(route),
						"validation rule "+quoteTagRule(key, token.Text)+" targets a value whose constraints the parameter IR cannot represent",
						file,
						line,
					)
				}
				continue
			}
			rule, reason, recognized := parameterConstraintRuleFor(ruleName, value, hasValue, target, targetSchema)
			if !recognized {
				if diags != nil {
					diags.RequestParameterUnresolved(
						name,
						route.Method,
						untypedRouteLabel(route),
						"validation rule "+quoteTagRule(key, token.Text)+" is consumed by the binding validator but has no exact parameter IR representation",
						file,
						line,
					)
				}
				continue
			}
			if reason != "" {
				if diags != nil {
					diags.RequestParameterUnresolved(
						name,
						route.Method,
						untypedRouteLabel(route),
						"validation rule "+quoteTagRule(key, token.Text)+" cannot be represented: "+reason,
						file,
						line,
					)
				}
				continue
			}
			rule.text = quoteTagRule(key, token.Text)
			slot := strconv.Itoa(int(rule.target)) + "/" + rule.keyword
			bySlot[slot] = append(bySlot[slot], rule)
		}
	}

	self := &facts.Constraints{}
	item := &facts.Constraints{}
	slots := make([]string, 0, len(bySlot))
	for slot := range bySlot {
		slots = append(slots, slot)
	}
	sort.Strings(slots)
	for _, slot := range slots {
		rules := bySlot[slot]
		if len(rules) != 1 {
			if diags != nil {
				spellings := make([]string, 0, len(rules))
				for _, rule := range rules {
					spellings = append(spellings, rule.text)
				}
				diags.RequestParameterAmbiguous(
					name,
					route.Method,
					untypedRouteLabel(route),
					"constraint stated more than once for "+rules[0].target.label()+" ("+strings.Join(spellings, ", ")+")",
					file,
					line,
				)
			}
			continue
		}
		destination := self
		if rules[0].target == parameterRuleTargetElement {
			destination = item
		}
		applyParameterConstraintRule(destination, rules[0])
	}
	if constraintsEmpty(self) {
		self = nil
	}
	if constraintsEmpty(item) {
		item = nil
	}
	return self, item
}

func parameterConstraintTokenHandledElsewhere(name string) bool {
	switch name {
	case "omitempty", "oneof", "uuid", "uri":
		return true
	case "required":
		// Field-scope requiredness is carried by ParamFact.Required. Item-scope
		// required is handled here because a non-empty string has an exact schema.
		return false
	default:
		return false
	}
}

func parameterConstraintTarget(schema facts.Type, scope tags.Scope) (parameterRuleTarget, facts.Type, bool) {
	switch scope {
	case tags.ScopeField:
		return parameterRuleTargetSelf, schema, true
	case tags.ScopeElement:
		switch value := schema.Of.(type) {
		case *facts.Type:
			if schema.Type == facts.TypeArray && value != nil {
				return parameterRuleTargetElement, *value, true
			}
		case *facts.MapType:
			if schema.Type == facts.TypeMap && value != nil {
				return parameterRuleTargetElement, value.Value, true
			}
		}
	}
	return parameterRuleTargetNone, facts.Type{}, false
}

func parameterConstraintRuleFor(
	name string,
	value string,
	hasValue bool,
	target parameterRuleTarget,
	schema facts.Type,
) (parameterConstraintRule, string, bool) {
	rule := parameterConstraintRule{target: target}
	if name == "required" {
		if target == parameterRuleTargetSelf {
			return rule, "", true
		}
		if parameterSchemaIsStringLike(schema) {
			one := uint64(1)
			rule.keyword = "min_length"
			rule.size = &one
			return rule, "", true
		}
		return rule, "item requiredness is not a contiguous scalar constraint for " + schema.Type, true
	}
	if name != "min" && name != "max" && name != "gte" && name != "lte" && name != "gt" && name != "lt" {
		return rule, "", false
	}
	if !hasValue || value == "" {
		return rule, "a numeric bound value is required", true
	}
	if schema.Type == facts.TypeArray || schema.Type == facts.TypeMap || parameterSchemaIsStringLike(schema) {
		parsed, err := strconv.ParseUint(value, 10, 64)
		if err != nil {
			return rule, "size bounds must be non-negative integers", true
		}
		if name == "gt" {
			if parsed == math.MaxUint64 {
				return rule, "strict lower size bound overflows", true
			}
			parsed++
		}
		if name == "lt" {
			if parsed == 0 {
				return rule, "strict upper size bound has no satisfying non-negative size", true
			}
			parsed--
		}
		rule.size = &parsed
		lower := name == "min" || name == "gte" || name == "gt"
		switch schema.Type {
		case facts.TypeArray:
			if lower {
				rule.keyword = "min_items"
			} else {
				rule.keyword = "max_items"
			}
		case facts.TypeMap:
			if lower {
				rule.keyword = "min_properties"
			} else {
				rule.keyword = "max_properties"
			}
		default:
			if lower {
				rule.keyword = "min_length"
			} else {
				rule.keyword = "max_length"
			}
		}
		return rule, "", true
	}
	if parameterSchemaIsNumeric(schema) {
		parsed, err := strconv.ParseFloat(value, 64)
		if err != nil || math.IsInf(parsed, 0) || math.IsNaN(parsed) {
			return rule, "numeric bounds must be finite numeric literals", true
		}
		rule.number = &value
		switch name {
		case "min", "gte":
			rule.keyword = "minimum"
		case "max", "lte":
			rule.keyword = "maximum"
		case "gt":
			rule.keyword = "exclusive_minimum"
		case "lt":
			rule.keyword = "exclusive_maximum"
		}
		return rule, "", true
	}
	return rule, "the parameter type does not admit this bound", true
}

// parameterSchemaIsStringLike answers the same question the field-constraint
// reader answers in internal/types (`schemaIsStringLike`), and must keep answering
// it the same way: one struct can be bound as a parameter set and serialized as a
// body, so `binding:"uri,max=2048"` on a formatted string states one length bound
// whichever side reads it. A well-known format is a string that carries a format,
// and `maxLength` beside `format` is exactly how OpenAPI states that.
func parameterSchemaIsStringLike(schema facts.Type) bool {
	if schema.Type == facts.TypeWellKnown || schema.Type == facts.TypeEnum {
		return true
	}
	if schema.Type != facts.TypePrimitive {
		return false
	}
	primitive, ok := schema.Of.(*facts.Prim)
	return ok && primitive != nil &&
		(primitive.Prim == facts.PrimString || primitive.Prim == facts.PrimBytes)
}

func parameterSchemaIsNumeric(schema facts.Type) bool {
	if schema.Type != facts.TypePrimitive {
		return false
	}
	primitive, ok := schema.Of.(*facts.Prim)
	return ok && primitive != nil && (primitive.Prim == facts.PrimInt || primitive.Prim == facts.PrimFloat)
}

func applyParameterConstraintRule(constraints *facts.Constraints, rule parameterConstraintRule) {
	if constraints == nil {
		return
	}
	switch rule.keyword {
	case "min_length":
		constraints.MinLength = rule.size
	case "max_length":
		constraints.MaxLength = rule.size
	case "min_items":
		constraints.MinItems = rule.size
	case "max_items":
		constraints.MaxItems = rule.size
	case "min_properties":
		constraints.MinProperties = rule.size
	case "max_properties":
		constraints.MaxProperties = rule.size
	case "minimum":
		constraints.Minimum = rule.number
	case "maximum":
		constraints.Maximum = rule.number
	case "exclusive_minimum":
		constraints.ExclusiveMinimum = rule.number
	case "exclusive_maximum":
		constraints.ExclusiveMaximum = rule.number
	}
}

func constraintsEmpty(constraints *facts.Constraints) bool {
	return constraints == nil ||
		(constraints.MinLength == nil &&
			constraints.MaxLength == nil &&
			constraints.MinItems == nil &&
			constraints.MaxItems == nil &&
			constraints.MinProperties == nil &&
			constraints.MaxProperties == nil &&
			constraints.Minimum == nil &&
			constraints.Maximum == nil &&
			constraints.ExclusiveMinimum == nil &&
			constraints.ExclusiveMaximum == nil &&
			constraints.Pattern == nil &&
			len(constraints.EnumValues) == 0)
}

func parameterDefault(tag reflect.StructTag, options []string) (string, bool) {
	if value, ok := tag.Lookup("default"); ok {
		return value, true
	}
	for _, option := range options {
		if value, ok := strings.CutPrefix(strings.TrimSpace(option), "default="); ok {
			return value, true
		}
	}
	return "", false
}

func literalForParameter(value string, schema facts.Type) *facts.LiteralValue {
	if value == "null" {
		return &facts.LiteralValue{Type: "null"}
	}
	if schema.Type == facts.TypePrimitive {
		if primitive, ok := schema.Of.(*facts.Prim); ok && primitive != nil {
			switch primitive.Prim {
			case facts.PrimBool:
				if parsed, err := strconv.ParseBool(value); err == nil {
					return &facts.LiteralValue{Type: "bool", Value: parsed}
				}
			case facts.PrimInt, facts.PrimFloat:
				if _, err := strconv.ParseFloat(value, 64); err == nil {
					return &facts.LiteralValue{Type: "number", Value: value}
				}
			}
		}
	}
	return &facts.LiteralValue{Type: "string", Value: value}
}

func applyParameterSerialization(param *facts.ParamFact, tag reflect.StructTag, options []string) string {
	if param == nil {
		return ""
	}
	param.Style = tag.Get("style")
	if value := tag.Get("explode"); value != "" {
		if parsed, err := strconv.ParseBool(value); err == nil {
			param.Explode = boolPointer(parsed)
		}
	}
	if value := tag.Get("allowReserved"); value != "" {
		param.AllowReserved, _ = strconv.ParseBool(value)
	}
	collectionFormat := tag.Get("collection_format")
	for _, option := range options {
		if value, ok := strings.CutPrefix(strings.TrimSpace(option), "collection_format="); ok {
			collectionFormat = value
		}
	}
	if param.Schema.Type == facts.TypeArray {
		if param.Location == "query" {
			expectedStyle, expectedExplode, supported := queryCollectionSerialization(collectionFormat)
			if !supported {
				return "query array collection format " + strconv.Quote(collectionFormat) + " cannot be represented by the generated OpenAPI/SDK wire contract"
			}
			if param.Style == "" {
				param.Style = expectedStyle
			} else if collectionFormat != "" && param.Style != expectedStyle {
				return "query array style " + strconv.Quote(param.Style) + " conflicts with collection format " + strconv.Quote(collectionFormat)
			}
			if param.Explode == nil {
				param.Explode = boolPointer(expectedExplode)
			} else if collectionFormat != "" && *param.Explode != expectedExplode {
				return "query array explode value conflicts with collection format " + strconv.Quote(collectionFormat)
			}
		} else if param.Location == "header" {
			if collectionFormat != "" && collectionFormat != "csv" {
				return "header array collection format " + strconv.Quote(collectionFormat) + " cannot be represented by OpenAPI simple serialization"
			}
			if param.Style == "" {
				param.Style = "simple"
			}
			if param.Explode == nil {
				param.Explode = boolPointer(false)
			}
		}
	}
	return ""
}

func queryCollectionSerialization(collectionFormat string) (style string, explode bool, supported bool) {
	switch collectionFormat {
	case "", "multi":
		return "form", true, true
	case "csv":
		return "form", false, true
	case "ssv":
		return "spaceDelimited", false, true
	case "pipes":
		return "pipeDelimited", false, true
	default:
		return "", false, false
	}
}

// untypedRouteLabel renders the operation label (method + group-relative path)
// used in the untyped-query diagnostic. The machine-stable identity (param name +
// method + relative path) is preserved.
func untypedRouteLabel(route routes.Route) string {
	return route.Path
}

// --- expression helpers --------------------------------------------------

// stringArg returns the string value of the i-th call argument when it is a
// string literal.
func stringArg(call *ast.CallExpr, i int) (string, bool) {
	if i >= len(call.Args) {
		return "", false
	}
	lit, ok := call.Args[i].(*ast.BasicLit)
	if !ok || lit.Kind != token.STRING {
		return "", false
	}
	return strings.Trim(lit.Value, "`\""), true
}

// leafIdent returns the trailing identifier of a selector/ident expression, e.g.
// `http.StatusCreated` -> the `StatusCreated` ident; `StatusOK` -> itself.
func leafIdent(e ast.Expr) *ast.Ident {
	switch x := e.(type) {
	case *ast.SelectorExpr:
		return x.Sel
	case *ast.Ident:
		return x
	}
	return nil
}

func spanOf(fset *token.FileSet, pos token.Pos) facts.SourceSpan {
	file, line := positionOf(fset, pos)
	return facts.SourceSpan{File: file, StartLine: line, EndLine: line}
}

func positionOf(fset *token.FileSet, pos token.Pos) (string, uint32) {
	if fset == nil || !pos.IsValid() {
		return "", 0
	}
	p := fset.Position(pos)
	return p.Filename, uint32(p.Line)
}
