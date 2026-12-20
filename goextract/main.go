// Command goextract loads a target Go module with the official go/packages loader
// in full-type mode, extracts router-agnostic HTTP/schema facts, and prints a
// single deterministic sorted JSON facts document on stdout. Errors go to stderr
// with a non-zero exit (the Rust subprocess driver maps them to typed CoreError).
//
// Usage:
//
//	goextract <target-dir> [--route-package <pattern>] [--schema-package <pattern>] [--compact] [--include-loaded-modules] [--goroot <dir>] [--gomodcache <dir>]
//
// 02-01 extracts DTO struct/enum schemas + float64/free-form-map diagnostics.
// Routes/handlers (02-02) and the Rust ApiGraph/inspect (02-03) build on this.
package main

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"runtime"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"
	"unicode/utf8"

	"github.com/gnr8/goextract/internal/diag"
	"github.com/gnr8/goextract/internal/facts"
	"github.com/gnr8/goextract/internal/handlers"
	"github.com/gnr8/goextract/internal/load"
	"github.com/gnr8/goextract/internal/routes"
	"github.com/gnr8/goextract/internal/types"
	"golang.org/x/tools/go/packages"
)

func main() {
	if len(os.Args) < 2 {
		fmt.Fprintln(os.Stderr, "usage: goextract <target-dir> [--route-package <pattern>] [--schema-package <pattern>] [--compact] [--include-loaded-modules] [--goroot <dir>] [--gomodcache <dir>]")
		os.Exit(1)
	}
	targetDir := os.Args[1]
	scopes, err := parseScopes(os.Args[2:])
	if err != nil {
		fmt.Fprintln(os.Stderr, "goextract:", err)
		os.Exit(1)
	}

	if err := run(targetDir, scopes, os.Stdout); err != nil {
		fmt.Fprintln(os.Stderr, "goextract:", err)
		os.Exit(1)
	}
}

type packageScopes struct {
	routePatterns        []string
	schemaPatterns       []string
	compact              bool
	includeLoadedModules bool
	goroot               string
	gomodcache           string
}

func parseScopes(args []string) (packageScopes, error) {
	var scopes packageScopes
	for i := 0; i < len(args); i++ {
		switch args[i] {
		case "--route-package":
			i++
			if i >= len(args) {
				return scopes, fmt.Errorf("--route-package requires a pattern")
			}
			scopes.routePatterns = append(scopes.routePatterns, args[i])
		case "--schema-package":
			i++
			if i >= len(args) {
				return scopes, fmt.Errorf("--schema-package requires a pattern")
			}
			scopes.schemaPatterns = append(scopes.schemaPatterns, args[i])
		case "--compact":
			scopes.compact = true
		case "--include-loaded-modules":
			scopes.includeLoadedModules = true
		case "--goroot":
			i++
			if i >= len(args) {
				return scopes, fmt.Errorf("--goroot requires a directory")
			}
			scopes.goroot = args[i]
		case "--gomodcache":
			i++
			if i >= len(args) {
				return scopes, fmt.Errorf("--gomodcache requires a directory")
			}
			scopes.gomodcache = args[i]
		default:
			return scopes, fmt.Errorf("unknown argument %q", args[i])
		}
	}
	return scopes, nil
}

func mergeParsedFileHashes(results ...*load.Result) (map[string][32]byte, bool) {
	merged := make(map[string][32]byte)
	for _, res := range results {
		if res == nil {
			continue
		}
		if res.ParsedFileHashError {
			return nil, false
		}
		for k, v := range res.ParsedFileHashes {
			if prev, ok := merged[k]; ok && prev != v {
				return nil, false
			}
			merged[k] = v
		}
	}
	return merged, true
}

type goListModule struct {
	Path    string        `json:"Path"`
	Version string        `json:"Version"`
	Main    bool          `json:"Main"`
	Dir     string        `json:"Dir"`
	GoMod   string        `json:"GoMod"`
	Replace *goListModule `json:"Replace"`
}

type preLoadMetaSnap struct {
	modSum     [32]byte
	zipSum     [32]byte
	hasPartial bool
}

type extDepsLoadIntegrity struct {
	preLoadTime      time.Time
	parsedFileHashes map[string][32]byte
	preLoadModMeta   map[string]preLoadMetaSnap
	mustExistFiles   map[string]bool
	knownListedByDir map[string]map[string]bool
}

func tokenizeSimpleGoModLine(line string) []string {
	var tokens []string
	i := 0
	for i < len(line) {
		for i < len(line) && (line[i] == ' ' || line[i] == '\t' || line[i] == '\r') {
			i++
		}
		if i >= len(line) || (i+1 < len(line) && line[i] == '/' && line[i+1] == '/') {
			break
		}
		if line[i] == '(' || line[i] == ')' {
			tokens = append(tokens, line[i:i+1])
			i++
			continue
		}
		if line[i] == '"' || line[i] == '`' {
			quote := line[i]
			start := i
			i++
			for i < len(line) {
				if quote == '"' && line[i] == '\\' && i+1 < len(line) {
					i += 2
					continue
				}
				if line[i] == quote {
					i++
					break
				}
				i++
			}
			raw := line[start:i]
			if unq, err := strconv.Unquote(raw); err == nil {
				tokens = append(tokens, unq)
			} else {
				tokens = append(tokens, raw)
			}
			continue
		}
		start := i
		for i < len(line) && line[i] != ' ' && line[i] != '\t' && line[i] != '\r' && line[i] != '(' && line[i] != ')' {
			if i+1 < len(line) && line[i] == '/' && line[i+1] == '/' {
				break
			}
			i++
		}
		tokens = append(tokens, line[start:i])
	}
	return tokens
}

func parseGoModRequiresFromBytes(raw []byte) [][2]string {
	text := strings.TrimPrefix(string(raw), "\uFEFF")
	var reqs [][2]string
	var inReq, inRep bool
	addPair := func(path, ver string) {
		if path != "" && ver != "" && strings.HasPrefix(ver, "v") {
			reqs = append(reqs, [2]string{path, ver})
		}
	}
	for _, line := range strings.Split(text, "\n") {
		toks := tokenizeSimpleGoModLine(line)
		if len(toks) == 0 {
			continue
		}
		if inReq {
			if toks[0] == ")" {
				inReq = false
				continue
			}
			if len(toks) >= 2 {
				addPair(toks[0], toks[1])
			}
			continue
		}
		if inRep {
			if toks[0] == ")" {
				inRep = false
				continue
			}
			for j, t := range toks {
				if t == "=>" && j+2 < len(toks) {
					addPair(toks[j+1], toks[j+2])
				}
			}
			continue
		}
		switch toks[0] {
		case "require":
			if len(toks) == 2 && toks[1] == "(" {
				inReq = true
			} else if len(toks) >= 3 && toks[1] != "(" {
				addPair(toks[1], toks[2])
			} else if len(toks) >= 5 && toks[1] == "(" && toks[len(toks)-1] == ")" {
				addPair(toks[2], toks[3])
			}
		case "replace":
			if len(toks) == 2 && toks[1] == "(" {
				inRep = true
			} else {
				for j, t := range toks {
					if t == "=>" && j+2 < len(toks) {
						addPair(toks[j+1], toks[j+2])
					}
				}
			}
		}
	}
	return reqs
}

func collectGoWorkUseGoMods(targetDir string) ([]string, [][2]string) {
	gw := os.Getenv("GOWORK")
	if gw == "off" {
		return nil, nil
	}
	var goWorkPath string
	if gw != "" && gw != "auto" {
		if filepath.IsAbs(gw) {
			goWorkPath = gw
		} else {
			goWorkPath = filepath.Join(targetDir, gw)
		}
	} else {
		dir, err := filepath.Abs(targetDir)
		if err != nil {
			return nil, nil
		}
		for {
			cand := filepath.Join(dir, "go.work")
			if info, err := os.Stat(cand); err == nil && info.Mode().IsRegular() {
				goWorkPath = cand
				break
			}
			parent := filepath.Dir(dir)
			if parent == dir {
				break
			}
			dir = parent
		}
	}
	if goWorkPath == "" {
		return nil, nil
	}
	raw, ok := readRegularFileBytes(goWorkPath)
	if !ok {
		return nil, nil
	}
	gwDir := filepath.Dir(goWorkPath)
	text := strings.TrimPrefix(string(raw), "\uFEFF")
	var goMods []string
	var reps [][2]string
	var inUse, inRep bool
	addUse := func(rel string) {
		if rel == "" {
			return
		}
		d := rel
		if !filepath.IsAbs(d) {
			d = filepath.Join(gwDir, d)
		}
		goMods = append(goMods, filepath.Join(d, "go.mod"))
	}
	addRep := func(toks []string) {
		for j, t := range toks {
			if t == "=>" && j+2 < len(toks) && strings.HasPrefix(toks[j+2], "v") {
				reps = append(reps, [2]string{toks[j+1], toks[j+2]})
			}
		}
	}
	for _, line := range strings.Split(text, "\n") {
		toks := tokenizeSimpleGoModLine(line)
		if len(toks) == 0 {
			continue
		}
		if inUse {
			if toks[0] == ")" {
				inUse = false
				continue
			}
			addUse(toks[0])
			continue
		}
		if inRep {
			if toks[0] == ")" {
				inRep = false
				continue
			}
			addRep(toks)
			continue
		}
		switch toks[0] {
		case "use":
			if len(toks) == 2 && toks[1] == "(" {
				inUse = true
			} else if len(toks) >= 2 && toks[1] != "(" {
				addUse(toks[1])
			} else if len(toks) >= 4 && toks[1] == "(" && toks[len(toks)-1] == ")" {
				addUse(toks[2])
			}
		case "replace":
			if len(toks) == 2 && toks[1] == "(" {
				inRep = true
			} else {
				addRep(toks)
			}
		}
	}
	return goMods, reps
}

func snapshotGoModRequiresMeta(targetDir, gomodcache string) map[string]preLoadMetaSnap {
	out := make(map[string]preLoadMetaSnap)
	if gomodcache == "" {
		return out
	}
	var seedGoMods []string
	if dir, err := filepath.Abs(targetDir); err == nil {
		for {
			cand := filepath.Join(dir, "go.mod")
			if info, err := os.Stat(cand); err == nil && info.Mode().IsRegular() {
				seedGoMods = append(seedGoMods, cand)
				break
			}
			parent := filepath.Dir(dir)
			if parent == dir {
				break
			}
			dir = parent
		}
	}
	workMods, workReps := collectGoWorkUseGoMods(targetDir)
	seedGoMods = append(seedGoMods, workMods...)

	var queue [][2]string
	queue = append(queue, workReps...)
	seenSeed := make(map[string]bool)
	for _, gm := range seedGoMods {
		clean := filepath.Clean(gm)
		if seenSeed[clean] {
			continue
		}
		seenSeed[clean] = true
		if raw, ok := readRegularFileBytes(clean); ok {
			queue = append(queue, parseGoModRequiresFromBytes(raw)...)
		}
	}
	visitedBases := make(map[string]bool)
	for len(queue) > 0 {
		mv := queue[len(queue)-1]
		queue = queue[:len(queue)-1]
		base := "cache/download/" + escapeGoModCacheString(mv[0]) + "/@v/" + escapeGoModCacheString(mv[1])
		if visitedBases[base] {
			continue
		}
		visitedBases[base] = true
		segs, ok := validRelSegments(base)
		if !ok {
			continue
		}
		fullBase := filepath.Join(append([]string{gomodcache}, segs...)...)
		_, partialErr := os.Lstat(fullBase + ".partial")
		hasPartial := partialErr == nil || !os.IsNotExist(partialErr)
		modBytes, modOK := readRegularFileBytes(fullBase + ".mod")
		zipBytes, zipOK := readRegularFileBytes(fullBase + ".ziphash")
		if modOK {
			queue = append(queue, parseGoModRequiresFromBytes(modBytes)...)
		}
		if modOK && zipOK {
			out[base] = preLoadMetaSnap{
				modSum:     sha256.Sum256(modBytes),
				zipSum:     sha256.Sum256(zipBytes),
				hasPartial: hasPartial,
			}
		}
	}
	return out
}

func listModuleBuildList(targetDir string) ([]goListModule, bool) {
	cmd := exec.Command("go", "list", "-m", "-json", "-e", "all")
	cmd.Dir = targetDir
	cmd.Env = append(os.Environ(), "GOPROXY=off")
	out, err := cmd.Output()
	if err != nil {
		return nil, false
	}
	dec := json.NewDecoder(bytes.NewReader(out))
	var mods []goListModule
	for {
		var m goListModule
		if err := dec.Decode(&m); err != nil {
			if err == io.EOF {
				break
			}
			return nil, false
		}
		mods = append(mods, m)
	}
	return mods, true
}

func patternMayMatchGoModule(pattern, modPath string) bool {
	if pattern == "all" || pattern == "std" || pattern == "cmd" || pattern == "..." || strings.HasPrefix(pattern, "...") {
		return true
	}
	if pattern == "." || strings.HasPrefix(pattern, "./") || pattern == ".." || strings.HasPrefix(pattern, "../") {
		return false
	}
	if idx := strings.Index(pattern, "..."); idx >= 0 {
		head := pattern[:idx]
		trimmed := strings.TrimSuffix(head, "/")
		if trimmed == "" {
			return true
		}
		return strings.HasPrefix(modPath, head) ||
			modPath == trimmed ||
			strings.HasPrefix(modPath, trimmed+"/") ||
			strings.HasPrefix(trimmed, modPath+"/")
	}
	return pattern == modPath || strings.HasPrefix(pattern, modPath+"/")
}

func hasUncacheableRemoteWildcard(scopes packageScopes, buildList []goListModule) bool {
	allPats := append(append([]string(nil), scopes.routePatterns...), scopes.schemaPatterns...)
	for _, pat := range allPats {
		if pat == "all" || pat == "std" || pat == "cmd" {
			return true
		}
		if !strings.Contains(pat, "...") || pat == "." || strings.HasPrefix(pat, "./") || pat == ".." || strings.HasPrefix(pat, "../") {
			continue
		}
		for _, m := range buildList {
			if m.Main {
				continue
			}
			eff := &m
			if m.Replace != nil {
				eff = m.Replace
			}
			if eff.Version != "" && patternMayMatchGoModule(pat, m.Path) {
				return true
			}
		}
	}
	return false
}

func collectListedExternalFiles(goroot, gomodcache string, results ...*load.Result) (map[string]bool, map[string]map[string]bool) {
	cleanAndEval := func(p string) (string, string) {
		if p == "" {
			return "", ""
		}
		c := filepath.Clean(p)
		e, err := filepath.EvalSymlinks(c)
		if err != nil {
			return c, ""
		}
		return c, filepath.Clean(e)
	}
	cleanGoroot, evalGoroot := cleanAndEval(goroot)
	cleanMod, evalMod := cleanAndEval(gomodcache)
	isExternal := func(p string) bool {
		c := filepath.Clean(p)
		return (cleanGoroot != "" && isPathUnderDir(c, cleanGoroot)) ||
			(evalGoroot != "" && isPathUnderDir(c, evalGoroot)) ||
			(cleanMod != "" && isPathUnderDir(c, cleanMod)) ||
			(evalMod != "" && isPathUnderDir(c, evalMod))
	}
	mustExist := make(map[string]bool)
	knownByDir := make(map[string]map[string]bool)
	recordKnown := func(dir, file string) {
		if dir == "" || file == "" {
			return
		}
		cDir := filepath.Clean(dir)
		if !isExternal(cDir) {
			return
		}
		if knownByDir[cDir] == nil {
			knownByDir[cDir] = make(map[string]bool)
		}
		knownByDir[cDir][filepath.Base(file)] = true
		if eDir, err := filepath.EvalSymlinks(cDir); err == nil && eDir != "" {
			ceDir := filepath.Clean(eDir)
			if knownByDir[ceDir] == nil {
				knownByDir[ceDir] = make(map[string]bool)
			}
			knownByDir[ceDir][filepath.Base(file)] = true
		}
	}
	recordMust := func(file string) {
		if file == "" || !isExternal(file) {
			return
		}
		c := filepath.Clean(file)
		mustExist[c] = true
	}
	visited := map[*packages.Package]bool{}
	var visit func(*packages.Package)
	visit = func(pkg *packages.Package) {
		if pkg == nil || visited[pkg] {
			return
		}
		visited[pkg] = true
		if pkg.Dir != "" && isExternal(pkg.Dir) {
			cDir := filepath.Clean(pkg.Dir)
			if knownByDir[cDir] == nil {
				knownByDir[cDir] = make(map[string]bool)
			}
			if eDir, err := filepath.EvalSymlinks(cDir); err == nil && eDir != "" {
				ceDir := filepath.Clean(eDir)
				if knownByDir[ceDir] == nil {
					knownByDir[ceDir] = make(map[string]bool)
				}
			}
		}
		for _, f := range pkg.GoFiles {
			if isGoModuleInputFile(filepath.Base(f)) {
				recordMust(f)
			}
			recordKnown(filepath.Dir(f), f)
		}
		for _, f := range pkg.OtherFiles {
			if isGoModuleInputFile(filepath.Base(f)) {
				recordMust(f)
			}
			recordKnown(filepath.Dir(f), f)
		}
		for _, f := range pkg.IgnoredFiles {
			if isGoModuleInputFile(filepath.Base(f)) {
				recordMust(f)
			}
			recordKnown(filepath.Dir(f), f)
		}
		for _, imp := range pkg.Imports {
			visit(imp)
		}
	}
	for _, res := range results {
		if res == nil {
			continue
		}
		for _, pkg := range res.Packages {
			visit(pkg)
		}
	}
	return mustExist, knownByDir
}

func mergeOverlappingRemoteModules(
	gomodcache string,
	buildList []goListModule,
	loadedPackagePaths []string,
	gomodcacheRelDirs []string,
	gomodcacheMetaRelPaths []string,
) ([]string, []string, []string) {
	if gomodcache == "" || len(buildList) == 0 || len(loadedPackagePaths) == 0 {
		return gomodcacheRelDirs, gomodcacheMetaRelPaths, nil
	}
	seenDirs := make(map[string]bool, len(gomodcacheRelDirs))
	for _, d := range gomodcacheRelDirs {
		seenDirs[d] = true
	}
	seenMeta := make(map[string]bool, len(gomodcacheMetaRelPaths))
	for _, m := range gomodcacheMetaRelPaths {
		seenMeta[m] = true
	}
	seenShadow := make(map[string]bool)

	for _, pkgPath := range loadedPackagePaths {
		for _, m := range buildList {
			if m.Main {
				continue
			}
			if pkgPath != m.Path && !strings.HasPrefix(pkgPath, m.Path+"/") {
				continue
			}
			eff := &m
			if m.Replace != nil {
				eff = m.Replace
			}
			if eff.Version == "" || (eff.Dir == "" && eff.GoMod == "") {
				continue
			}
			escPath := escapeGoModCacheString(eff.Path)
			escVer := escapeGoModCacheString(eff.Version)
			metaBase := "cache/download/" + escPath + "/@v/" + escVer
			seenMeta[metaBase] = true

			modRootRel := escPath + "@" + escVer
			if segs, ok := validRelSegments(modRootRel); ok {
				modRootAbs := filepath.Join(append([]string{gomodcache}, segs...)...)
				if info, err := os.Stat(modRootAbs); err == nil && info.IsDir() {
					seenDirs[modRootRel] = true
				} else {
					seenShadow[modRootRel] = true
				}
			}
			relSub := strings.TrimPrefix(strings.TrimPrefix(pkgPath, m.Path), "/")
			if relSub != "" {
				cur := modRootRel
				for _, seg := range strings.Split(relSub, "/") {
					if seg == "" {
						continue
					}
					cur += "/" + seg
					seenShadow[cur] = true
				}
			}
		}
	}

	dirsOut := make([]string, 0, len(seenDirs))
	for d := range seenDirs {
		dirsOut = append(dirsOut, d)
	}
	sort.Strings(dirsOut)

	metaOut := make([]string, 0, len(seenMeta))
	for m := range seenMeta {
		metaOut = append(metaOut, m)
	}
	sort.Strings(metaOut)

	shadowOut := make([]string, 0, len(seenShadow))
	for s := range seenShadow {
		shadowOut = append(shadowOut, s)
	}
	sort.Strings(shadowOut)
	return dirsOut, metaOut, shadowOut
}

// run loads the module, builds the facts document, and writes JSON to w. Any hard
// loader failure is returned as an error; per-package load errors become
// diagnostics (GO-06) so a partial graph is never silently emitted.
func run(targetDir string, scopes packageScopes, w *os.File) error {
	var (
		preLoadTime    time.Time
		preLoadModMeta map[string]preLoadMetaSnap
	)
	loadFn := load.Load
	if scopes.includeLoadedModules {
		loadFn = load.LoadWithHashes
		preLoadTime = time.Now()
		preLoadModMeta = snapshotGoModRequiresMeta(targetDir, scopes.gomodcache)
	}
	routeRes, err := loadFn(targetDir, scopes.routePatterns...)
	if err != nil {
		return err
	}
	schemaRes := routeRes
	if !sameStrings(scopes.routePatterns, scopes.schemaPatterns) {
		schemaRes, err = loadFn(targetDir, scopes.schemaPatterns...)
		if err != nil {
			return err
		}
	}

	var (
		buildList   []goListModule
		buildListOK bool
		buildListWg sync.WaitGroup
	)
	if scopes.includeLoadedModules {
		buildListWg.Add(1)
		go func() {
			defer buildListWg.Done()
			buildList, buildListOK = listModuleBuildList(targetDir)
		}()
	}

	var (
		loadedModules                  []string
		loadedPackageDirs              []string
		loadedGorootRelDirs            []string
		loadedGomodcacheRelDirs        []string
		loadedGomodcacheMetaRelPaths   []string
		loadedGomodcacheShadowRelPaths []string
		loadedExternalDepsDigest       string
		loadedPackagePaths             []string
		loadedHasCgo                   bool
		loadedHasAdjustedPositions     bool
		extDigestBefore                string
		integrity                      *extDepsLoadIntegrity
	)

	diags := diag.New()
	addLoadDiagnostics(routeRes, diags)
	if schemaRes != routeRes {
		addLoadDiagnostics(schemaRes, diags)
	}

	module := moduleOf(routeRes)
	if module == "" {
		module = moduleOf(schemaRes)
	}

	// Schema extraction and route/handler indexing may only run concurrently when
	// routeRes and schemaRes are distinct go/packages loads with disjoint go/types
	// graphs. Sharing one go/types graph across goroutines races on lazy generic
	// alias expansion inside go/types.Unalias.
	var (
		schemas    []facts.SchemaFact
		analyzer   *handlers.Analyzer
		recognized []routes.Route
	)
	if schemaRes == routeRes {
		schemas = types.Extract(schemaRes, diags)
		analyzer = handlers.NewAnalyzer(routeRes, module, diags)
		recognized = routes.RecognizeWithDiagnostics(routeRes, diags)
	} else {
		typeDiags := diag.New()
		routeDiags := diag.New()
		var wg sync.WaitGroup
		wg.Add(2)
		go func() {
			defer wg.Done()
			schemas = types.Extract(schemaRes, typeDiags)
		}()
		go func() {
			defer wg.Done()
			analyzer = handlers.NewAnalyzer(routeRes, module, routeDiags)
			recognized = routes.RecognizeWithDiagnostics(routeRes, routeDiags)
		}()
		wg.Wait()
		mergeDiagnostics(diags, typeDiags)
		mergeDiagnostics(diags, routeDiags)
	}

	analyzer.ReportRouteHandlerCollisions(recognized, diags)
	routeFacts, syntheticSchemas := buildRoutes(analyzer, recognized, diags)
	schemas = append(schemas, syntheticSchemas...)

	if scopes.includeLoadedModules {
		buildListWg.Wait()
		loadedPackageDirs = loadedPackageDirsOf(scopes.goroot, scopes.gomodcache, routeRes, schemaRes)
		loadedGorootRelDirs, loadedGomodcacheRelDirs, loadedGomodcacheMetaRelPaths = loadedExternalRootRelDirsOf(scopes.goroot, scopes.gomodcache, routeRes, schemaRes)
		loadedPackagePaths = loadedPackagePathsOf(routeRes, schemaRes)
		if buildListOK {
			loadedGomodcacheRelDirs, loadedGomodcacheMetaRelPaths, loadedGomodcacheShadowRelPaths = mergeOverlappingRemoteModules(
				scopes.gomodcache,
				buildList,
				loadedPackagePaths,
				loadedGomodcacheRelDirs,
				loadedGomodcacheMetaRelPaths,
			)
		}
		loadedHasCgo = loadedHasCgoOf(scopes.goroot, routeRes, schemaRes)
		loadedHasAdjustedPositions = loadedHasAdjustedPositionsOf(scopes.goroot, routeRes, schemaRes)
		if len(routeRes.Errors) == 0 && len(schemaRes.Errors) == 0 {
			loadedModules = loadedModulesOf(routeRes, schemaRes)
		}
		parsedHashes, parsedHashesOK := mergeParsedFileHashes(routeRes, schemaRes)
		if buildListOK && parsedHashesOK && !hasUncacheableRemoteWildcard(scopes, buildList) {
			mustExist, knownByDir := collectListedExternalFiles(scopes.goroot, scopes.gomodcache, routeRes, schemaRes)
			integrity = &extDepsLoadIntegrity{
				preLoadTime:      preLoadTime,
				parsedFileHashes: parsedHashes,
				preLoadModMeta:   preLoadModMeta,
				mustExistFiles:   mustExist,
				knownListedByDir: knownByDir,
			}
			extDigestBefore = computeExternalDepsDigest(
				scopes.goroot,
				loadedGorootRelDirs,
				scopes.gomodcache,
				loadedGomodcacheRelDirs,
				loadedGomodcacheMetaRelPaths,
				loadedPackagePaths,
				loadedGomodcacheShadowRelPaths,
				integrity,
			)
			if extDigestBefore != "" {
				extDigestAfter := computeExternalDepsDigest(
					scopes.goroot,
					loadedGorootRelDirs,
					scopes.gomodcache,
					loadedGomodcacheRelDirs,
					loadedGomodcacheMetaRelPaths,
					loadedPackagePaths,
					loadedGomodcacheShadowRelPaths,
					integrity,
				)
				if extDigestAfter == extDigestBefore {
					loadedExternalDepsDigest = extDigestBefore
				}
			}
		}
	}

	doc := facts.GoFacts{
		Module: module,
		// The toolchain this binary was COMPILED with, which is not necessarily the one
		// `go/packages` shells out to: go/types admits only the language version the
		// application was built with, so a helper older than the module it reads reports
		// every package gated on the newer release as a load error while still exiting 0.
		// Reporting the toolchain lets the host compare the two and refuse the facts
		// rather than publish an extraction it knows is incomplete.
		ExtractorToolchain:             runtime.Version(),
		LoadedModules:                  loadedModules,
		LoadedPackageDirs:              loadedPackageDirs,
		LoadedGorootRelDirs:            loadedGorootRelDirs,
		LoadedGomodcacheRelDirs:        loadedGomodcacheRelDirs,
		LoadedGomodcacheMetaRelPaths:   loadedGomodcacheMetaRelPaths,
		LoadedGomodcacheShadowRelPaths: loadedGomodcacheShadowRelPaths,
		LoadedExternalDepsDigest:       loadedExternalDepsDigest,
		LoadedPackagePaths:             loadedPackagePaths,
		LoadedHasCgo:                   loadedHasCgo,
		LoadedHasAdjustedPositions:     loadedHasAdjustedPositions,
		Routes:                         routeFacts,
		Schemas:                        schemas,
		Diagnostics:                    diags.Items(),
	}

	if scopes.compact {
		return facts.MarshalCompact(doc, w)
	}
	return facts.Marshal(doc, w)
}

func mergeDiagnostics(dst, src *diag.Accumulator) {
	dst.Append(src.Items())
}

func loadedModulesOf(results ...*load.Result) []string {
	seen := map[string]bool{}
	visited := map[*packages.Package]bool{}
	var visit func(*packages.Package)
	visit = func(pkg *packages.Package) {
		if pkg == nil || visited[pkg] {
			return
		}
		visited[pkg] = true
		if pkg.Module != nil {
			if pkg.Module.Path != "" {
				seen[pkg.Module.Path] = true
			}
			if pkg.Module.Replace != nil && pkg.Module.Replace.Path != "" {
				seen[pkg.Module.Replace.Path] = true
			}
		}
		for _, imp := range pkg.Imports {
			visit(imp)
		}
	}
	for _, res := range results {
		if res == nil {
			continue
		}
		for _, pkg := range res.Packages {
			visit(pkg)
		}
	}
	out := make([]string, 0, len(seen))
	for mod := range seen {
		out = append(out, mod)
	}
	sort.Strings(out)
	return out
}

func isPathUnderDir(path, root string) bool {
	if root == "" {
		return false
	}
	cleanPath := filepath.Clean(path)
	cleanRoot := filepath.Clean(root)
	rel, err := filepath.Rel(cleanRoot, cleanPath)
	if err != nil {
		return false
	}
	if rel == "." {
		return true
	}
	return rel != ".." && !strings.HasPrefix(rel, ".."+string(os.PathSeparator))
}

// loadedPackageDirsOf returns the distinct source directories of every loaded package outside
// `goroot` and immutable versioned remote module-cache directories under `gomodcache`.
//
// Reporting every non-GOROOT, non-GOMODCACHE directory (including main-module, local-replace,
// vendored, and non-module `command-line-arguments` packages regardless of whether `targetDir` is a
// subdirectory of the module root) guarantees the host verifies every local or vendored source dir
// against its walked directories.
func loadedPackageDirsOf(goroot, gomodcache string, results ...*load.Result) []string {
	cleanAndEval := func(dir string) (string, string) {
		if dir == "" {
			return "", ""
		}
		clean := filepath.Clean(dir)
		eval := ""
		if resolved, err := filepath.EvalSymlinks(clean); err == nil {
			eval = filepath.Clean(resolved)
		}
		return clean, eval
	}
	cleanGoroot, evalGoroot := cleanAndEval(goroot)
	cleanGomodcache, evalGomodcache := cleanAndEval(gomodcache)

	isUnder := func(clean, base, evalBase string) bool {
		if base == "" {
			return false
		}
		if isPathUnderDir(clean, base) {
			return true
		}
		return evalBase != "" && isPathUnderDir(clean, evalBase)
	}
	isRemoteCachedModule := func(pkg *packages.Package) bool {
		if cleanGomodcache == "" || pkg.Module == nil {
			return false
		}
		if pkg.Module.Main {
			return false
		}
		if pkg.Module.Replace != nil && pkg.Module.Replace.Version == "" {
			return false
		}
		return pkg.Module.Version != ""
	}

	seen := map[string]bool{}
	visited := map[*packages.Package]bool{}
	recordDir := func(pkg *packages.Package, dir string) {
		if dir == "" {
			return
		}
		clean := filepath.Clean(dir)
		if isUnder(clean, cleanGoroot, evalGoroot) {
			return
		}
		if isRemoteCachedModule(pkg) && isUnder(clean, cleanGomodcache, evalGomodcache) {
			return
		}
		seen[clean] = true
	}
	var visit func(*packages.Package)
	visit = func(pkg *packages.Package) {
		if pkg == nil || visited[pkg] {
			return
		}
		visited[pkg] = true
		recordDir(pkg, pkg.Dir)
		for _, f := range pkg.GoFiles {
			recordDir(pkg, filepath.Dir(f))
		}
		for _, f := range pkg.OtherFiles {
			recordDir(pkg, filepath.Dir(f))
		}
		for _, imp := range pkg.Imports {
			visit(imp)
		}
	}
	for _, res := range results {
		if res == nil {
			continue
		}
		for _, pkg := range res.Packages {
			visit(pkg)
		}
	}
	out := make([]string, 0, len(seen))
	for dir := range seen {
		out = append(out, dir)
	}
	sort.Strings(out)
	return out
}

// escapeGoModCacheString matches `golang.org/x/mod/module.EscapePath`/`EscapeVersion`:
// uppercase ASCII letters `A`-`Z` become `!` followed by their lowercase equivalent.
func escapeGoModCacheString(s string) string {
	var b strings.Builder
	b.Grow(len(s))
	for i := 0; i < len(s); i++ {
		c := s[i]
		if c >= 'A' && c <= 'Z' {
			b.WriteByte('!')
			b.WriteByte(c + ('a' - 'A'))
		} else {
			b.WriteByte(c)
		}
	}
	return b.String()
}

// loadedExternalRootRelDirsOf returns the distinct sorted slash-separated directories under
// `goroot` and `gomodcache` (for versioned remote cached modules) plus the `cache/download/...`
// metadata path prefixes (`<base>` for `<base>.mod`, `<base>.ziphash`, `<base>.partial`) that
// contributed to the loaded transitive closure.
func loadedExternalRootRelDirsOf(goroot, gomodcache string, results ...*load.Result) ([]string, []string, []string) {
	cleanAndEval := func(dir string) (string, string) {
		if dir == "" {
			return "", ""
		}
		clean := filepath.Clean(dir)
		eval := ""
		if resolved, err := filepath.EvalSymlinks(clean); err == nil {
			eval = filepath.Clean(resolved)
		}
		return clean, eval
	}
	cleanGoroot, evalGoroot := cleanAndEval(goroot)
	cleanGomodcache, evalGomodcache := cleanAndEval(gomodcache)

	relUnder := func(clean, base, evalBase string) (string, bool) {
		if base == "" {
			return "", false
		}
		if isPathUnderDir(clean, base) {
			if rel, err := filepath.Rel(base, clean); err == nil {
				return filepath.ToSlash(rel), true
			}
		}
		if evalBase != "" && isPathUnderDir(clean, evalBase) {
			if rel, err := filepath.Rel(evalBase, clean); err == nil {
				return filepath.ToSlash(rel), true
			}
		}
		return "", false
	}
	remoteCachedModuleOf := func(pkg *packages.Package) *packages.Module {
		if cleanGomodcache == "" || pkg.Module == nil || pkg.Module.Main {
			return nil
		}
		if pkg.Module.Replace != nil {
			if pkg.Module.Replace.Version == "" {
				return nil
			}
			return pkg.Module.Replace
		}
		if pkg.Module.Version == "" {
			return nil
		}
		return pkg.Module
	}

	seenGoroot := map[string]bool{}
	seenModcache := map[string]bool{}
	seenMeta := map[string]bool{}
	visited := map[*packages.Package]bool{}

	recordDir := func(pkg *packages.Package, dir string) {
		if dir == "" {
			return
		}
		clean := filepath.Clean(dir)
		if rel, ok := relUnder(clean, cleanGoroot, evalGoroot); ok {
			if rel != "" && rel != "." {
				seenGoroot[rel] = true
			}
			return
		}
		if remoteMod := remoteCachedModuleOf(pkg); remoteMod != nil {
			if rel, ok := relUnder(clean, cleanGomodcache, evalGomodcache); ok {
				if rel != "" && rel != "." {
					seenModcache[rel] = true
				}
			}
		}
	}

	var visit func(*packages.Package)
	visit = func(pkg *packages.Package) {
		if pkg == nil || visited[pkg] {
			return
		}
		visited[pkg] = true
		recordDir(pkg, pkg.Dir)
		for _, f := range pkg.GoFiles {
			recordDir(pkg, filepath.Dir(f))
		}
		for _, f := range pkg.OtherFiles {
			recordDir(pkg, filepath.Dir(f))
		}
		if remoteMod := remoteCachedModuleOf(pkg); remoteMod != nil {
			recordDir(pkg, remoteMod.Dir)
			if remoteMod.Path != "" && remoteMod.Version != "" {
				metaBase := "cache/download/" + escapeGoModCacheString(remoteMod.Path) + "/@v/" + escapeGoModCacheString(remoteMod.Version)
				seenMeta[metaBase] = true
			}
		}
		for _, imp := range pkg.Imports {
			visit(imp)
		}
	}
	for _, res := range results {
		if res == nil {
			continue
		}
		for _, pkg := range res.Packages {
			visit(pkg)
		}
	}

	gorootOut := make([]string, 0, len(seenGoroot))
	for dir := range seenGoroot {
		gorootOut = append(gorootOut, dir)
	}
	sort.Strings(gorootOut)

	modcacheOut := make([]string, 0, len(seenModcache))
	for dir := range seenModcache {
		modcacheOut = append(modcacheOut, dir)
	}
	sort.Strings(modcacheOut)

	metaOut := make([]string, 0, len(seenMeta))
	for base := range seenMeta {
		metaOut = append(metaOut, base)
	}
	sort.Strings(metaOut)
	return gorootOut, modcacheOut, metaOut
}

func isGoModuleInputFile(name string) bool {
	switch name {
	case "go.mod", "go.sum", "go.work", "go.work.sum", "modules.txt":
		return true
	}
	idx := strings.LastIndexByte(name, '.')
	if idx < 0 {
		return false
	}
	switch name[idx+1:] {
	case "go", "s", "S", "sx", "c", "h", "cc", "cpp", "cxx", "hh", "hpp", "hxx", "m", "mm", "f", "F", "for", "f90", "syso", "swig", "swigcxx":
		return true
	default:
		return false
	}
}

func readRegularFileBytes(path string) ([]byte, bool) {
	info, err := os.Stat(path)
	if err != nil || !info.Mode().IsRegular() {
		return nil, false
	}
	b, err := os.ReadFile(path)
	if err != nil {
		return nil, false
	}
	return b, true
}

func pathShadowCode(path string) (byte, bool) {
	linfo, err := os.Lstat(path)
	if err != nil {
		if os.IsNotExist(err) {
			return '0', true
		}
		return 0, false
	}
	mode := linfo.Mode()
	if mode&os.ModeSymlink != 0 {
		info, serr := os.Stat(path)
		if serr != nil {
			if os.IsNotExist(serr) {
				return '3', true
			}
			return 0, false
		}
		if info.IsDir() {
			return '4', true
		}
		if info.Mode().IsRegular() {
			return '5', true
		}
		return 0, false
	}
	if linfo.IsDir() {
		return '1', true
	}
	if mode.IsRegular() {
		return '2', true
	}
	return 0, false
}

func validRelSegments(rel string) ([]string, bool) {
	if rel == "" || strings.HasPrefix(rel, "/") || strings.Contains(rel, "\\") {
		return nil, false
	}
	parts := strings.Split(rel, "/")
	for _, p := range parts {
		if p == "" || p == "." || p == ".." {
			return nil, false
		}
	}
	return parts, true
}

// computeExternalDepsDigest computes the canonical SHA-256 hex digest over loaded GOROOT dirs,
// loaded GOMODCACHE dirs, GOMODCACHE download metadata (.mod, .ziphash, absent .partial),
// GOROOT shadowing probes, and GOMODCACHE overlapping-module shadowing probes. Matches the Rust
// host's `compute_external_root_deps_digest` byte-for-byte.
func computeExternalDepsDigest(
	goroot string,
	gorootRelDirs []string,
	gomodcache string,
	gomodcacheRelDirs []string,
	gomodcacheMetaRelPaths []string,
	loadedPackagePaths []string,
	gomodcacheShadowRelPaths []string,
	integrity *extDepsLoadIntegrity,
) string {
	h := sha256.New()
	h.Write([]byte("gnr8-go-ext-deps-v3\x00"))

	cleanAndEval := func(p string) (string, string) {
		if p == "" {
			return "", ""
		}
		c := filepath.Clean(p)
		e, err := filepath.EvalSymlinks(c)
		if err != nil {
			return c, ""
		}
		return c, filepath.Clean(e)
	}
	cleanGoroot, evalGoroot := cleanAndEval(goroot)
	cleanMod, evalMod := cleanAndEval(gomodcache)
	isUnderExternalRoot := func(p string) bool {
		c := filepath.Clean(p)
		return (cleanGoroot != "" && isPathUnderDir(c, cleanGoroot)) ||
			(evalGoroot != "" && isPathUnderDir(c, evalGoroot)) ||
			(cleanMod != "" && isPathUnderDir(c, cleanMod)) ||
			(evalMod != "" && isPathUnderDir(c, evalMod))
	}
	isModifiedAfterPreLoad := func(info os.FileInfo) bool {
		return integrity != nil && !integrity.preLoadTime.IsZero() && info.ModTime().After(integrity.preLoadTime)
	}
	isManifestName := func(name string) bool {
		switch name {
		case "go.mod", "go.sum", "go.work", "go.work.sum", "modules.txt":
			return true
		default:
			return false
		}
	}

	visitedFiles := make(map[string]bool)

	hashDirs := func(tag, root string, relDirs []string) bool {
		h.Write([]byte(tag))
		if len(relDirs) == 0 {
			return true
		}
		if root == "" {
			return false
		}
		for _, rel := range relDirs {
			segs, ok := validRelSegments(rel)
			if !ok {
				return false
			}
			dir := filepath.Join(append([]string{root}, segs...)...)
			if dinfo, err := os.Stat(dir); err != nil || !dinfo.IsDir() || isModifiedAfterPreLoad(dinfo) {
				return false
			}
			entries, err := os.ReadDir(dir)
			if err != nil {
				return false
			}
			var knownInDir map[string]bool
			if integrity != nil && len(integrity.knownListedByDir) > 0 {
				cDir := filepath.Clean(dir)
				knownInDir = integrity.knownListedByDir[cDir]
				if knownInDir == nil {
					if eDir, err := filepath.EvalSymlinks(cDir); err == nil && eDir != "" {
						knownInDir = integrity.knownListedByDir[filepath.Clean(eDir)]
					}
				}
			}
			var names []string
			for _, entry := range entries {
				name := entry.Name()
				if !isGoModuleInputFile(name) {
					continue
				}
				if !utf8.ValidString(name) {
					return false
				}
				full := filepath.Join(dir, name)
				linfo, lerr := os.Lstat(full)
				if lerr != nil {
					return false
				}
				if linfo.IsDir() {
					continue
				}
				var finfo os.FileInfo = linfo
				if linfo.Mode()&os.ModeSymlink != 0 {
					sinfo, serr := os.Stat(full)
					if serr != nil {
						return false
					}
					if sinfo.IsDir() {
						continue
					}
					if !sinfo.Mode().IsRegular() {
						return false
					}
					finfo = sinfo
				} else if !linfo.Mode().IsRegular() {
					return false
				}
				if isModifiedAfterPreLoad(finfo) {
					return false
				}
				if knownInDir != nil && !isManifestName(name) && !strings.HasSuffix(name, "_test.go") && !strings.HasPrefix(name, ".") && !strings.HasPrefix(name, "_") {
					if !knownInDir[name] {
						return false
					}
				}
				names = append(names, name)
			}
			sort.Strings(names)
			h.Write([]byte("dir\x00"))
			h.Write([]byte(rel))
			h.Write([]byte{0})
			for _, name := range names {
				full := filepath.Join(dir, name)
				b, ok := readRegularFileBytes(full)
				if !ok {
					return false
				}
				sum := sha256.Sum256(b)
				clean := filepath.Clean(full)
				visitedFiles[clean] = true
				eval, evalErr := filepath.EvalSymlinks(clean)
				if evalErr == nil && eval != "" {
					visitedFiles[filepath.Clean(eval)] = true
				}
				if integrity != nil && len(integrity.parsedFileHashes) > 0 {
					if parsedSum, ok := integrity.parsedFileHashes[clean]; ok && parsedSum != sum {
						return false
					} else if !ok && evalErr == nil && eval != "" {
						if parsedSum, ok := integrity.parsedFileHashes[filepath.Clean(eval)]; ok && parsedSum != sum {
							return false
						}
					}
				}
				h.Write([]byte(name))
				h.Write([]byte{0})
				h.Write([]byte(hex.EncodeToString(sum[:])))
				h.Write([]byte{'\n'})
			}
		}
		return true
	}

	if !hashDirs("goroot-dirs\x00", goroot, gorootRelDirs) {
		return ""
	}
	if !hashDirs("gomodcache-dirs\x00", gomodcache, gomodcacheRelDirs) {
		return ""
	}
	if integrity != nil {
		for p := range integrity.parsedFileHashes {
			if isUnderExternalRoot(p) && !visitedFiles[p] {
				return ""
			}
		}
		for p := range integrity.mustExistFiles {
			if isUnderExternalRoot(p) && !visitedFiles[p] {
				return ""
			}
		}
	}

	h.Write([]byte("gomodcache-meta\x00"))
	if len(gomodcacheMetaRelPaths) > 0 {
		if gomodcache == "" {
			return ""
		}
		for _, base := range gomodcacheMetaRelPaths {
			segs, ok := validRelSegments(base)
			if !ok {
				return ""
			}
			fullBase := filepath.Join(append([]string{gomodcache}, segs...)...)
			if vinfo, err := os.Stat(filepath.Dir(fullBase)); err != nil || !vinfo.IsDir() || isModifiedAfterPreLoad(vinfo) {
				return ""
			}
			if _, err := os.Lstat(fullBase + ".partial"); err == nil || !os.IsNotExist(err) {
				return ""
			}
			modInfo, modStatErr := os.Stat(fullBase + ".mod")
			if modStatErr != nil || !modInfo.Mode().IsRegular() || isModifiedAfterPreLoad(modInfo) {
				return ""
			}
			zipInfo, zipStatErr := os.Stat(fullBase + ".ziphash")
			if zipStatErr != nil || !zipInfo.Mode().IsRegular() || isModifiedAfterPreLoad(zipInfo) {
				return ""
			}
			modBytes, ok := readRegularFileBytes(fullBase + ".mod")
			if !ok {
				return ""
			}
			zipBytes, ok := readRegularFileBytes(fullBase + ".ziphash")
			if !ok {
				return ""
			}
			modSum := sha256.Sum256(modBytes)
			zipSum := sha256.Sum256(zipBytes)
			if integrity != nil {
				if pre, ok := integrity.preLoadModMeta[base]; ok {
					if pre.hasPartial || pre.modSum != modSum || pre.zipSum != zipSum {
						return ""
					}
				}
			}
			h.Write([]byte("meta\x00"))
			h.Write([]byte(base))
			h.Write([]byte("\x00mod:"))
			h.Write([]byte(hex.EncodeToString(modSum[:])))
			h.Write([]byte("\x00ziphash:"))
			h.Write([]byte(hex.EncodeToString(zipSum[:])))
			h.Write([]byte{'\n'})
		}
	}

	gorootDirSet := make(map[string]bool, len(gorootRelDirs))
	for _, rel := range gorootRelDirs {
		gorootDirSet[rel] = true
	}
	gomodcacheDirSet := make(map[string]bool, len(gomodcacheRelDirs))
	for _, rel := range gomodcacheRelDirs {
		gomodcacheDirSet[rel] = true
	}
	type shadowFileEntry struct {
		name string
		sum  string
	}
	hashShadowDirEntries := func(dir string) ([]shadowFileEntry, bool) {
		if dinfo, err := os.Stat(dir); err != nil || !dinfo.IsDir() || isModifiedAfterPreLoad(dinfo) {
			return nil, false
		}
		entries, err := os.ReadDir(dir)
		if err != nil {
			return nil, false
		}
		var names []string
		for _, entry := range entries {
			name := entry.Name()
			if !isGoModuleInputFile(name) {
				continue
			}
			if !utf8.ValidString(name) {
				return nil, false
			}
			full := filepath.Join(dir, name)
			linfo, lerr := os.Lstat(full)
			if lerr != nil {
				return nil, false
			}
			if linfo.IsDir() {
				continue
			}
			var finfo os.FileInfo = linfo
			if linfo.Mode()&os.ModeSymlink != 0 {
				sinfo, serr := os.Stat(full)
				if serr != nil {
					return nil, false
				}
				if sinfo.IsDir() {
					continue
				}
				if !sinfo.Mode().IsRegular() {
					return nil, false
				}
				finfo = sinfo
			} else if !linfo.Mode().IsRegular() {
				return nil, false
			}
			if isModifiedAfterPreLoad(finfo) {
				return nil, false
			}
			names = append(names, name)
		}
		sort.Strings(names)
		out := make([]shadowFileEntry, 0, len(names))
		for _, name := range names {
			b, ok := readRegularFileBytes(filepath.Join(dir, name))
			if !ok {
				return nil, false
			}
			sum := sha256.Sum256(b)
			out = append(out, shadowFileEntry{name: name, sum: hex.EncodeToString(sum[:])})
		}
		return out, true
	}

	h.Write([]byte("goroot-shadow\x00"))
	if len(loadedPackagePaths) > 0 {
		if goroot == "" {
			return ""
		}
		for _, pkgPath := range loadedPackagePaths {
			segs, ok := validRelSegments(pkgPath)
			if !ok {
				continue
			}
			srcPath := filepath.Join(append([]string{goroot, "src"}, segs...)...)
			srcCode, ok := pathShadowCode(srcPath)
			if !ok {
				return ""
			}
			vendorPath := filepath.Join(append([]string{goroot, "src", "vendor"}, segs...)...)
			vendorCode, ok := pathShadowCode(vendorPath)
			if !ok {
				return ""
			}
			h.Write([]byte("shadow\x00"))
			h.Write([]byte(pkgPath))
			h.Write([]byte{0, srcCode, vendorCode, '\n'})
			if (srcCode == '1' || srcCode == '4') && !gorootDirSet["src/"+pkgPath] {
				items, ok := hashShadowDirEntries(srcPath)
				if !ok {
					return ""
				}
				h.Write([]byte("shadow-src\x00"))
				for _, item := range items {
					h.Write([]byte(item.name))
					h.Write([]byte{0})
					h.Write([]byte(item.sum))
					h.Write([]byte{0})
				}
				h.Write([]byte{'\n'})
			}
			if (vendorCode == '1' || vendorCode == '4') && !gorootDirSet["src/vendor/"+pkgPath] {
				items, ok := hashShadowDirEntries(vendorPath)
				if !ok {
					return ""
				}
				h.Write([]byte("shadow-vendor\x00"))
				for _, item := range items {
					h.Write([]byte(item.name))
					h.Write([]byte{0})
					h.Write([]byte(item.sum))
					h.Write([]byte{0})
				}
				h.Write([]byte{'\n'})
			}
		}
	}

	h.Write([]byte("gomodcache-shadow\x00"))
	if len(gomodcacheShadowRelPaths) > 0 {
		if gomodcache == "" {
			return ""
		}
		for _, rel := range gomodcacheShadowRelPaths {
			segs, ok := validRelSegments(rel)
			if !ok {
				return ""
			}
			candPath := filepath.Join(append([]string{gomodcache}, segs...)...)
			code, ok := pathShadowCode(candPath)
			if !ok {
				return ""
			}
			h.Write([]byte("modshadow\x00"))
			h.Write([]byte(rel))
			h.Write([]byte{0, code, '\n'})
			if (code == '1' || code == '4') && !gomodcacheDirSet[rel] {
				items, ok := hashShadowDirEntries(candPath)
				if !ok {
					return ""
				}
				h.Write([]byte("modshadow-files\x00"))
				for _, item := range items {
					h.Write([]byte(item.name))
					h.Write([]byte{0})
					h.Write([]byte(item.sum))
					h.Write([]byte{0})
				}
				h.Write([]byte{'\n'})
			}
		}
	}

	return hex.EncodeToString(h.Sum(nil))
}

// loadedPackagePathsOf returns every distinct Go package import path loaded across the transitive
// import closure of the extracted packages.
func loadedPackagePathsOf(results ...*load.Result) []string {
	seen := map[string]bool{}
	visited := map[*packages.Package]bool{}
	var visit func(*packages.Package)
	visit = func(pkg *packages.Package) {
		if pkg == nil || visited[pkg] {
			return
		}
		visited[pkg] = true
		if pkg.PkgPath != "" {
			seen[pkg.PkgPath] = true
		}
		for impPath, imp := range pkg.Imports {
			if impPath != "" {
				seen[impPath] = true
			}
			visit(imp)
		}
	}
	for _, res := range results {
		if res == nil {
			continue
		}
		for _, pkg := range res.Packages {
			visit(pkg)
		}
	}
	out := make([]string, 0, len(seen))
	for pkgPath := range seen {
		out = append(out, pkgPath)
	}
	sort.Strings(out)
	return out
}

// loadedHasCgoOf reports whether any non-GOROOT package in the loaded dependency closure (main
// module, local replacement, vendored package, or versioned GOMODCACHE dependency) invokes cgo or
// SWIG. Standard library packages under GOROOT (such as net and runtime/cgo) are excluded so
// pure-Go services importing net/http do not falsely report cgo.
func loadedHasCgoOf(goroot string, results ...*load.Result) bool {
	cleanGoroot := ""
	evalGoroot := ""
	if goroot != "" {
		cleanGoroot = filepath.Clean(goroot)
		if resolved, err := filepath.EvalSymlinks(cleanGoroot); err == nil {
			evalGoroot = filepath.Clean(resolved)
		}
	}
	isUnderGoroot := func(pkg *packages.Package) bool {
		if cleanGoroot == "" || pkg.Dir == "" {
			return false
		}
		clean := filepath.Clean(pkg.Dir)
		if isPathUnderDir(clean, cleanGoroot) {
			return true
		}
		return evalGoroot != "" && isPathUnderDir(clean, evalGoroot)
	}
	pkgUsesCgoOrSwig := func(pkg *packages.Package) bool {
		if pkg.PkgPath == "unsafe" || isUnderGoroot(pkg) {
			return false
		}
		if _, hasC := pkg.Imports["C"]; hasC {
			return true
		}
		if _, hasRtCgo := pkg.Imports["runtime/cgo"]; hasRtCgo {
			return true
		}
		if len(pkg.CompiledGoFiles) != len(pkg.GoFiles) {
			return true
		}
		for i := range pkg.GoFiles {
			if pkg.CompiledGoFiles[i] != pkg.GoFiles[i] {
				return true
			}
		}
		for _, other := range pkg.OtherFiles {
			ext := filepath.Ext(other)
			if ext == ".swig" || ext == ".swigcxx" {
				return true
			}
		}
		return false
	}

	visited := map[*packages.Package]bool{}
	found := false
	var visit func(*packages.Package)
	visit = func(pkg *packages.Package) {
		if found || pkg == nil || visited[pkg] {
			return
		}
		visited[pkg] = true
		if pkgUsesCgoOrSwig(pkg) {
			found = true
			return
		}
		for _, imp := range pkg.Imports {
			visit(imp)
		}
	}
	for _, res := range results {
		if res == nil {
			continue
		}
		for _, pkg := range res.Packages {
			visit(pkg)
		}
	}
	return found
}

// loadedHasAdjustedPositionsOf reports whether any non-GOROOT token.File in the loaded FileSets
// carries position-adjustment entries (registered by Go's own parser for native //line or /*line*/
// directives). Inspects only Go's standard go/token FileSet metadata — never comment contents.
//
// Files with adjusted positions can produce relative provenance spans in one checkout and absolute
// spans in another checkout (for example `//line ../a/generated/api.go:33`), so the host binds
// such entries to the local checkout rather than sharing them via Store.
func loadedHasAdjustedPositionsOf(goroot string, results ...*load.Result) bool {
	cleanGoroot := ""
	evalGoroot := ""
	if goroot != "" {
		cleanGoroot = filepath.Clean(goroot)
		if resolved, err := filepath.EvalSymlinks(cleanGoroot); err == nil {
			evalGoroot = filepath.Clean(resolved)
		}
	}
	isPathInGoroot := func(p string) bool {
		if cleanGoroot == "" || p == "" {
			return false
		}
		clean := filepath.Clean(p)
		if isPathUnderDir(clean, cleanGoroot) {
			return true
		}
		return evalGoroot != "" && isPathUnderDir(clean, evalGoroot)
	}

	for _, res := range results {
		if res == nil || res.Fset == nil {
			continue
		}
		gorootBases := map[int]bool{}
		visited := map[*packages.Package]bool{}
		var collectGoroot func(*packages.Package)
		collectGoroot = func(pkg *packages.Package) {
			if pkg == nil || visited[pkg] {
				return
			}
			visited[pkg] = true
			if isPathInGoroot(pkg.Dir) {
				for _, sf := range pkg.Syntax {
					if tf := res.Fset.File(sf.Pos()); tf != nil {
						gorootBases[tf.Base()] = true
					}
				}
			}
			for _, imp := range pkg.Imports {
				collectGoroot(imp)
			}
		}
		for _, pkg := range res.Packages {
			collectGoroot(pkg)
		}

		adjusted := false
		if err := res.Fset.Write(func(v any) error {
			rv := reflect.ValueOf(v)
			if rv.Kind() == reflect.Pointer {
				rv = rv.Elem()
			}
			if rv.Kind() != reflect.Struct {
				adjusted = true
				return nil
			}
			files := rv.FieldByName("Files")
			if !files.IsValid() || files.Kind() != reflect.Slice {
				adjusted = true
				return nil
			}
			for i := 0; i < files.Len(); i++ {
				f := files.Index(i)
				if f.Kind() == reflect.Pointer {
					if f.IsNil() {
						adjusted = true
						return nil
					}
					f = f.Elem()
				}
				if f.Kind() != reflect.Struct {
					adjusted = true
					return nil
				}
				baseField := f.FieldByName("Base")
				nameField := f.FieldByName("Name")
				infosField := f.FieldByName("Infos")
				if !baseField.IsValid() || !baseField.CanInt() ||
					!nameField.IsValid() || nameField.Kind() != reflect.String ||
					!infosField.IsValid() || infosField.Kind() != reflect.Slice {
					adjusted = true
					return nil
				}
				if gorootBases[int(baseField.Int())] || isPathInGoroot(nameField.String()) {
					continue
				}
				if infosField.Len() > 0 {
					adjusted = true
					return nil
				}
			}
			return nil
		}); err != nil {
			return true
		}
		if adjusted {
			return true
		}
	}
	return false
}

// addLoadDiagnostics turns each per-package loader error into a diagnostic, naming the
// loader stage that produced it. Which stage failed decides what the reader has to fix —
// a "list" error is the go command failing to describe the package (module, build, or
// toolchain resolution), while "parse"/"type" are the package's own source — so the
// classification the loader already made is carried through rather than flattened away.
func addLoadDiagnostics(res *load.Result, diags *diag.Accumulator) {
	for _, le := range res.Errors {
		file, line := splitPos(le.Pos)
		diags.Error("go/packages "+le.Kind+" error: "+le.Msg, file, line)
	}
}

func sameStrings(a, b []string) bool {
	if len(a) != len(b) {
		return false
	}
	for i := range a {
		if a[i] != b[i] {
			return false
		}
	}
	return true
}

// buildRoutes maps each recognized Gin route to a router-agnostic RouteFact.
//
// Every fact has exactly ONE code-derived source (AGENTS.md rules 1 & 3): the
// method/path/handler come from the route recognizer, the operationId is the
// handler symbol, and the request body / responses / params come from analyzing
// the handler body. There is no annotation source and no fallback anywhere.
//
// Route analysis runs serially on the loaded go/types graph because concurrent
// calls to go/types.Unalias on lazily instantiated generic aliases race inside
// the standard library's Alias.actual cache.
func buildRoutes(analyzer *handlers.Analyzer, recognized []routes.Route, diags *diag.Accumulator) ([]facts.RouteFact, []facts.SchemaFact) {
	out := make([]facts.RouteFact, 0, len(recognized))
	schemas := []facts.SchemaFact{}
	seenSchema := map[string]bool{}
	for _, r := range recognized {
		cf := analyzer.Analyze(r, diags)
		out = append(out, buildRouteFact(r, cf))
		for _, schema := range cf.Schemas {
			if seenSchema[schema.ID] {
				continue
			}
			seenSchema[schema.ID] = true
			schemas = append(schemas, schema)
		}
	}
	return out, schemas
}

func buildRouteFact(r routes.Route, cf handlers.CodeFacts) facts.RouteFact {
	return facts.RouteFact{
		Method: r.Method,
		Path:   r.Path,
		// operationId is derived deterministically from the handler symbol in
		// code (e.g. "createGoal", "updateGoal") — there is no override source.
		Handler:                r.Handler,
		OperationID:            r.Handler,
		Group:                  r.Group,
		Middleware:             r.Middleware,
		Summary:                cf.Summary,
		Description:            cf.Description,
		RequestBody:            cf.RequestBody,
		RequestBodyRequired:    cf.RequestBodyRequired,
		RequestBodyContentType: cf.RequestBodyContentType,
		RequestBodyVariants:    cf.RequestBodyVariants,
		Responses:              cf.Responses,
		Params:                 mergeRoutePathParams(r.Path, r.Span, cf.Params),
		Span:                   r.Span,
	}
}

func mergeRoutePathParams(path string, span facts.SourceSpan, params []facts.ParamFact) []facts.ParamFact {
	seen := map[string]bool{}
	out := make([]facts.ParamFact, 0, len(params))
	for _, param := range params {
		seen[param.Location+"/"+param.Name] = true
		out = append(out, param)
	}
	for _, name := range pathTokens(path) {
		key := "path/" + name
		if seen[key] {
			continue
		}
		seen[key] = true
		out = append(out, facts.ParamFact{
			Name:     name,
			Location: "path",
			Required: true,
			Schema:   facts.PrimitiveType(facts.StringPrim()),
			Span:     span,
		})
	}
	return out
}

func pathTokens(path string) []string {
	tokens := []string{}
	rest := path
	for {
		open := strings.Index(rest, "{")
		if open < 0 {
			return tokens
		}
		after := rest[open+1:]
		close := strings.Index(after, "}")
		if close < 0 {
			return tokens
		}
		tokens = append(tokens, after[:close])
		rest = after[close+1:]
	}
}

func moduleOf(res *load.Result) string {
	for _, pkg := range res.Packages {
		if pkg.Module != nil && pkg.Module.Main {
			return pkg.Module.Path
		}
	}
	return ""
}

// splitPos parses a "file:line:col" position string from go/packages into a file
// and line by splitting on the LAST two colons (so filenames containing ':' still
// resolve the line). Missing/unparsable parts degrade to ("", 0) so a load error
// still emits as a diagnostic (GO-06).
func splitPos(pos string) (string, uint32) {
	if pos == "" {
		return "", 0
	}
	parts := strings.Split(pos, ":")
	if len(parts) < 3 {
		return "", 0
	}
	lineStr := parts[len(parts)-2]
	line, err := strconv.Atoi(lineStr)
	if err != nil {
		return "", 0
	}
	file := strings.Join(parts[:len(parts)-2], ":")
	return file, uint32(line)
}
