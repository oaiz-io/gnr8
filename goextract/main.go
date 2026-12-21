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
	"errors"
	"fmt"
	"go/build"
	"io"
	"io/fs"
	"os"
	"path/filepath"
	"reflect"
	"runtime"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"
	"unicode"
	"unicode/utf8"

	"github.com/gnr8/goextract/internal/diag"
	"github.com/gnr8/goextract/internal/facts"
	"github.com/gnr8/goextract/internal/handlers"
	"github.com/gnr8/goextract/internal/load"
	"github.com/gnr8/goextract/internal/routes"
	"github.com/gnr8/goextract/internal/types"
	"golang.org/x/mod/module"
	"golang.org/x/tools/go/packages"
)

func main() {
	enableLinuxChildSubreaper()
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
	hasGoRoot            bool
	gomodcache           string
	hasGoModCache        bool
	gowork               string
	hasGoWork            bool
	goos                 string
	hasGoOs              bool
	goarch               string
	hasGoArch            bool
	cgoEnabled           string
	hasCgoEnabled        bool
	goflags              string
	hasGoFlags           bool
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
			scopes.hasGoRoot = true
		case "--gomodcache":
			i++
			if i >= len(args) {
				return scopes, fmt.Errorf("--gomodcache requires a directory")
			}
			scopes.gomodcache = args[i]
			scopes.hasGoModCache = true
		case "--gowork":
			i++
			if i >= len(args) {
				return scopes, fmt.Errorf("--gowork requires a value")
			}
			scopes.gowork = args[i]
			scopes.hasGoWork = true
		case "--goos":
			i++
			if i >= len(args) {
				return scopes, fmt.Errorf("--goos requires a value")
			}
			scopes.goos = args[i]
			scopes.hasGoOs = true
		case "--goarch":
			i++
			if i >= len(args) {
				return scopes, fmt.Errorf("--goarch requires a value")
			}
			scopes.goarch = args[i]
			scopes.hasGoArch = true
		case "--cgo-enabled":
			i++
			if i >= len(args) {
				return scopes, fmt.Errorf("--cgo-enabled requires a value")
			}
			scopes.cgoEnabled = args[i]
			scopes.hasCgoEnabled = true
		case "--goflags":
			i++
			if i >= len(args) {
				return scopes, fmt.Errorf("--goflags requires a value")
			}
			scopes.goflags = args[i]
			scopes.hasGoFlags = true
		default:
			return scopes, fmt.Errorf("unknown argument %q", args[i])
		}
	}
	return scopes, nil
}

// buildEffectiveGoEnv builds the single environment snapshot shared by `go/packages` loading,
// implicit main-dependency listing, and post-load verification so explicit helper flags override
// ambient process environment variables consistently (AGENTS.md rule 3).
//
// `GOROOT` is deliberately not injected here: `cmd/go` (and `GOTOOLCHAIN=auto` / native wrappers)
// resolves its own stdlib root from the toolchain binary and pinned `GOENV`, while `--goroot`
// carries the host-reported path for package classification and external-dependency digesting.
func buildEffectiveGoEnv(scopes packageScopes) []string {
	overrides := make(map[string]string)
	if scopes.hasGoModCache || scopes.gomodcache != "" {
		overrides["GOMODCACHE"] = scopes.gomodcache
	}
	if scopes.hasGoWork || scopes.gowork != "" {
		if scopes.gowork == "" {
			// An explicit empty `--gowork ""` reflects `go env GOWORK == ""` (no active workspace);
			// pin `GOWORK=off` in subprocess env so an ambient `GOWORK` cannot reactivate one.
			overrides["GOWORK"] = "off"
		} else {
			overrides["GOWORK"] = scopes.gowork
		}
	}
	if scopes.hasGoOs || scopes.goos != "" {
		overrides["GOOS"] = scopes.goos
	}
	if scopes.hasGoArch || scopes.goarch != "" {
		overrides["GOARCH"] = scopes.goarch
	}
	if scopes.hasCgoEnabled || scopes.cgoEnabled != "" {
		overrides["CGO_ENABLED"] = scopes.cgoEnabled
	}
	if scopes.hasGoFlags || scopes.goflags != "" {
		overrides["GOFLAGS"] = scopes.goflags
	}
	if len(overrides) == 0 {
		return nil
	}
	base := os.Environ()
	out := make([]string, 0, len(base)+len(overrides))
	for _, entry := range base {
		key, _, ok := strings.Cut(entry, "=")
		if ok {
			if _, replaced := overrides[key]; replaced {
				continue
			}
		}
		out = append(out, entry)
	}
	keys := make([]string, 0, len(overrides))
	for k := range overrides {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	for _, k := range keys {
		out = append(out, k+"="+overrides[k])
	}
	return out
}

func mergeParsedFileHashes(results ...*load.Result) (map[string][32]byte, map[string][32]byte, bool) {
	merged := make(map[string][32]byte)
	mergedRaw := make(map[string][32]byte)
	for _, res := range results {
		if res == nil {
			continue
		}
		if res.ParsedFileHashError {
			return nil, nil, false
		}
		for k, v := range res.ParsedFileHashes {
			if prev, ok := merged[k]; ok && prev != v {
				return nil, nil, false
			}
			merged[k] = v
		}
		for k, v := range res.ParsedRawFileHashes {
			if prev, ok := mergedRaw[k]; ok && prev != v {
				return nil, nil, false
			}
			mergedRaw[k] = v
		}
	}
	return merged, mergedRaw, true
}

type metaFileKind uint8

const (
	metaFileAbsent metaFileKind = iota
	metaFileRegular
	metaFileInvalid
)

type vendorDirKind uint8

const (
	vendorDirInvalid vendorDirKind = iota
	vendorDirAbsent
	vendorDirDir
)

type localModuleRoot struct {
	modPath string
	dir     string
}

type metaFileState struct {
	kind metaFileKind
	sum  [32]byte
}

type preLoadMetaSnap struct {
	modState   metaFileState
	zipState   metaFileState
	hasPartial bool
}

// isRoot reports whether modPath is a root of the module graph: a main module or a requirement
// of the main module's `go.mod`.
func (g preLoadModuleGraph) isRoot(modPath string) bool {
	if g.rootRequires[modPath] {
		return true
	}
	for _, m := range g.mainModules {
		if m == modPath {
			return true
		}
	}
	return false
}

// resolvedFromRoots reports whether `cmd/go` resolved a package supplied by module modPath from
// the graph's roots alone: in a pruned module graph it first asks only the roots, and when one of
// them provides the package it never consults any other module.
func (g preLoadModuleGraph) resolvedFromRoots(modPath string) bool {
	return g.prunedGraph && modPath != "" && g.isRoot(modPath)
}

type remoteGraphModule struct {
	declaredPath string
	effPath      string
	effVer       string
	metaBase     string
}

type preLoadModuleGraph struct {
	vendorMode           bool
	vendorDirPath        string
	vendorDirState       vendorDirKind
	vendorModulesTxtPath string
	relPatternDirsDigest string
	relPatternDirsOK     bool
	rootGoModPath        string
	rootGoSumPath        string
	goWorkPath           string
	goWorkSumPath        string
	mainModules          []string
	// rootRequires names every module the main module's `go.mod` requires (its root
	// requirements), and prunedGraph whether the module graph is pruned (`go >= 1.17`, no
	// workspace), in which case `cmd/go` resolves imports from the roots first.
	rootRequires          map[string]bool
	prunedGraph           bool
	mainModuleRoots       []localModuleRoot
	localReplaceRoots     []localModuleRoot
	allLocalReplaceGoMods []string
	preLoadGoModStates    map[string]metaFileState
	localReplacePaths     []string
	remoteModules         []remoteGraphModule
	preLoadModMeta        map[string]preLoadMetaSnap
	preLoadUnpackedMod    map[string]metaFileState
	preLoadManifestHashes map[string][32]byte
	preLoadManifestStates map[string]metaFileState
}

func inspectVendorDir(path string) vendorDirKind {
	if path == "" {
		return vendorDirInvalid
	}
	fi, err := os.Lstat(path)
	if err != nil {
		if os.IsNotExist(err) {
			return vendorDirAbsent
		}
		return vendorDirInvalid
	}
	if fi.Mode()&os.ModeSymlink != 0 || !fi.IsDir() {
		return vendorDirInvalid
	}
	return vendorDirDir
}

// computeRelPatternDirsDigest matches the Rust host's `relative_pattern_dir_presence_digest`
// byte-for-byte so temporary creation, deletion, or retargeting of fixed relative-pattern
// directories (such as `./extra/...`) during extraction cannot be hidden by a matching host
// before/after snapshot.
func computeRelPatternDirsDigest(targetDir string, routePatterns, schemaPatterns []string) (string, bool) {
	h := sha256.New()
	_, _ = h.Write([]byte("gnr8-go-rel-pattern-dirs-v1\x00"))
	groups := []struct {
		tag      string
		patterns []string
	}{
		{"routes\x00", routePatterns},
		{"schemas\x00", schemaPatterns},
	}
	for _, g := range groups {
		_, _ = h.Write([]byte(g.tag))
		for _, pattern := range g.patterns {
			rel, ok := strings.CutPrefix(pattern, "./")
			if !ok {
				continue
			}
			head := rel
			if idx := strings.Index(rel, "..."); idx >= 0 {
				head = rel[:idx]
			}
			cur := targetDir
			for _, seg := range strings.Split(head, "/") {
				if seg == "" || seg == "." {
					continue
				}
				if seg == ".." {
					return "", false
				}
				cur = filepath.Join(cur, seg)
				fi, err := os.Lstat(cur)
				var code byte
				if err != nil {
					if !os.IsNotExist(err) {
						return "", false
					}
					code = 0
				} else if fi.Mode()&os.ModeSymlink != 0 {
					target, serr := os.Stat(cur)
					if serr != nil {
						if !os.IsNotExist(serr) {
							return "", false
						}
						code = 5
					} else if target.IsDir() {
						code = 3
					} else if target.Mode().IsRegular() {
						code = 4
					} else {
						return "", false
					}
				} else if fi.IsDir() {
					code = 1
				} else if fi.Mode().IsRegular() {
					code = 2
				} else {
					return "", false
				}
				_, _ = h.Write([]byte(seg))
				_, _ = h.Write([]byte{0, code})
			}
			_, _ = h.Write([]byte{'\n'})
		}
	}
	return hex.EncodeToString(h.Sum(nil)), true
}

func inspectOptionalManifest(path string) metaFileState {
	if path == "" {
		return metaFileState{kind: metaFileInvalid}
	}
	parent := filepath.Dir(path)
	if pfi, err := os.Stat(parent); err != nil {
		if os.IsNotExist(err) {
			return metaFileState{kind: metaFileAbsent}
		}
		return metaFileState{kind: metaFileInvalid}
	} else if !pfi.IsDir() {
		return metaFileState{kind: metaFileAbsent}
	}
	fi, err := os.Lstat(path)
	if err != nil {
		if os.IsNotExist(err) {
			return metaFileState{kind: metaFileAbsent}
		}
		return metaFileState{kind: metaFileInvalid}
	}
	if fi.Mode()&os.ModeSymlink != 0 || !fi.Mode().IsRegular() {
		return metaFileState{kind: metaFileInvalid}
	}
	raw, ok := readRegularFileBytes(path)
	if !ok {
		return metaFileState{kind: metaFileInvalid}
	}
	return metaFileState{kind: metaFileRegular, sum: sha256.Sum256(raw)}
}

// inspectGoModManifest inspects a `go.mod` the way `cmd/go` reads one: symlinks are followed,
// a missing file or dangling symlink is absent, and anything that does not resolve to a
// readable regular file is invalid.
func inspectGoModManifest(path string) metaFileState {
	if path == "" {
		return metaFileState{kind: metaFileInvalid}
	}
	fi, err := os.Stat(path)
	if err != nil {
		if os.IsNotExist(err) {
			return metaFileState{kind: metaFileAbsent}
		}
		return metaFileState{kind: metaFileInvalid}
	}
	if !fi.Mode().IsRegular() {
		return metaFileState{kind: metaFileInvalid}
	}
	raw, ok := readRegularFileBytes(path)
	if !ok {
		return metaFileState{kind: metaFileInvalid}
	}
	return metaFileState{kind: metaFileRegular, sum: sha256.Sum256(raw)}
}

type goModToken struct {
	text   string
	quoted bool
}

func (t goModToken) isLParen() bool {
	return !t.quoted && t.text == "("
}

func (t goModToken) isRParen() bool {
	return !t.quoted && t.text == ")"
}

func (t goModToken) isArrow() bool {
	return !t.quoted && t.text == "=>"
}

type extDepsLoadIntegrity struct {
	preLoadTime        time.Time
	parsedFileHashes   map[string][32]byte
	preLoadModMeta     map[string]preLoadMetaSnap
	preLoadUnpackedMod map[string]metaFileState
	mustExistFiles     map[string]bool
	knownListedByDir   map[string]map[string]bool
	buildCtx           build.Context
	results            []*load.Result
}

func tokenizeSimpleGoModLine(line string) []goModToken {
	var tokens []goModToken
	i := 0
	for i < len(line) {
		for i < len(line) && (line[i] == ' ' || line[i] == '\t' || line[i] == '\r') {
			i++
		}
		if i >= len(line) || (i+1 < len(line) && line[i] == '/' && line[i+1] == '/') {
			break
		}
		if line[i] == '(' || line[i] == ')' {
			tokens = append(tokens, goModToken{text: line[i : i+1], quoted: false})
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
				tokens = append(tokens, goModToken{text: unq, quoted: true})
			} else {
				tokens = append(tokens, goModToken{text: raw, quoted: true})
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
		tokens = append(tokens, goModToken{text: line[start:i], quoted: false})
	}
	return tokens
}

type goReplaceDirective struct {
	oldMod  string
	oldVer  string
	isLocal bool
	dir     string
	newMod  string
	newVer  string
}

type parsedGoMod struct {
	modulePath string
	goVersion  string
	requires   [][2]string
	replaces   []goReplaceDirective
	ignores    []string
}

type goIgnorePatterns struct {
	relativePatterns []string
	anyPatterns      []string
}

func normalizeGoIgnorePath(p string) string {
	p = filepath.ToSlash(p)
	if !strings.HasPrefix(p, "/") {
		p = "/" + p
	}
	if !strings.HasSuffix(p, "/") {
		p += "/"
	}
	return p
}

func newGoIgnorePatterns(patterns []string) goIgnorePatterns {
	var out goIgnorePatterns
	for _, pat := range patterns {
		rest, isRel := strings.CutPrefix(pat, "./")
		norm := normalizeGoIgnorePath(rest)
		if isRel {
			out.relativePatterns = append(out.relativePatterns, norm)
		} else {
			out.anyPatterns = append(out.anyPatterns, norm)
		}
	}
	return out
}

// shouldIgnore matches `cmd/go/internal/search.IgnorePatterns.ShouldIgnore`:
// `./x` ignores only `x` rooted at the module root; `x` ignores `x` at any depth.
func (ip goIgnorePatterns) shouldIgnore(relSlash string) bool {
	if (len(ip.relativePatterns) == 0 && len(ip.anyPatterns) == 0) || relSlash == "" {
		return false
	}
	norm := normalizeGoIgnorePath(relSlash)
	for _, pat := range ip.relativePatterns {
		if strings.HasPrefix(norm, pat) {
			return true
		}
	}
	for _, pat := range ip.anyPatterns {
		if strings.Contains(norm, pat) {
			return true
		}
	}
	return false
}

func isLocalGoReplacePath(target string) bool {
	if target == "" {
		return false
	}
	if strings.HasPrefix(target, "./") || strings.HasPrefix(target, "../") || target == "." || target == ".." || filepath.IsAbs(target) {
		return true
	}
	if strings.HasPrefix(target, ".\\") || strings.HasPrefix(target, "..\\") || strings.HasPrefix(target, "/") || strings.HasPrefix(target, "\\") {
		return true
	}
	return len(target) >= 3 && ((target[0] >= 'a' && target[0] <= 'z') || (target[0] >= 'A' && target[0] <= 'Z')) && target[1] == ':' && (target[2] == '/' || target[2] == '\\')
}

func parseGoModFullFromBytes(raw []byte, baseDir string) parsedGoMod {
	text := strings.TrimPrefix(string(raw), "\uFEFF")
	var out parsedGoMod
	var inReq, inRep, inIgnore, inModule bool
	addReq := func(path, ver string) {
		if path != "" && ver != "" && strings.HasPrefix(ver, "v") {
			out.requires = append(out.requires, [2]string{path, ver})
		}
	}
	addRep := func(toks []goModToken) {
		arrow := -1
		for j, t := range toks {
			if t.isArrow() {
				arrow = j
				break
			}
		}
		if arrow < 1 || arrow+1 >= len(toks) {
			return
		}
		oldMod := toks[0].text
		oldVer := ""
		if arrow >= 2 {
			oldVer = toks[1].text
		}
		rhs := toks[arrow+1:]
		if len(rhs) == 1 || (len(rhs) >= 1 && isLocalGoReplacePath(rhs[0].text)) {
			dir := rhs[0].text
			if !filepath.IsAbs(dir) && baseDir != "" {
				dir = filepath.Join(baseDir, dir)
			}
			out.replaces = append(out.replaces, goReplaceDirective{
				oldMod:  oldMod,
				oldVer:  oldVer,
				isLocal: true,
				dir:     filepath.Clean(dir),
			})
		} else if len(rhs) >= 2 && strings.HasPrefix(rhs[1].text, "v") {
			out.replaces = append(out.replaces, goReplaceDirective{
				oldMod:  oldMod,
				oldVer:  oldVer,
				isLocal: false,
				newMod:  rhs[0].text,
				newVer:  rhs[1].text,
			})
		}
	}
	for _, line := range strings.Split(text, "\n") {
		toks := tokenizeSimpleGoModLine(line)
		if len(toks) == 0 {
			continue
		}
		if inReq {
			if toks[0].isRParen() {
				inReq = false
				continue
			}
			if len(toks) >= 2 {
				addReq(toks[0].text, toks[1].text)
			}
			continue
		}
		if inRep {
			if toks[0].isRParen() {
				inRep = false
				continue
			}
			addRep(toks)
			continue
		}
		if inIgnore {
			if toks[0].isRParen() {
				inIgnore = false
				continue
			}
			out.ignores = append(out.ignores, toks[0].text)
			continue
		}
		// `cmd/go` also accepts the multi-line block `module (\n\tpath\n)`.
		if inModule {
			if toks[0].isRParen() {
				inModule = false
				continue
			}
			out.modulePath = toks[0].text
			continue
		}
		if toks[0].quoted {
			continue
		}
		switch toks[0].text {
		case "module":
			if len(toks) == 2 && toks[1].isLParen() {
				inModule = true
			} else if len(toks) >= 2 && !toks[1].isLParen() && !toks[1].isRParen() {
				out.modulePath = toks[1].text
			}
		case "go":
			if len(toks) >= 2 && !toks[1].isLParen() && !toks[1].isRParen() {
				out.goVersion = toks[1].text
			}
		case "require":
			if len(toks) == 2 && toks[1].isLParen() {
				inReq = true
			} else if len(toks) >= 3 && !toks[1].isLParen() {
				addReq(toks[1].text, toks[2].text)
			} else if len(toks) >= 5 && toks[1].isLParen() && toks[len(toks)-1].isRParen() {
				addReq(toks[2].text, toks[3].text)
			}
		case "replace":
			if len(toks) == 2 && toks[1].isLParen() {
				inRep = true
			} else if len(toks) >= 4 && toks[1].isLParen() && toks[len(toks)-1].isRParen() {
				addRep(toks[2 : len(toks)-1])
			} else if len(toks) >= 3 {
				addRep(toks[1:])
			}
		case "ignore":
			if len(toks) == 2 && toks[1].isLParen() {
				inIgnore = true
			} else if len(toks) >= 4 && toks[1].isLParen() && toks[len(toks)-1].isRParen() {
				for _, t := range toks[2 : len(toks)-1] {
					out.ignores = append(out.ignores, t.text)
				}
			} else if len(toks) >= 2 && !toks[1].isLParen() && !toks[1].isRParen() {
				out.ignores = append(out.ignores, toks[1].text)
			}
		}
	}
	return out
}

// splitGoFlagsTokens splits GOFLAGS exactly as `cmd/go` does (`cmd/internal/quoted.Split`): a
// field that starts with a quote runs to the matching quote with no unescaping, and a quote
// anywhere else in a field is an ordinary byte. An unterminated quote makes `cmd/go` reject
// GOFLAGS outright.
func splitGoFlagsTokens(raw string) ([]string, bool) {
	isSpace := func(c byte) bool { return c == ' ' || c == '\t' || c == '\n' || c == '\r' }
	var out []string
	for len(raw) > 0 {
		for len(raw) > 0 && isSpace(raw[0]) {
			raw = raw[1:]
		}
		if len(raw) == 0 {
			break
		}
		if raw[0] == '"' || raw[0] == '\'' {
			quote := raw[0]
			raw = raw[1:]
			i := strings.IndexByte(raw, quote)
			if i < 0 {
				return nil, false
			}
			out = append(out, raw[:i])
			raw = raw[i+1:]
			continue
		}
		i := 0
		for i < len(raw) && !isSpace(raw[i]) {
			i++
		}
		out = append(out, raw[:i])
		raw = raw[i:]
	}
	return out, true
}

// goFlagValues returns, in order, every value GOFLAGS assigns to the string flag `flagName`,
// applying `cmd/go`'s `SetFromGOFLAGS`: each field is one flag, `--name` reads as `-name`, and a
// value comes only from `-name=value` (a following field is never a value). ok is false when
// GOFLAGS does not split.
func goFlagValues(goflags, flagName string) ([]string, bool) {
	toks, ok := splitGoFlagsTokens(goflags)
	if !ok {
		return nil, false
	}
	var vals []string
	for _, t := range toks {
		name, value, hasValue := strings.Cut(t, "=")
		if !hasValue || name == "" {
			continue
		}
		if strings.HasPrefix(name, "--") {
			name = name[1:]
		}
		if name == "-"+flagName {
			vals = append(vals, value)
		}
	}
	return vals, true
}

// extractGoFlagValue returns the value the last GOFLAGS assignment gives `flagName`.
func extractGoFlagValue(goflags, flagName string) (string, bool) {
	vals, ok := goFlagValues(goflags, flagName)
	if !ok || len(vals) == 0 {
		return "", false
	}
	return vals[len(vals)-1], true
}

// explicitGoModFlag reports the `-mod` GOFLAGS leaves in force and whether it counts as
// explicit. `cmd/go` marks `-mod` explicit only once it is set to a non-empty value (an empty
// `-mod=` keeps automatic vendor selection), and the last assignment wins.
func explicitGoModFlag(goflags string) (string, bool) {
	vals, ok := goFlagValues(goflags, "mod")
	if !ok {
		return "", false
	}
	explicit := false
	for _, v := range vals {
		if v != "" {
			explicit = true
		}
	}
	if !explicit {
		return "", false
	}
	return vals[len(vals)-1], true
}

// goVersionAtLeast114 reports whether `gover.Compare(v, "1.14") >= 0`, as `cmd/go` decides
// automatic vendoring. A malformed version compares lowest; "1.14" equals "1.14.0"; a prerelease
// precedes its release ("1.14rc1" < "1.14") but follows every earlier one ("1.22rc1" > "1.14").
func goVersionAtLeast114(v string) bool {
	return goVersionAtLeastMinor(v, 14)
}

// goVersionAtLeastMinor reports whether `gover.Compare(v, "1.<minor>") >= 0` (see
// goVersionAtLeast114).
func goVersionAtLeastMinor(v string, threshold int) bool {
	cutInt := func(x string) (int, string, bool) {
		i := 0
		for i < len(x) && '0' <= x[i] && x[i] <= '9' {
			i++
		}
		if i == 0 || (x[0] == '0' && i != 1) {
			return 0, "", false
		}
		n, err := strconv.Atoi(x[:i])
		if err != nil {
			n = int(^uint(0) >> 1)
		}
		return n, x[i:], true
	}
	major, rest, ok := cutInt(v)
	if !ok {
		return false
	}
	if rest == "" {
		return major > 1
	}
	if rest[0] != '.' {
		return false
	}
	minor, rest, ok := cutInt(rest[1:])
	if !ok {
		return false
	}
	prerelease := false
	switch {
	case rest == "":
	case rest[0] == '.':
		if _, after, ok := cutInt(rest[1:]); !ok || after != "" {
			return false
		}
	default:
		i := 0
		for i < len(rest) && (rest[i] < '0' || rest[i] > '9') {
			if rest[i] < 'a' || rest[i] > 'z' {
				return false
			}
			i++
		}
		if i == 0 {
			return false
		}
		if rest[i:] != "" {
			if _, after, ok := cutInt(rest[i:]); !ok || after != "" {
				return false
			}
		}
		prerelease = true
	}
	if major != 1 {
		return major > 1
	}
	return minor > threshold || (minor == threshold && !prerelease)
}

func inspectMetaFile(path string, preLoadTime time.Time) metaFileState {
	linfo, err := os.Lstat(path)
	if err != nil {
		if os.IsNotExist(err) {
			return metaFileState{kind: metaFileAbsent}
		}
		return metaFileState{kind: metaFileInvalid}
	}
	var finfo os.FileInfo = linfo
	if linfo.Mode()&os.ModeSymlink != 0 {
		sinfo, serr := os.Stat(path)
		if serr != nil || !sinfo.Mode().IsRegular() {
			return metaFileState{kind: metaFileInvalid}
		}
		finfo = sinfo
	} else if !linfo.Mode().IsRegular() {
		return metaFileState{kind: metaFileInvalid}
	}
	if !preLoadTime.IsZero() && finfo.ModTime().After(preLoadTime) {
		return metaFileState{kind: metaFileInvalid}
	}
	b, ok := readRegularFileBytes(path)
	if !ok {
		return metaFileState{kind: metaFileInvalid}
	}
	return metaFileState{kind: metaFileRegular, sum: sha256.Sum256(b)}
}

func findGoWorkPath(targetDir, gwFlag string) string {
	if gwFlag == "" || gwFlag == "off" {
		return ""
	}
	if gwFlag != "auto" {
		if filepath.IsAbs(gwFlag) {
			return filepath.Clean(gwFlag)
		}
		return filepath.Clean(filepath.Join(targetDir, gwFlag))
	}
	dir, err := filepath.Abs(targetDir)
	if err != nil {
		return ""
	}
	for {
		cand := filepath.Join(dir, "go.work")
		if info, err := os.Stat(cand); err == nil && info.Mode().IsRegular() {
			return cand
		}
		parent := filepath.Dir(dir)
		if parent == dir {
			break
		}
		dir = parent
	}
	return ""
}

func modulesTextIsForWorkspace(vendorDir string) (bool, bool) {
	p := filepath.Join(vendorDir, "modules.txt")
	if _, err := os.Lstat(p); err != nil {
		if os.IsNotExist(err) {
			return false, true
		}
		return false, false
	}
	raw, ok := readRegularFilePrefixBytes(p, 512)
	if !ok {
		return false, false
	}
	line, _, _ := strings.Cut(string(raw), "\n")
	if annotations, ok := strings.CutPrefix(line, "## "); ok {
		for _, entry := range strings.Split(annotations, ";") {
			if strings.TrimSpace(entry) == "workspace" {
				return true, true
			}
		}
	}
	return false, true
}

func parseGoWorkDirectives(goWorkPath string) (string, []string, []goReplaceDirective) {
	raw, ok := readRegularFileBytes(goWorkPath)
	if !ok {
		return "", nil, nil
	}
	gwDir := filepath.Dir(goWorkPath)
	text := strings.TrimPrefix(string(raw), "\uFEFF")
	var goVersion string
	var goMods []string
	var replaces []goReplaceDirective
	var inUse, inRep bool
	addUse := func(rel string) {
		if rel == "" {
			return
		}
		d := rel
		if !filepath.IsAbs(d) {
			d = filepath.Join(gwDir, d)
		}
		goMods = append(goMods, filepath.Join(filepath.Clean(d), "go.mod"))
	}
	addRep := func(toks []goModToken) {
		arrow := -1
		for j, t := range toks {
			if t.isArrow() {
				arrow = j
				break
			}
		}
		if arrow < 1 || arrow+1 >= len(toks) {
			return
		}
		oldMod := toks[0].text
		oldVer := ""
		if arrow >= 2 {
			oldVer = toks[1].text
		}
		rhs := toks[arrow+1:]
		if len(rhs) == 1 || (len(rhs) >= 1 && isLocalGoReplacePath(rhs[0].text)) {
			d := rhs[0].text
			if !filepath.IsAbs(d) {
				d = filepath.Join(gwDir, d)
			}
			replaces = append(replaces, goReplaceDirective{
				oldMod:  oldMod,
				oldVer:  oldVer,
				isLocal: true,
				dir:     filepath.Clean(d),
			})
		} else if len(rhs) >= 2 && strings.HasPrefix(rhs[1].text, "v") {
			replaces = append(replaces, goReplaceDirective{
				oldMod:  oldMod,
				oldVer:  oldVer,
				isLocal: false,
				newMod:  rhs[0].text,
				newVer:  rhs[1].text,
			})
		}
	}
	for _, line := range strings.Split(text, "\n") {
		toks := tokenizeSimpleGoModLine(line)
		if len(toks) == 0 {
			continue
		}
		if inUse {
			if toks[0].isRParen() {
				inUse = false
				continue
			}
			addUse(toks[0].text)
			continue
		}
		if inRep {
			if toks[0].isRParen() {
				inRep = false
				continue
			}
			addRep(toks)
			continue
		}
		if toks[0].quoted {
			continue
		}
		switch toks[0].text {
		case "go":
			if len(toks) >= 2 && !toks[1].isLParen() && !toks[1].isRParen() {
				goVersion = toks[1].text
			}
		case "use":
			if len(toks) == 2 && toks[1].isLParen() {
				inUse = true
			} else if len(toks) >= 2 && !toks[1].isLParen() && !toks[1].isRParen() {
				addUse(toks[1].text)
			} else if len(toks) >= 4 && toks[1].isLParen() && toks[len(toks)-1].isRParen() {
				addUse(toks[2].text)
			}
		case "replace":
			if len(toks) == 2 && toks[1].isLParen() {
				inRep = true
			} else if len(toks) >= 4 && toks[1].isLParen() && toks[len(toks)-1].isRParen() {
				addRep(toks[2 : len(toks)-1])
			} else if len(toks) >= 3 {
				addRep(toks[1:])
			}
		}
	}
	return goVersion, goMods, replaces
}

func collectPreLoadModuleGraph(targetDir string, scopes packageScopes) preLoadModuleGraph {
	out := preLoadModuleGraph{
		preLoadModMeta:        make(map[string]preLoadMetaSnap),
		preLoadUnpackedMod:    make(map[string]metaFileState),
		preLoadManifestHashes: make(map[string][32]byte),
		preLoadManifestStates: make(map[string]metaFileState),
		preLoadGoModStates:    make(map[string]metaFileState),
	}
	out.relPatternDirsDigest, out.relPatternDirsOK = computeRelPatternDirsDigest(
		targetDir,
		scopes.routePatterns,
		scopes.schemaPatterns,
	)
	goflags := scopes.goflags
	goWorkPath := findGoWorkPath(targetDir, scopes.gowork)

	var modRootDir string
	if dir, err := filepath.Abs(targetDir); err == nil {
		for {
			cand := filepath.Join(dir, "go.mod")
			if info, err := os.Stat(cand); err == nil && info.Mode().IsRegular() {
				modRootDir = dir
				break
			}
			parent := filepath.Dir(dir)
			if parent == dir {
				break
			}
			dir = parent
		}
	}
	var rootGoMod string
	if mf, ok := extractGoFlagValue(goflags, "modfile"); ok && mf != "" {
		if filepath.IsAbs(mf) {
			rootGoMod = filepath.Clean(mf)
		} else {
			rootGoMod = filepath.Clean(filepath.Join(targetDir, mf))
		}
	} else if modRootDir != "" {
		rootGoMod = filepath.Join(modRootDir, "go.mod")
	}
	if rootGoMod != "" {
		cleanRoot := filepath.Clean(rootGoMod)
		out.rootGoModPath = cleanRoot
		rootGoSum := strings.TrimSuffix(cleanRoot, ".mod") + ".sum"
		out.rootGoSumPath = rootGoSum
		out.preLoadManifestStates[rootGoSum] = inspectOptionalManifest(rootGoSum)
	}

	var seedGoMods []string
	var workGoVersion string
	var workReplaces []goReplaceDirective
	if goWorkPath != "" {
		cleanWork := filepath.Clean(goWorkPath)
		out.goWorkPath = cleanWork
		out.preLoadManifestStates[cleanWork] = inspectOptionalManifest(cleanWork)
		workSum := cleanWork + ".sum"
		out.goWorkSumPath = workSum
		out.preLoadManifestStates[workSum] = inspectOptionalManifest(workSum)
		var workMods []string
		workGoVersion, workMods, workReplaces = parseGoWorkDirectives(goWorkPath)
		seedGoMods = append(seedGoMods, workMods...)
	} else if rootGoMod != "" {
		seedGoMods = append(seedGoMods, rootGoMod)
	}

	var memberReplaces []goReplaceDirective
	var rootGoVersion string
	var queue [][2]string
	seenSeed := make(map[string]bool)
	seenMain := make(map[string]bool)
	for idx, gm := range seedGoMods {
		clean := filepath.Clean(gm)
		if seenSeed[clean] {
			continue
		}
		seenSeed[clean] = true
		if raw, ok := readRegularFileBytes(clean); ok {
			out.preLoadManifestHashes[clean] = sha256.Sum256(raw)
			baseDir := filepath.Dir(clean)
			if idx == 0 && goWorkPath == "" && modRootDir != "" {
				baseDir = modRootDir
			}
			parsed := parseGoModFullFromBytes(raw, baseDir)
			if idx == 0 && goWorkPath == "" {
				rootGoVersion = parsed.goVersion
			}
			if parsed.modulePath != "" && !seenMain[parsed.modulePath] {
				seenMain[parsed.modulePath] = true
				out.mainModules = append(out.mainModules, parsed.modulePath)
				out.mainModuleRoots = append(out.mainModuleRoots, localModuleRoot{
					modPath: parsed.modulePath,
					dir:     filepath.Clean(baseDir),
				})
			}
			queue = append(queue, parsed.requires...)
			memberReplaces = append(memberReplaces, parsed.replaces...)
			if goWorkPath == "" {
				out.rootRequires = make(map[string]bool, len(parsed.requires))
				for _, req := range parsed.requires {
					out.rootRequires[req[0]] = true
				}
			}
		}
	}
	out.prunedGraph = goWorkPath == "" && goVersionAtLeastMinor(rootGoVersion, 17)

	// Match Go's exact `setDefaultBuildMod` automatic vendor detection, including `go >= 1.14`
	// from `go.work`/`go.mod` and the `## workspace` marker check in `vendor/modules.txt`, and
	// ALWAYS snapshot `<vendorBase>/vendor/modules.txt` (for explicit `-mod=vendor`, automatic
	// vendor mode, and legitimately absent `vendor/modules.txt` alike).
	inWorkspace := goWorkPath != ""
	vendorBase := ""
	vendorGoVersion := ""
	if inWorkspace {
		vendorBase = filepath.Dir(goWorkPath)
		vendorGoVersion = workGoVersion
	} else if modRootDir != "" {
		vendorBase = modRootDir
		vendorGoVersion = rootGoVersion
	}
	if modFlag, explicit := explicitGoModFlag(goflags); explicit {
		out.vendorMode = modFlag == "vendor"
	} else if vendorBase != "" && goVersionAtLeast114(vendorGoVersion) {
		vendorDir := filepath.Join(vendorBase, "vendor")
		if fi, err := os.Stat(vendorDir); err == nil && fi.IsDir() {
			if vendoredWorkspace, ok := modulesTextIsForWorkspace(vendorDir); ok && vendoredWorkspace == inWorkspace {
				out.vendorMode = true
			}
		}
	}
	if vendorBase != "" {
		vendorDir := filepath.Clean(filepath.Join(vendorBase, "vendor"))
		out.vendorDirPath = vendorDir
		out.vendorDirState = inspectVendorDir(vendorDir)
		modTxt := filepath.Clean(filepath.Join(vendorDir, "modules.txt"))
		out.vendorModulesTxtPath = modTxt
		out.preLoadManifestStates[modTxt] = inspectOptionalManifest(modTxt)
	}

	type replaceTarget struct {
		isLocal bool
		dir     string
		newMod  string
		newVer  string
	}
	workExact := make(map[[2]string]replaceTarget)
	workAny := make(map[string]replaceTarget)
	memberExact := make(map[[2]string]replaceTarget)
	memberAny := make(map[string]replaceTarget)
	recordReplace := func(exact map[[2]string]replaceTarget, anyMap map[string]replaceTarget, r goReplaceDirective) {
		tgt := replaceTarget{isLocal: r.isLocal, dir: r.dir, newMod: r.newMod, newVer: r.newVer}
		if r.oldVer != "" {
			exact[[2]string{r.oldMod, r.oldVer}] = tgt
		} else {
			anyMap[r.oldMod] = tgt
		}
	}
	for _, r := range workReplaces {
		recordReplace(workExact, workAny, r)
	}
	for _, r := range memberReplaces {
		recordReplace(memberExact, memberAny, r)
	}
	// Snapshot the `go.mod` of EVERY declared local replacement, imported or not and in vendor
	// mode too, so a replacement manifest that exists only while `go list` runs is reported and
	// caught by the host. Each replacement's module path and directory is also a root `cmd/go`
	// consults when resolving an import (see `collectImportCandidateDirs`).
	seenLocalRepRoot := make(map[[2]string]bool)
	recordAllLocalReplace := func(r goReplaceDirective) {
		if !r.isLocal || r.dir == "" {
			return
		}
		cleanDir := filepath.Clean(r.dir)
		if r.oldMod != "" && !seenLocalRepRoot[[2]string{r.oldMod, cleanDir}] {
			seenLocalRepRoot[[2]string{r.oldMod, cleanDir}] = true
			out.localReplaceRoots = append(out.localReplaceRoots, localModuleRoot{modPath: r.oldMod, dir: cleanDir})
		}
		repGoMod := filepath.Clean(filepath.Join(cleanDir, "go.mod"))
		if _, seen := out.preLoadGoModStates[repGoMod]; seen {
			return
		}
		st := inspectGoModManifest(repGoMod)
		out.preLoadGoModStates[repGoMod] = st
		out.allLocalReplaceGoMods = append(out.allLocalReplaceGoMods, repGoMod)
		if st.kind == metaFileRegular {
			out.preLoadManifestHashes[repGoMod] = st.sum
		}
	}
	for _, r := range workReplaces {
		recordAllLocalReplace(r)
	}
	for _, r := range memberReplaces {
		recordAllLocalReplace(r)
	}
	// Match Go's exact `modload.replacementFrom` precedence:
	// 1. `go.work` exact `(modPath, modVer)`, then `go.work` wildcard `(modPath, "")`;
	// 2. member `go.mod` exact `(modPath, modVer)`, then member `go.mod` wildcard `(modPath, "")`.
	resolveReplace := func(modPath, modVer string) (replaceTarget, bool) {
		if modVer != "" {
			if t, ok := workExact[[2]string{modPath, modVer}]; ok {
				return t, true
			}
		}
		if t, ok := workAny[modPath]; ok {
			return t, true
		}
		if modVer != "" {
			if t, ok := memberExact[[2]string{modPath, modVer}]; ok {
				return t, true
			}
		}
		if t, ok := memberAny[modPath]; ok {
			return t, true
		}
		return replaceTarget{}, false
	}

	if out.vendorMode {
		return out
	}

	seenLocalRepPath := make(map[string]bool)
	seenLocalDir := make(map[string]bool)
	seenRemote := make(map[[3]string]bool)
	for len(queue) > 0 {
		mv := queue[len(queue)-1]
		queue = queue[:len(queue)-1]
		modPath, modVer := mv[0], mv[1]
		if modPath == "" || seenMain[modPath] {
			continue
		}
		// A dependency's `go.mod` may require a non-canonical version (`v1.0`); `cmd/go` selects
		// and stores the canonical one (`v1.0.0`), so track that directory.
		if cv := module.CanonicalVersion(modVer); cv != "" {
			modVer = cv
		}
		effPath, effVer := modPath, modVer
		if matched, ok := resolveReplace(modPath, modVer); ok {
			if matched.isLocal {
				if !seenLocalRepPath[modPath] {
					seenLocalRepPath[modPath] = true
					out.localReplacePaths = append(out.localReplacePaths, modPath)
				}
				if !seenLocalDir[matched.dir] {
					seenLocalDir[matched.dir] = true
					repGoMod := filepath.Clean(filepath.Join(matched.dir, "go.mod"))
					if raw, ok := readRegularFileBytes(repGoMod); ok {
						out.preLoadManifestHashes[repGoMod] = sha256.Sum256(raw)
						parsed := parseGoModFullFromBytes(raw, matched.dir)
						queue = append(queue, parsed.requires...)
					}
				}
				continue
			}
			effPath, effVer = matched.newMod, matched.newVer
			if cv := module.CanonicalVersion(effVer); cv != "" {
				effVer = cv
			}
		}
		if scopes.gomodcache == "" || effPath == "" || effVer == "" || !strings.HasPrefix(effVer, "v") {
			continue
		}
		key := [3]string{modPath, effPath, effVer}
		if seenRemote[key] {
			continue
		}
		seenRemote[key] = true
		escPath := escapeGoModCacheString(effPath)
		escVer := escapeGoModCacheString(effVer)
		base := "cache/download/" + escPath + "/@v/" + escVer
		out.remoteModules = append(out.remoteModules, remoteGraphModule{
			declaredPath: modPath,
			effPath:      effPath,
			effVer:       effVer,
			metaBase:     base,
		})
		if _, snapped := out.preLoadModMeta[base]; !snapped {
			if segs, ok := validRelSegments(base); ok {
				fullBase := filepath.Join(append([]string{scopes.gomodcache}, segs...)...)
				_, partialErr := os.Lstat(fullBase + ".partial")
				hasPartial := partialErr == nil || !os.IsNotExist(partialErr)
				modState := inspectMetaFile(fullBase+".mod", time.Time{})
				zipState := inspectMetaFile(fullBase+".ziphash", time.Time{})
				out.preLoadModMeta[base] = preLoadMetaSnap{
					modState:   modState,
					zipState:   zipState,
					hasPartial: hasPartial,
				}
				if modState.kind == metaFileRegular {
					if raw, ok := readRegularFileBytes(fullBase + ".mod"); ok {
						parsed := parseGoModFullFromBytes(raw, "")
						queue = append(queue, parsed.requires...)
					}
				}
			}
		}
		unpackedRel := escPath + "@" + escVer + "/go.mod"
		if _, snapped := out.preLoadUnpackedMod[unpackedRel]; !snapped {
			if segs, ok := validRelSegments(unpackedRel); ok {
				unpackedAbs := filepath.Join(append([]string{scopes.gomodcache}, segs...)...)
				out.preLoadUnpackedMod[unpackedRel] = inspectMetaFile(unpackedAbs, time.Time{})
			}
		}
	}
	return out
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

func hasUncacheableRemoteWildcard(scopes packageScopes, preGraph preLoadModuleGraph) bool {
	allPats := append(append([]string(nil), scopes.routePatterns...), scopes.schemaPatterns...)
	for _, pat := range allPats {
		if pat == "all" || pat == "std" || pat == "cmd" {
			return true
		}
		if !strings.Contains(pat, "...") || pat == "." || strings.HasPrefix(pat, "./") || pat == ".." || strings.HasPrefix(pat, "../") {
			continue
		}
		for _, rm := range preGraph.remoteModules {
			if patternMayMatchGoModule(pat, rm.declaredPath) {
				return true
			}
		}
		// Any non-relative wildcard whose prefix is not enclosed within a main module or local
		// replacement can match stdlib or remote modules; decline caching cleanly.
		enclosedLocally := false
		head := strings.TrimSuffix(pat[:strings.Index(pat, "...")], "/")
		if head != "" {
			for _, m := range preGraph.mainModules {
				if head == m || strings.HasPrefix(head, m+"/") {
					enclosedLocally = true
					break
				}
			}
			if !enclosedLocally {
				for _, r := range preGraph.localReplacePaths {
					if head == r || strings.HasPrefix(head, r+"/") {
						enclosedLocally = true
						break
					}
				}
			}
		}
		if !enclosedLocally {
			return true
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

func mergeGraphRemoteModules(
	gomodcache string,
	remoteModules []remoteGraphModule,
	loadedPackagePaths []string,
	gomodcacheRelDirs []string,
	gomodcacheMetaRelPaths []string,
) ([]string, []string, []string) {
	if gomodcache == "" || len(remoteModules) == 0 {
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

	// Record download metadata for EVERY required remote module in the module graph (so deleting
	// or corrupting an unimported requirement's `.mod` in eager `go 1.16` or lazy `go 1.17+`
	// always invalidates both local and Store caches).
	for _, rm := range remoteModules {
		seenMeta[rm.metaBase] = true
	}

	// For any remote module whose declared path is a prefix of a loaded package path, also track
	// its module root dir and every intermediate/leaf candidate subpackage shadow path.
	for _, pkgPath := range loadedPackagePaths {
		for _, rm := range remoteModules {
			if pkgPath != rm.declaredPath && !strings.HasPrefix(pkgPath, rm.declaredPath+"/") {
				continue
			}
			modRootRel := escapeGoModCacheString(rm.effPath) + "@" + escapeGoModCacheString(rm.effVer)
			if segs, ok := validRelSegments(modRootRel); ok {
				modRootAbs := filepath.Join(append([]string{gomodcache}, segs...)...)
				if info, err := os.Stat(modRootAbs); err == nil && info.IsDir() {
					seenDirs[modRootRel] = true
				} else {
					seenShadow[modRootRel] = true
				}
			}
			relSub := strings.TrimPrefix(strings.TrimPrefix(pkgPath, rm.declaredPath), "/")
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
		preLoadTime time.Time
		preGraph    preLoadModuleGraph
	)
	effectiveEnv := buildEffectiveGoEnv(scopes)
	if scopes.includeLoadedModules {
		preLoadTime = time.Now()
		preGraph = collectPreLoadModuleGraph(targetDir, scopes)
	}
	routeRes, err := load.LoadWithEnv(targetDir, effectiveEnv, scopes.includeLoadedModules, scopes.routePatterns...)
	if err != nil {
		return err
	}
	schemaRes := routeRes
	if !sameStrings(scopes.routePatterns, scopes.schemaPatterns) {
		schemaRes, err = load.LoadWithEnv(targetDir, effectiveEnv, scopes.includeLoadedModules, scopes.schemaPatterns...)
		if err != nil {
			return err
		}
	}

	var (
		loadedModules                  []string
		loadedPackageDirs              []string
		loadedRouteRootDirs            []string
		loadedSchemaRootDirs           []string
		loadedGorootRelDirs            []string
		loadedGomodcacheRelDirs        []string
		loadedGomodcacheMetaRelPaths   []string
		loadedGomodcacheShadowRelPaths []string
		loadedExternalDepsDigest       string
		loadedParsedLocalFiles         []facts.ParsedFileDigest
		loadedPackagePaths             []string
		loadedHasCgo                   bool
		loadedHasEmbed                 bool
		loadedHasAdjustedPositions     bool
		loadedVendorDirPresent         *bool
		loadedRelPatternDirsDigest     string
		loadedImportCandidateDirs      []string
		loadedBuildContext             string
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
		closureResults := []*load.Result{routeRes}
		if schemaRes != routeRes {
			closureResults = append(closureResults, schemaRes)
		}
		implicitDepsOK := true
		if len(routeRes.Errors) == 0 && len(schemaRes.Errors) == 0 {
			if mainPkgs := loadedMainPackagePaths(closureResults...); len(mainPkgs) > 0 {
				impRes, impErr := load.LoadImplicitMainDeps(targetDir, effectiveEnv, mainPkgs)
				if impErr != nil || impRes == nil || len(impRes.Errors) > 0 {
					implicitDepsOK = false
				} else {
					closureResults = append(closureResults, impRes)
				}
			}
		}

		loadedPackageDirs = loadedPackageDirsOf(scopes.goroot, scopes.gomodcache, closureResults...)
		loadedRouteRootDirs = loadedRootDirsOf(scopes.goroot, scopes.gomodcache, routeRes)
		loadedSchemaRootDirs = loadedRootDirsOf(scopes.goroot, scopes.gomodcache, schemaRes)
		loadedGorootRelDirs, loadedGomodcacheRelDirs, loadedGomodcacheMetaRelPaths = loadedExternalRootRelDirsOf(scopes.goroot, scopes.gomodcache, closureResults...)
		loadedPackagePaths = loadedPackagePathsOf(closureResults...)
		effectiveVendor := preGraph.vendorMode && len(loadedGomodcacheRelDirs) == 0 && len(loadedGomodcacheMetaRelPaths) == 0
		if !effectiveVendor {
			loadedGomodcacheRelDirs, loadedGomodcacheMetaRelPaths, loadedGomodcacheShadowRelPaths = mergeGraphRemoteModules(
				scopes.gomodcache,
				preGraph.remoteModules,
				loadedPackagePaths,
				loadedGomodcacheRelDirs,
				loadedGomodcacheMetaRelPaths,
			)
		}
		loadedHasCgo = loadedHasCgoOf(scopes.goroot, closureResults...)
		loadedHasEmbed = loadedHasEmbedOf(closureResults...)
		loadedHasAdjustedPositions = loadedHasAdjustedPositionsOf(scopes.goroot, routeRes, schemaRes)
		if len(routeRes.Errors) == 0 && len(schemaRes.Errors) == 0 && implicitDepsOK {
			loadedModules = loadedModulesOf(closureResults...)
		}
		parsedHashes, parsedRawHashes, parsedHashesOK := mergeParsedFileHashes(routeRes, schemaRes)
		effectiveBuildCtx, buildCtxText, buildCtxErr := load.QueryBuildContextText(targetDir, effectiveEnv)
		buildCtxOK := buildCtxErr == nil
		if buildCtxOK && scopes.goroot != "" {
			effectiveBuildCtx.GOROOT = scopes.goroot
		}
		var localFilesOK bool
		var importCandidateDirs []string
		if parsedHashesOK && implicitDepsOK && buildCtxOK && !loadedHasEmbed && !loadedHasCgo {
			loadedParsedLocalFiles, importCandidateDirs, localFilesOK = collectVerifiedLocalFiles(
				targetDir,
				scopes.goroot,
				scopes.gomodcache,
				effectiveEnv,
				effectiveBuildCtx,
				parsedRawHashes,
				loadedPackagePaths,
				scopes,
				preGraph,
				routeRes,
				schemaRes,
				closureResults,
			)
		}
		if parsedHashesOK && implicitDepsOK && buildCtxOK && localFilesOK && !loadedHasEmbed && !hasUncacheableRemoteWildcard(scopes, preGraph) {
			mustExist, knownByDir := collectListedExternalFiles(scopes.goroot, scopes.gomodcache, closureResults...)
			integrity = &extDepsLoadIntegrity{
				preLoadTime:        preLoadTime,
				parsedFileHashes:   parsedHashes,
				preLoadModMeta:     preGraph.preLoadModMeta,
				preLoadUnpackedMod: preGraph.preLoadUnpackedMod,
				mustExistFiles:     mustExist,
				knownListedByDir:   knownByDir,
				buildCtx:           effectiveBuildCtx,
				results:            closureResults,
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
		if loadedExternalDepsDigest == "" {
			loadedParsedLocalFiles = nil
		} else if localFilesOK {
			vendorPresent := preGraph.vendorDirState == vendorDirDir
			loadedVendorDirPresent = &vendorPresent
			loadedRelPatternDirsDigest = preGraph.relPatternDirsDigest
			loadedImportCandidateDirs = importCandidateDirs
			loadedBuildContext = buildCtxText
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
		LoadedRouteRootDirs:            loadedRouteRootDirs,
		LoadedSchemaRootDirs:           loadedSchemaRootDirs,
		LoadedGorootRelDirs:            loadedGorootRelDirs,
		LoadedGomodcacheRelDirs:        loadedGomodcacheRelDirs,
		LoadedGomodcacheMetaRelPaths:   loadedGomodcacheMetaRelPaths,
		LoadedGomodcacheShadowRelPaths: loadedGomodcacheShadowRelPaths,
		LoadedExternalDepsDigest:       loadedExternalDepsDigest,
		LoadedParsedLocalFiles:         loadedParsedLocalFiles,
		LoadedPackagePaths:             loadedPackagePaths,
		LoadedHasCgo:                   loadedHasCgo,
		LoadedHasEmbed:                 loadedHasEmbed,
		LoadedHasAdjustedPositions:     loadedHasAdjustedPositions,
		LoadedVendorDirPresent:         loadedVendorDirPresent,
		LoadedRelPatternDirsDigest:     loadedRelPatternDirsDigest,
		LoadedImportCandidateDirs:      loadedImportCandidateDirs,
		LoadedBuildContext:             loadedBuildContext,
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

// loadedMainPackagePaths returns the distinct package import paths of all loaded `package main`
// targets so `cmd/go`'s full linker-implicit dependency set (such as `runtime`, `math` on ARM,
// `runtime/cgo` under external linking, or instrumentation runtimes) can be queried directly from
// `go list -deps`.
func loadedMainPackagePaths(results ...*load.Result) []string {
	seen := map[string]bool{}
	visited := map[*packages.Package]bool{}
	var visit func(*packages.Package)
	visit = func(pkg *packages.Package) {
		if pkg == nil || visited[pkg] {
			return
		}
		visited[pkg] = true
		if pkg.Name == "main" && pkg.PkgPath != "" && pkg.PkgPath != "command-line-arguments" {
			seen[pkg.PkgPath] = true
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
	for p := range seen {
		out = append(out, p)
	}
	sort.Strings(out)
	return out
}

func replaceNonTrailingVendor(x string) string {
	if !strings.Contains(x, "vendor") {
		return x
	}
	elems := strings.Split(x, "/")
	for i := 0; i < len(elems)-1; i++ {
		if elems[i] == "vendor" {
			elems[i] = "\x00"
		}
	}
	return strings.Join(elems, "/")
}

func matchSimpleWildcard(pattern, candidate string) bool {
	if !strings.Contains(pattern, "...") {
		return pattern == candidate
	}
	parts := strings.Split(pattern, "...")
	pos := 0
	for i, part := range parts {
		if i == 0 {
			if !strings.HasPrefix(candidate, part) {
				return false
			}
			pos = len(part)
			continue
		}
		if i == len(parts)-1 {
			if part == "" {
				return true
			}
			return len(candidate)-pos >= len(part) && strings.HasSuffix(candidate[pos:], part)
		}
		if part == "" {
			continue
		}
		idx := strings.Index(candidate[pos:], part)
		if idx < 0 {
			return false
		}
		pos += idx + len(part)
	}
	return true
}

func matchVendorExcludedWildcard(pat, cand string) bool {
	pParts := strings.Split(pat, "\x00")
	cParts := strings.Split(cand, "\x00")
	if len(pParts) != len(cParts) {
		return false
	}
	for i := range pParts {
		if !matchSimpleWildcard(pParts[i], cParts[i]) {
			return false
		}
	}
	return true
}

// matchGoWildcardPattern matches `cmd/internal/pkgpattern.MatchPattern`:
// only a trailing `/...` is optional (intermediate `/.../` never collapses to `/`), and
// wildcards never match a non-trailing `vendor` segment unless written explicitly.
func matchGoWildcardPattern(pattern, candidate string) bool {
	if strings.Contains(pattern, "\x00") || strings.Contains(candidate, "\x00") {
		return false
	}
	pat := replaceNonTrailingVendor(pattern)
	cand := replaceNonTrailingVendor(candidate)
	if base, ok := strings.CutSuffix(pat, "/\x00/..."); ok {
		return matchVendorExcludedWildcard(base+"/vendor", cand) || matchVendorExcludedWildcard(pat, cand)
	}
	if pat == "\x00/..." {
		return matchVendorExcludedWildcard("/vendor", cand) || matchVendorExcludedWildcard(pat, cand)
	}
	if base, ok := strings.CutSuffix(pat, "/..."); ok && matchVendorExcludedWildcard(base, cand) {
		return true
	}
	return matchVendorExcludedWildcard(pat, cand)
}

func hasNonTrailingVendorSegment(dirPrefix string) bool {
	if dirPrefix == "" || !strings.Contains(dirPrefix, "vendor") {
		return false
	}
	elems := strings.Split(dirPrefix, "/")
	for i := 0; i < len(elems)-1; i++ {
		if elems[i] == "vendor" {
			return true
		}
	}
	return false
}

func wildcardFixedDirPrefix(rest string) string {
	beforeDots := strings.Split(rest, "...")[0]
	idx := strings.LastIndexByte(beforeDots, '/')
	if idx < 0 {
		return ""
	}
	return beforeDots[:idx]
}

func patternMayMatchLocalModule(pattern, modPath string) bool {
	if pattern == "" || pattern == "." || strings.HasPrefix(pattern, "./") {
		return false
	}
	if matchGoWildcardPattern(pattern, modPath) {
		return true
	}
	if head, _, ok := strings.Cut(pattern, "..."); ok {
		if head == "" {
			return true
		}
		trimmed := strings.TrimSuffix(head, "/")
		if trimmed == "" {
			return true
		}
		if strings.HasPrefix(modPath, head) || strings.HasPrefix(trimmed, modPath+"/") || modPath == trimmed {
			return true
		}
		return strings.HasPrefix(modPath, trimmed+"/")
	}
	return strings.HasPrefix(pattern, modPath+"/")
}

func collectPatternDirs(targetDir string, patterns []string, preGraph preLoadModuleGraph) []string {
	absTarget, err := filepath.Abs(targetDir)
	if err != nil {
		return nil
	}
	cleanTarget := filepath.Clean(absTarget)
	seen := make(map[string]bool)
	walkMatching := func(root, startDir string, ignores goIgnorePatterns, pruneVendorDescendants, pruneVendorFromStart, checkRootIgnore bool, keep func(dir string) bool) {
		visited := make(map[string]bool)
		cleanStart := filepath.Clean(startDir)
		var walk func(dir string)
		walk = func(dir string) {
			cleanDir := filepath.Clean(dir)
			if visited[cleanDir] {
				return
			}
			visited[cleanDir] = true
			if cleanDir == root {
				if checkRootIgnore && ignores.shouldIgnore(".") {
					return
				}
			} else {
				if rel, rerr := filepath.Rel(root, cleanDir); rerr == nil && rel != "." && !strings.HasPrefix(rel, "..") {
					if ignores.shouldIgnore(filepath.ToSlash(rel)) {
						return
					}
				}
			}
			if keep(cleanDir) {
				seen[cleanDir] = true
			}
			// Match `cmd/go/internal/modload/search.go`: evaluate `vendor` itself as a package
			// directory, then prune descendants inside `vendor/` when vendor pruning applies.
			if pruneVendorDescendants && filepath.Base(cleanDir) == "vendor" && ((pruneVendorFromStart && cleanDir != cleanStart) || (!pruneVendorFromStart && cleanDir != root)) {
				return
			}
			entries, err := os.ReadDir(cleanDir)
			if err != nil {
				return
			}
			for _, entry := range entries {
				name := entry.Name()
				if name == "" || strings.HasPrefix(name, ".") || strings.HasPrefix(name, "_") || name == "testdata" {
					continue
				}
				full := filepath.Join(cleanDir, name)
				linfo, lerr := os.Lstat(full)
				if lerr != nil || linfo.Mode()&os.ModeSymlink != 0 || !linfo.IsDir() {
					continue
				}
				// Match `cmd/go` module-boundary rules: do not cross into nested submodules.
				if full != root {
					if gmInfo, gmErr := os.Stat(filepath.Join(full, "go.mod")); gmErr == nil && gmInfo.Mode().IsRegular() {
						continue
					}
					if rel, rerr := filepath.Rel(root, full); rerr == nil && rel != "." && !strings.HasPrefix(rel, "..") {
						if ignores.shouldIgnore(filepath.ToSlash(rel)) {
							continue
						}
					}
				}
				walk(full)
			}
		}
		if info, err := os.Stat(startDir); err == nil && info.IsDir() {
			walk(startDir)
		}
	}

	type modRoot struct {
		modPath string
		dir     string
		isMain  bool
		ignores goIgnorePatterns
	}
	var modRoots []modRoot
	var mainModPath, mainModDir string
	var mainIgnores goIgnorePatterns
	if preGraph.rootGoModPath != "" {
		if raw, ok := readRegularFileBytes(preGraph.rootGoModPath); ok {
			rootDir := filepath.Clean(filepath.Dir(preGraph.rootGoModPath))
			parsed := parseGoModFullFromBytes(raw, rootDir)
			mainIgnores = newGoIgnorePatterns(parsed.ignores)
			if parsed.modulePath != "" {
				mainModPath = parsed.modulePath
				mainModDir = rootDir
				modRoots = append(modRoots, modRoot{modPath: parsed.modulePath, dir: rootDir, isMain: true, ignores: mainIgnores})
			}
			for _, rep := range parsed.replaces {
				if rep.isLocal && rep.oldMod != "" && rep.dir != "" {
					repDir := filepath.Clean(rep.dir)
					var repIgnores goIgnorePatterns
					if repRaw, repOK := readRegularFileBytes(filepath.Join(repDir, "go.mod")); repOK {
						repIgnores = newGoIgnorePatterns(parseGoModFullFromBytes(repRaw, repDir).ignores)
					}
					modRoots = append(modRoots, modRoot{modPath: rep.oldMod, dir: repDir, isMain: false, ignores: repIgnores})
				}
			}
		}
	}
	candShadowedByMainDir := func(mr modRoot, cand string) bool {
		if mr.isMain || mainModPath == "" || mainModDir == "" {
			return false
		}
		sub, ok := strings.CutPrefix(cand, mainModPath+"/")
		if !ok || sub == "" {
			return false
		}
		// Match `cmd/go` native `ignore` directives in the main module's `go.mod`: an ignored
		// directory in the main module is skipped during wildcard traversal and does not shadow
		// an overlapping replacement.
		if mainIgnores.shouldIgnore(sub) {
			return false
		}
		// Match `cmd/go`'s per-directory main-module shadowing for wildcard patterns:
		// a candidate directory under a local replacement is shadowed only when every segment
		// from `mainModDir` down to `mainModDir/sub` is a real non-symlink directory that is
		// not inside a nested `go.mod` submodule.
		cur := mainModDir
		for _, seg := range strings.Split(sub, "/") {
			if seg == "" {
				return false
			}
			cur = filepath.Join(cur, seg)
			linfo, lerr := os.Lstat(cur)
			if lerr != nil || linfo.Mode()&os.ModeSymlink != 0 || !linfo.IsDir() {
				return false
			}
			if gmInfo, gmErr := os.Stat(filepath.Join(cur, "go.mod")); gmErr == nil && gmInfo.Mode().IsRegular() {
				return false
			}
		}
		return true
	}

	relWalkRoot := cleanTarget
	if mainModDir != "" && isPathUnderDir(cleanTarget, mainModDir) {
		relWalkRoot = mainModDir
	}

	for _, pat := range patterns {
		if pat == "." {
			seen[cleanTarget] = true
			continue
		}
		if pat == "./..." {
			walkMatching(relWalkRoot, cleanTarget, mainIgnores, true, true, true, func(string) bool { return true })
			continue
		}
		if rest, ok := strings.CutPrefix(pat, "./"); ok {
			if strings.Contains(rest, "...") {
				dirPrefix := wildcardFixedDirPrefix(rest)
				sub := cleanTarget
				if dirPrefix != "" {
					sub = filepath.Clean(filepath.Join(cleanTarget, filepath.FromSlash(dirPrefix)))
				}
				pruneVendor := !strings.Contains(pat, "vendor")
				walkMatching(relWalkRoot, sub, mainIgnores, pruneVendor, true, true, func(dir string) bool {
					rel, rerr := filepath.Rel(cleanTarget, dir)
					if rerr != nil {
						return false
					}
					cand := "."
					if rel != "." {
						cand = "./" + filepath.ToSlash(rel)
					}
					return matchGoWildcardPattern(pat, cand)
				})
			} else {
				sub := filepath.Clean(filepath.Join(cleanTarget, filepath.FromSlash(rest)))
				if info, err := os.Stat(sub); err == nil && info.IsDir() {
					seen[sub] = true
				}
			}
			continue
		}
		for _, mr := range modRoots {
			if pat == mr.modPath {
				if info, err := os.Stat(mr.dir); err == nil && info.IsDir() {
					seen[mr.dir] = true
				}
				continue
			}
			if rest, ok := strings.CutPrefix(pat, mr.modPath+"/"); ok {
				if strings.Contains(rest, "...") {
					dirPrefix := wildcardFixedDirPrefix(rest)
					if hasNonTrailingVendorSegment(dirPrefix) {
						continue
					}
					sub := mr.dir
					if dirPrefix != "" {
						sub = filepath.Clean(filepath.Join(mr.dir, filepath.FromSlash(dirPrefix)))
					}
					walkMatching(mr.dir, sub, mr.ignores, true, false, false, func(dir string) bool {
						rel, rerr := filepath.Rel(mr.dir, dir)
						if rerr != nil {
							return false
						}
						cand := mr.modPath
						if rel != "." {
							cand = mr.modPath + "/" + filepath.ToSlash(rel)
						}
						if candShadowedByMainDir(mr, cand) {
							return false
						}
						return matchGoWildcardPattern(pat, cand)
					})
				} else {
					sub := filepath.Clean(filepath.Join(mr.dir, filepath.FromSlash(rest)))
					if info, err := os.Stat(sub); err == nil && info.IsDir() {
						seen[sub] = true
					}
				}
				continue
			}
			if strings.Contains(pat, "...") && patternMayMatchLocalModule(pat, mr.modPath) {
				walkMatching(mr.dir, mr.dir, mr.ignores, true, false, false, func(dir string) bool {
					rel, rerr := filepath.Rel(mr.dir, dir)
					if rerr != nil {
						return false
					}
					cand := mr.modPath
					if rel != "." {
						cand = mr.modPath + "/" + filepath.ToSlash(rel)
					}
					if candShadowedByMainDir(mr, cand) {
						return false
					}
					return matchGoWildcardPattern(pat, cand)
				})
			}
		}
	}
	out := make([]string, 0, len(seen))
	for d := range seen {
		out = append(out, d)
	}
	sort.Strings(out)
	return out
}

func isGoPackageBuildInputFile(name string) bool {
	switch name {
	case "go.mod", "go.sum", "go.work", "go.work.sum", "modules.txt":
		return false
	}
	return isGoModuleInputFile(name)
}

func sameCleanOrEvalPath(a, b string) bool {
	if a == "" || b == "" {
		return a == b
	}
	ca, cb := filepath.Clean(a), filepath.Clean(b)
	if ca == cb {
		return true
	}
	ea, errA := filepath.EvalSymlinks(ca)
	eb, errB := filepath.EvalSymlinks(cb)
	return errA == nil && errB == nil && filepath.Clean(ea) == filepath.Clean(eb)
}

func sameResolvedModule(a, b *packages.Module) bool {
	if a == nil || b == nil {
		return a == b
	}
	if a.Path != b.Path || a.Version != b.Version || a.Main != b.Main || a.GoVersion != b.GoVersion {
		return false
	}
	if !sameCleanOrEvalPath(a.Dir, b.Dir) || !sameCleanOrEvalPath(a.GoMod, b.GoMod) {
		return false
	}
	if (a.Replace == nil) != (b.Replace == nil) {
		return false
	}
	if a.Replace != nil {
		if a.Replace.Path != b.Replace.Path || a.Replace.Version != b.Replace.Version || a.Replace.GoVersion != b.Replace.GoVersion {
			return false
		}
		if !sameCleanOrEvalPath(a.Replace.Dir, b.Replace.Dir) || !sameCleanOrEvalPath(a.Replace.GoMod, b.Replace.GoMod) {
			return false
		}
	}
	return true
}

func foldCanonicalFilename(name string) string {
	var b strings.Builder
	b.Grow(len(name))
	for _, r := range name {
		minR := r
		for f := unicode.SimpleFold(r); f != r; f = unicode.SimpleFold(f) {
			if f < minR {
				minR = f
			}
		}
		b.WriteRune(minR)
	}
	return b.String()
}

func hasCaseInsensitiveFilenameCollision(bpkg *build.Package) bool {
	seen := make(map[string]string)
	for _, list := range [][]string{
		bpkg.GoFiles,
		bpkg.CgoFiles,
		bpkg.IgnoredGoFiles,
		bpkg.IgnoredOtherFiles,
		bpkg.CFiles,
		bpkg.CXXFiles,
		bpkg.MFiles,
		bpkg.HFiles,
		bpkg.FFiles,
		bpkg.SFiles,
		bpkg.SwigFiles,
		bpkg.SwigCXXFiles,
		bpkg.SysoFiles,
		bpkg.TestGoFiles,
		bpkg.XTestGoFiles,
	} {
		for _, name := range list {
			key := foldCanonicalFilename(name)
			if prev, exists := seen[key]; exists && prev != name {
				return true
			}
			seen[key] = name
		}
	}
	return false
}

func dirHasSymlinkInsideModule(pkg *packages.Package, targetDir string) bool {
	if pkg.Dir == "" {
		return true
	}
	cleanDir := filepath.Clean(pkg.Dir)
	var modRoot string
	if pkg.Module != nil {
		if pkg.Module.Replace != nil && pkg.Module.Replace.Dir != "" {
			modRoot = pkg.Module.Replace.Dir
		} else if pkg.Module.Dir != "" {
			modRoot = pkg.Module.Dir
		}
	}
	if modRoot == "" {
		modRoot = targetDir
	}
	if modRoot == "" {
		return false
	}
	cleanRoot := filepath.Clean(modRoot)
	rel, err := filepath.Rel(cleanRoot, cleanDir)
	if err != nil || rel == ".." || strings.HasPrefix(rel, ".."+string(os.PathSeparator)) {
		if evalRoot, rerr := filepath.EvalSymlinks(cleanRoot); rerr == nil {
			cleanRoot = filepath.Clean(evalRoot)
			rel, err = filepath.Rel(cleanRoot, cleanDir)
		}
	}
	if err != nil || rel == "." || rel == ".." || strings.HasPrefix(rel, ".."+string(os.PathSeparator)) {
		return false
	}
	cur := cleanRoot
	for _, seg := range strings.Split(rel, string(os.PathSeparator)) {
		if seg == "" || seg == "." {
			continue
		}
		cur = filepath.Join(cur, seg)
		if info, lerr := os.Lstat(cur); lerr != nil || info.Mode()&os.ModeSymlink != 0 {
			return true
		}
	}
	return false
}

func verifiedPackageMatchesLoaded(want *packages.Package, got *load.VerifiedPackage) bool {
	if want == nil || got == nil {
		return false
	}
	if want.PkgPath != got.ImportPath || want.Name != got.Name {
		return false
	}
	if !sameCleanOrEvalPath(want.Dir, got.Dir) || !sameResolvedModule(want.Module, got.Module) {
		return false
	}
	wantActive := make([]string, 0, len(want.GoFiles))
	for _, f := range want.GoFiles {
		wantActive = append(wantActive, filepath.Base(f))
	}
	sort.Strings(wantActive)
	if !sameStrings(got.GoFiles, wantActive) {
		return false
	}
	gotOther := make([]string, 0, len(got.OtherFiles))
	for _, base := range got.OtherFiles {
		if isGoPackageBuildInputFile(base) && !strings.HasSuffix(base, ".go") {
			gotOther = append(gotOther, base)
		}
	}
	sort.Strings(gotOther)
	wantOther := make([]string, 0, len(want.OtherFiles))
	for _, f := range want.OtherFiles {
		base := filepath.Base(f)
		if isGoPackageBuildInputFile(base) && !strings.HasSuffix(base, ".go") {
			wantOther = append(wantOther, base)
		}
	}
	sort.Strings(wantOther)
	if !sameStrings(gotOther, wantOther) {
		return false
	}
	gotIgnoredGo := make([]string, 0, len(got.IgnoredGoFiles))
	for _, name := range got.IgnoredGoFiles {
		if !strings.HasSuffix(name, "_test.go") {
			gotIgnoredGo = append(gotIgnoredGo, name)
		}
	}
	sort.Strings(gotIgnoredGo)
	wantIgnoredGo := make([]string, 0, len(want.IgnoredFiles))
	for _, f := range want.IgnoredFiles {
		base := filepath.Base(f)
		if strings.HasSuffix(base, ".go") && !strings.HasSuffix(base, "_test.go") {
			wantIgnoredGo = append(wantIgnoredGo, base)
		}
	}
	sort.Strings(wantIgnoredGo)
	if !sameStrings(gotIgnoredGo, wantIgnoredGo) {
		return false
	}
	gotIgnoredOther := make([]string, 0, len(got.IgnoredOtherFiles))
	for _, base := range got.IgnoredOtherFiles {
		if isGoPackageBuildInputFile(base) && !strings.HasSuffix(base, ".go") {
			gotIgnoredOther = append(gotIgnoredOther, base)
		}
	}
	sort.Strings(gotIgnoredOther)
	wantIgnoredOther := make([]string, 0, len(want.IgnoredFiles))
	for _, f := range want.IgnoredFiles {
		base := filepath.Base(f)
		if isGoPackageBuildInputFile(base) && !strings.HasSuffix(base, ".go") {
			wantIgnoredOther = append(wantIgnoredOther, base)
		}
	}
	sort.Strings(wantIgnoredOther)
	return sameStrings(gotIgnoredOther, wantIgnoredOther)
}

func collectGoBuildOtherFiles(bpkg *build.Package) []string {
	out := make([]string, 0, len(bpkg.CFiles)+len(bpkg.CXXFiles)+len(bpkg.MFiles)+len(bpkg.HFiles)+len(bpkg.FFiles)+len(bpkg.SFiles)+len(bpkg.SwigFiles)+len(bpkg.SwigCXXFiles)+len(bpkg.SysoFiles))
	out = append(out, bpkg.CFiles...)
	out = append(out, bpkg.CXXFiles...)
	out = append(out, bpkg.MFiles...)
	out = append(out, bpkg.HFiles...)
	out = append(out, bpkg.FFiles...)
	out = append(out, bpkg.SFiles...)
	out = append(out, bpkg.SwigFiles...)
	out = append(out, bpkg.SwigCXXFiles...)
	out = append(out, bpkg.SysoFiles...)
	sort.Strings(out)
	return out
}

// collectVerifiedLocalFiles collects the exact clean file path and SHA-256 hex digest of every
// parsed local Go file, every local `*_test.go`, build-ignored `.go`, and non-Go build input
// (`.c`, `.h`, `.s`, `.cc`, `.syso`, `.swig`, ...) in loaded or pattern-covered directories
// (verified independently per load result via `go/build.Context.ImportDir`), and every local
// module manifest (`go.mod` / `vendor/modules.txt`), and re-verifies non-main module bindings
// against `cmd/go`. It also returns every competing local import candidate directory it proved
// free of `.go` files (see `collectImportCandidateDirs`), for the host to re-check before caching.
// Returns `(nil, nil, false)` on any mismatch or inconsistency.
func collectVerifiedLocalFiles(
	targetDir string,
	goroot string,
	gomodcache string,
	effectiveEnv []string,
	baseCtx build.Context,
	parsedRawHashes map[string][32]byte,
	loadedPackagePaths []string,
	scopes packageScopes,
	preGraph preLoadModuleGraph,
	routeRes *load.Result,
	schemaRes *load.Result,
	allResults []*load.Result,
) ([]facts.ParsedFileDigest, []string, bool) {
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
	isExternalPkg := func(pkg *packages.Package) bool {
		if pkg.Dir == "" {
			return false
		}
		clean := filepath.Clean(pkg.Dir)
		if isUnder(clean, cleanGoroot, evalGoroot) {
			return true
		}
		return isRemoteCachedModule(pkg) && isUnder(clean, cleanGomodcache, evalGomodcache)
	}

	baseCtx.UseAllFiles = false

	recorded := make(map[string]string)
	recordDigest := func(cleanPath string, sum [32]byte) bool {
		hexSum := hex.EncodeToString(sum[:])
		if prev, ok := recorded[cleanPath]; ok && prev != hexSum {
			return false
		}
		recorded[cleanPath] = hexSum
		return true
	}

	readPkgBuildFilesInDir := func(cleanDir string) (map[string][]byte, bool) {
		entries, err := os.ReadDir(cleanDir)
		if err != nil {
			return nil, false
		}
		dirBytes := make(map[string][]byte)
		for _, entry := range entries {
			name := entry.Name()
			if !isGoPackageBuildInputFile(name) || strings.HasPrefix(name, ".") || strings.HasPrefix(name, "_") {
				continue
			}
			full := filepath.Join(cleanDir, name)
			linfo, lerr := os.Lstat(full)
			if lerr != nil {
				return nil, false
			}
			if linfo.IsDir() {
				continue
			}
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
			} else if !linfo.Mode().IsRegular() {
				return nil, false
			}
			b, ok := readRegularFileBytes(full)
			if !ok {
				return nil, false
			}
			dirBytes[name] = b
		}
		return dirBytes, true
	}

	importDirInMem := func(cleanDir string, dirBytes map[string][]byte) (*build.Package, error) {
		ctx := baseCtx
		ctx.IsDir = func(p string) bool { return filepath.Clean(p) == cleanDir }
		ctx.HasSubdir = func(root, dir string) (string, bool) { return "", false }
		ctx.ReadDir = func(p string) ([]fs.FileInfo, error) {
			if filepath.Clean(p) != cleanDir {
				return nil, os.ErrNotExist
			}
			names := make([]string, 0, len(dirBytes))
			for name := range dirBytes {
				names = append(names, name)
			}
			sort.Strings(names)
			out := make([]fs.FileInfo, 0, len(names))
			for _, name := range names {
				out = append(out, memGoFileInfo{name: name, size: int64(len(dirBytes[name]))})
			}
			return out, nil
		}
		ctx.OpenFile = func(p string) (io.ReadCloser, error) {
			if filepath.Clean(filepath.Dir(p)) != cleanDir {
				return nil, os.ErrNotExist
			}
			data, ok := dirBytes[filepath.Base(p)]
			if !ok {
				return nil, os.ErrNotExist
			}
			return io.NopCloser(bytes.NewReader(data)), nil
		}
		return ctx.ImportDir(cleanDir, 0)
	}

	verifyLocalPackageDir := func(pkg *packages.Package, verified *load.VerifiedPackage) bool {
		if pkg.Dir == "" || dirHasSymlinkInsideModule(pkg, targetDir) {
			return false
		}
		cleanDir := filepath.Clean(pkg.Dir)
		dirBytes, ok := readPkgBuildFilesInDir(cleanDir)
		if !ok {
			return false
		}
		bpkg, err := importDirInMem(cleanDir, dirBytes)
		if err != nil || bpkg.Name != pkg.Name || hasCaseInsensitiveFilenameCollision(bpkg) {
			return false
		}
		// Embedding declines caching. `cmd/go` may report a package's embed patterns from a
		// stale cached scan, so the bytes on disk decide.
		if len(bpkg.EmbedPatterns) > 0 || !packageInputsAcceptable(baseCtx, cleanDir, dirBytes, bpkg) {
			return false
		}
		gotActive := make([]string, 0, len(bpkg.GoFiles)+len(bpkg.CgoFiles))
		gotActive = append(gotActive, bpkg.GoFiles...)
		gotActive = append(gotActive, bpkg.CgoFiles...)
		sort.Strings(gotActive)
		wantActive := make([]string, 0, len(pkg.GoFiles))
		for _, f := range pkg.GoFiles {
			wantActive = append(wantActive, filepath.Base(f))
		}
		sort.Strings(wantActive)
		if !sameStrings(gotActive, wantActive) {
			return false
		}
		gotOther := collectGoBuildOtherFiles(bpkg)
		wantOther := make([]string, 0, len(pkg.OtherFiles))
		for _, f := range pkg.OtherFiles {
			base := filepath.Base(f)
			if isGoPackageBuildInputFile(base) && !strings.HasSuffix(base, ".go") {
				wantOther = append(wantOther, base)
			}
		}
		sort.Strings(wantOther)
		if !sameStrings(gotOther, wantOther) {
			return false
		}
		gotIgnoredGo := make([]string, 0, len(bpkg.IgnoredGoFiles))
		for _, name := range bpkg.IgnoredGoFiles {
			if !strings.HasSuffix(name, "_test.go") {
				gotIgnoredGo = append(gotIgnoredGo, name)
			}
		}
		sort.Strings(gotIgnoredGo)
		wantIgnoredGo := make([]string, 0, len(pkg.IgnoredFiles))
		for _, f := range pkg.IgnoredFiles {
			base := filepath.Base(f)
			if strings.HasSuffix(base, ".go") && !strings.HasSuffix(base, "_test.go") {
				wantIgnoredGo = append(wantIgnoredGo, base)
			}
		}
		sort.Strings(wantIgnoredGo)
		if !sameStrings(gotIgnoredGo, wantIgnoredGo) {
			return false
		}
		gotIgnoredOther := append([]string(nil), bpkg.IgnoredOtherFiles...)
		sort.Strings(gotIgnoredOther)
		wantIgnoredOther := make([]string, 0, len(pkg.IgnoredFiles))
		for _, f := range pkg.IgnoredFiles {
			base := filepath.Base(f)
			if isGoPackageBuildInputFile(base) && !strings.HasSuffix(base, ".go") {
				wantIgnoredOther = append(wantIgnoredOther, base)
			}
		}
		sort.Strings(wantIgnoredOther)
		if !sameStrings(gotIgnoredOther, wantIgnoredOther) {
			return false
		}
		if verified != nil {
			gotTest := append([]string(nil), bpkg.TestGoFiles...)
			sort.Strings(gotTest)
			gotXTest := append([]string(nil), bpkg.XTestGoFiles...)
			sort.Strings(gotXTest)
			gotAllIgnoredGo := append([]string(nil), bpkg.IgnoredGoFiles...)
			sort.Strings(gotAllIgnoredGo)
			if !sameStrings(gotTest, verified.TestGoFiles) ||
				!sameStrings(gotXTest, verified.XTestGoFiles) ||
				!sameStrings(gotAllIgnoredGo, verified.IgnoredGoFiles) {
				return false
			}
		}
		// Record every package build-input file (`.go`, `*_test.go`, ignored `.go`, and `.c`/`.h`/
		// `.s`/etc.) so temporary deletion or ABA edits of any build input cannot cache cleanly.
		for name, data := range dirBytes {
			if !recordDigest(filepath.Join(cleanDir, name), sha256.Sum256(data)) {
				return false
			}
		}
		return true
	}

	verifyManifest := func(goModPath string, expectedMainPath string, expectedGoVersion string, isMain bool, checkGoVersion bool) ([]byte, bool) {
		if goModPath == "" {
			return nil, false
		}
		cleanMod := filepath.Clean(goModPath)
		raw, ok := readRegularFileBytes(cleanMod)
		if !ok {
			return nil, false
		}
		sum := sha256.Sum256(raw)
		if preSum, hadPre := preGraph.preLoadManifestHashes[cleanMod]; hadPre && preSum != sum {
			return nil, false
		}
		if isMain {
			parsed := parseGoModFullFromBytes(raw, filepath.Dir(cleanMod))
			if expectedMainPath != "" && parsed.modulePath != expectedMainPath {
				return nil, false
			}
			if checkGoVersion {
				// `cmd/go` reports `GoVersion: "1.16"` when the main `go.mod` omits a `go` line.
				effGoVer := parsed.goVersion
				if effGoVer == "" {
					effGoVer = "1.16"
				}
				if expectedGoVersion != "" && effGoVer != expectedGoVersion {
					return nil, false
				}
			}
		} else if checkGoVersion {
			parsed := parseGoModFullFromBytes(raw, filepath.Dir(cleanMod))
			// Non-main replaced modules omit `GoVersion` (`""`) when `go.mod` has no `go` line.
			if parsed.goVersion != expectedGoVersion {
				return nil, false
			}
		}
		if !recordDigest(cleanMod, sum) {
			return nil, false
		}
		return raw, true
	}

	externalParsedFiles := make(map[string]bool)
	verifiedManifests := make(map[string]bool)
	verifiedModuleMeta := make(map[string]bool)
	verifiedAbsentManifests := make(map[string]bool)
	verifiedAbsentGoMods := make(map[string]bool)
	loadedNonMainMods := make(map[string]*packages.Module)
	loadedNonMainPkgs := make(map[string]*packages.Package)
	verifiedByImportPath := make(map[string]*load.VerifiedPackage)

	verifyOptionalManifest := func(manifestPath string) bool {
		if manifestPath == "" {
			return true
		}
		clean := filepath.Clean(manifestPath)
		pre, hasPre := preGraph.preLoadManifestStates[clean]
		if !hasPre || pre.kind == metaFileInvalid {
			return false
		}
		cur := inspectOptionalManifest(clean)
		if cur.kind == metaFileInvalid || cur.kind != pre.kind {
			return false
		}
		if cur.kind == metaFileAbsent {
			verifiedAbsentManifests[clean] = true
			return true
		}
		if cur.sum != pre.sum || !recordDigest(clean, cur.sum) {
			return false
		}
		verifiedManifests[clean] = true
		return true
	}

	// Verify root manifests (`go.mod`, `go.sum`, `vendor/modules.txt`, and workspace manifests)
	// BOTH before and after `verifyResult`'s `VerifyPatternClosure` (`go list`) queries so any
	// temporary manifest edit in any window declines caching while legitimately absent optional
	// manifests (such as `go.sum` or `vendor/modules.txt` in dependency-free modules) cache cleanly.
	var rootGoModBytes []byte
	if preGraph.rootGoModPath != "" {
		cleanRootGM := filepath.Clean(preGraph.rootGoModPath)
		raw, ok := verifyManifest(cleanRootGM, "", "", false, false)
		if !ok {
			return nil, nil, false
		}
		verifiedManifests[cleanRootGM] = true
		rootGoModBytes = raw
	}
	if !verifyOptionalManifest(preGraph.rootGoSumPath) ||
		!verifyOptionalManifest(preGraph.vendorModulesTxtPath) ||
		!verifyOptionalManifest(preGraph.goWorkPath) ||
		!verifyOptionalManifest(preGraph.goWorkSumPath) {
		return nil, nil, false
	}
	for _, repGoMod := range preGraph.allLocalReplaceGoMods {
		pre, hasPre := preGraph.preLoadGoModStates[repGoMod]
		if !hasPre || pre.kind == metaFileInvalid {
			return nil, nil, false
		}
		cur := inspectGoModManifest(repGoMod)
		if cur.kind != pre.kind || cur.sum != pre.sum {
			return nil, nil, false
		}
		if cur.kind == metaFileAbsent {
			verifiedAbsentGoMods[repGoMod] = true
			continue
		}
		if !recordDigest(repGoMod, cur.sum) {
			return nil, nil, false
		}
		verifiedManifests[repGoMod] = true
	}
	if preGraph.vendorDirState == vendorDirInvalid || inspectVendorDir(preGraph.vendorDirPath) != preGraph.vendorDirState {
		return nil, nil, false
	}
	if !preGraph.relPatternDirsOK {
		return nil, nil, false
	}
	if curRelPatternDirs, ok := computeRelPatternDirsDigest(targetDir, scopes.routePatterns, scopes.schemaPatterns); !ok || curRelPatternDirs != preGraph.relPatternDirsDigest {
		return nil, nil, false
	}

	verifyResult := func(res *load.Result, checkParsedHashes bool, patterns []string, checkPatternDirs bool) bool {
		if res == nil {
			return true
		}
		var closureByPath map[string]*load.VerifiedPackage
		resRootDirs := make(map[string]bool)
		if checkPatternDirs {
			effPats := patterns
			if len(effPats) == 0 {
				effPats = []string{"./..."}
			}
			roots, byPath, err := load.VerifyPatternClosure(targetDir, effectiveEnv, effPats)
			if err != nil {
				return false
			}
			closureByPath = byPath
			for pp, vp := range byPath {
				if prev, exists := verifiedByImportPath[pp]; exists {
					if !sameCleanOrEvalPath(prev.Dir, vp.Dir) || !sameResolvedModule(prev.Module, vp.Module) {
						return false
					}
				} else {
					verifiedByImportPath[pp] = vp
				}
			}
			if len(roots) != len(res.Packages) {
				return false
			}
			rootByKey := make(map[string]*load.VerifiedPackage, len(roots))
			for _, vp := range roots {
				if _, dup := rootByKey[vp.ImportPath]; dup {
					return false
				}
				rootByKey[vp.ImportPath] = vp
			}
			seenRoots := make(map[string]bool, len(res.Packages))
			for _, pkg := range res.Packages {
				if pkg == nil || pkg.PkgPath == "" || seenRoots[pkg.PkgPath] {
					return false
				}
				seenRoots[pkg.PkgPath] = true
				vp, exists := rootByKey[pkg.PkgPath]
				if !exists || !verifiedPackageMatchesLoaded(pkg, vp) {
					return false
				}
				if pkg.Dir != "" {
					cDir := filepath.Clean(pkg.Dir)
					resRootDirs[cDir] = true
					if eDir, rerr := filepath.EvalSymlinks(cDir); rerr == nil && eDir != "" {
						resRootDirs[filepath.Clean(eDir)] = true
					}
				}
			}
		}

		resParsed := res.ParsedFileHashes
		visited := map[*packages.Package]bool{}
		okAll := true
		var visit func(*packages.Package)
		visit = func(pkg *packages.Package) {
			if !okAll || pkg == nil || visited[pkg] {
				return
			}
			visited[pkg] = true
			var verifiedPkg *load.VerifiedPackage
			if closureByPath != nil && pkg.PkgPath != "" && pkg.PkgPath != "unsafe" {
				vp, exists := closureByPath[pkg.PkgPath]
				if !exists || !verifiedPackageMatchesLoaded(pkg, vp) {
					okAll = false
					return
				}
				verifiedPkg = vp
			}
			if pkg.Module != nil && !pkg.Module.Main && pkg.Module.Path != "" {
				if prev, exists := loadedNonMainMods[pkg.Module.Path]; exists {
					if !sameResolvedModule(prev, pkg.Module) {
						okAll = false
						return
					}
				} else {
					loadedNonMainMods[pkg.Module.Path] = pkg.Module
				}
				if pkg.PkgPath != "" && pkg.Dir != "" && !isUnder(filepath.Clean(pkg.Dir), cleanGoroot, evalGoroot) {
					if prevPkg, exists := loadedNonMainPkgs[pkg.PkgPath]; exists {
						if !sameCleanOrEvalPath(prevPkg.Dir, pkg.Dir) || !sameResolvedModule(prevPkg.Module, pkg.Module) {
							okAll = false
							return
						}
					} else {
						loadedNonMainPkgs[pkg.PkgPath] = pkg
					}
				}
			}
			if isExternalPkg(pkg) || pkg.PkgPath == "unsafe" {
				for _, f := range pkg.CompiledGoFiles {
					if f != "" {
						externalParsedFiles[filepath.Clean(f)] = true
					}
				}
				for _, f := range pkg.GoFiles {
					if f != "" {
						externalParsedFiles[filepath.Clean(f)] = true
					}
				}
			} else {
				if checkParsedHashes {
					seenPkgFile := make(map[string]bool)
					checkParsed := func(f string) {
						if !okAll || f == "" {
							return
						}
						clean := filepath.Clean(f)
						if strings.HasSuffix(filepath.Base(clean), "_test.go") {
							okAll = false
							return
						}
						if seenPkgFile[clean] {
							return
						}
						seenPkgFile[clean] = true
						if isUnder(clean, cleanGoroot, evalGoroot) {
							return
						}
						if isRemoteCachedModule(pkg) && isUnder(clean, cleanGomodcache, evalGomodcache) {
							return
						}
						sum, found := resParsed[clean]
						if !found {
							if eval, err := filepath.EvalSymlinks(clean); err == nil && eval != "" {
								sum, found = resParsed[filepath.Clean(eval)]
							}
						}
						if !found {
							okAll = false
							return
						}
						if !recordDigest(clean, sum) {
							okAll = false
						}
					}
					for _, f := range pkg.CompiledGoFiles {
						checkParsed(f)
					}
					for _, f := range pkg.GoFiles {
						checkParsed(f)
					}
				}
				if okAll && !verifyLocalPackageDir(pkg, verifiedPkg) {
					okAll = false
				}
				if okAll && pkg.Module != nil {
					if pkg.Module.Main {
						gm := pkg.Module.GoMod
						if gm == "" && pkg.Module.Dir != "" {
							gm = filepath.Join(pkg.Module.Dir, "go.mod")
						}
						if gm != "" {
							cleanGM := filepath.Clean(gm)
							if !verifiedModuleMeta[cleanGM] {
								verifiedModuleMeta[cleanGM] = true
								verifiedManifests[cleanGM] = true
								if _, ok := verifyManifest(cleanGM, pkg.Module.Path, pkg.Module.GoVersion, true, true); !ok {
									okAll = false
								}
							}
						}
					} else if pkg.Module.Replace != nil && pkg.Module.Replace.Version == "" && pkg.Module.Replace.Dir != "" {
						gm := pkg.Module.Replace.GoMod
						if gm == "" {
							gm = filepath.Join(pkg.Module.Replace.Dir, "go.mod")
						}
						cleanGM := filepath.Clean(gm)
						if !verifiedModuleMeta[cleanGM] {
							verifiedModuleMeta[cleanGM] = true
							verifiedManifests[cleanGM] = true
							if _, ok := verifyManifest(cleanGM, "", pkg.Module.Replace.GoVersion, false, true); !ok {
								okAll = false
							}
						}
					}
				}
			}
			for _, imp := range pkg.Imports {
				visit(imp)
			}
		}
		for _, pkg := range res.Packages {
			visit(pkg)
		}
		if !okAll {
			return false
		}
		if checkPatternDirs {
			effPats := patterns
			if len(effPats) == 0 {
				effPats = []string{"./..."}
			}
			for _, dir := range collectPatternDirs(targetDir, effPats, preGraph) {
				if resRootDirs[dir] {
					continue
				}
				if eDir, err := filepath.EvalSymlinks(dir); err == nil && resRootDirs[filepath.Clean(eDir)] {
					continue
				}
				dirBytes, ok := readPkgBuildFilesInDir(dir)
				if !ok {
					return false
				}
				if len(dirBytes) == 0 {
					continue
				}
				_, err := importDirInMem(dir, dirBytes)
				var noGoErr *build.NoGoError
				if !errors.As(err, &noGoErr) {
					return false
				}
				for name, data := range dirBytes {
					if !recordDigest(filepath.Join(dir, name), sha256.Sum256(data)) {
						return false
					}
				}
			}
		}
		return true
	}

	if !verifyResult(routeRes, true, scopes.routePatterns, true) {
		return nil, nil, false
	}
	if schemaRes != routeRes {
		if !verifyResult(schemaRes, true, scopes.schemaPatterns, true) {
			return nil, nil, false
		}
	}
	for _, res := range allResults {
		if res == nil || res == routeRes || res == schemaRes {
			continue
		}
		if !verifyResult(res, false, nil, false) {
			return nil, nil, false
		}
	}

	// Re-verify non-main module resolution against the verified on-disk `go.mod` and the
	// post-load `VerifyPatternClosure` results so a temporary `replace` or `require` edit during
	// `packages.Load` cannot persist a graph loaded from a different replacement or version.
	if len(loadedNonMainMods) > 0 && preGraph.rootGoModPath != "" {
		parsedRoot := parseGoModFullFromBytes(rootGoModBytes, filepath.Dir(preGraph.rootGoModPath))
		for _, loadedMod := range loadedNonMainMods {
			var exactRep, wildRep *goReplaceDirective
			for i := range parsedRoot.replaces {
				r := &parsedRoot.replaces[i]
				if r.oldMod != loadedMod.Path {
					continue
				}
				if r.oldVer != "" && r.oldVer == loadedMod.Version {
					exactRep = r
				} else if r.oldVer == "" {
					wildRep = r
				}
			}
			activeRep := exactRep
			if activeRep == nil {
				activeRep = wildRep
			}
			if activeRep != nil {
				if activeRep.isLocal {
					if loadedMod.Replace == nil || loadedMod.Replace.Version != "" || !sameCleanOrEvalPath(loadedMod.Replace.Dir, activeRep.dir) {
						return nil, nil, false
					}
				} else {
					if loadedMod.Replace == nil || loadedMod.Replace.Path != activeRep.newMod || loadedMod.Replace.Version != activeRep.newVer {
						return nil, nil, false
					}
				}
			} else if loadedMod.Replace != nil {
				return nil, nil, false
			}
		}
		for pp, want := range loadedNonMainPkgs {
			got, ok := verifiedByImportPath[pp]
			if !ok || !sameCleanOrEvalPath(want.Dir, got.Dir) || !sameResolvedModule(want.Module, got.Module) {
				return nil, nil, false
			}
		}
	}
	candidateDirs, shieldGoMods, ok := collectImportCandidateDirs(allResults, preGraph)
	if !ok {
		return nil, nil, false
	}
	if !verifyRemoteImportCandidates(targetDir, gomodcache, effectiveEnv, allResults, preGraph) {
		return nil, nil, false
	}
	for _, gm := range shieldGoMods {
		if !recordDigest(gm.path, gm.sum) {
			return nil, nil, false
		}
		verifiedManifests[gm.path] = true
	}

	// Bracket all post-load `VerifyPatternClosure` queries against `verifiedManifests` and
	// `verifiedAbsentManifests` to confirm no manifest appeared, vanished, or changed during
	// closure verification.
	for cleanGM := range verifiedManifests {
		raw, ok := readRegularFileBytes(cleanGM)
		if !ok || !recordDigest(cleanGM, sha256.Sum256(raw)) {
			return nil, nil, false
		}
	}
	for cleanAbsent := range verifiedAbsentManifests {
		if inspectOptionalManifest(cleanAbsent).kind != metaFileAbsent {
			return nil, nil, false
		}
	}
	for cleanAbsent := range verifiedAbsentGoMods {
		if inspectGoModManifest(cleanAbsent).kind != metaFileAbsent {
			return nil, nil, false
		}
	}
	if inspectVendorDir(preGraph.vendorDirPath) != preGraph.vendorDirState {
		return nil, nil, false
	}
	if curRelPatternDirs, ok := computeRelPatternDirsDigest(targetDir, scopes.routePatterns, scopes.schemaPatterns); !ok || curRelPatternDirs != preGraph.relPatternDirsDigest {
		return nil, nil, false
	}

	for clean, sum := range parsedRawHashes {
		if externalParsedFiles[clean] || isUnder(clean, cleanGoroot, evalGoroot) || isUnder(clean, cleanGomodcache, evalGomodcache) {
			continue
		}
		if !recordDigest(clean, sum) {
			return nil, nil, false
		}
	}

	out := make([]facts.ParsedFileDigest, 0, len(recorded))
	for p, h := range recorded {
		out = append(out, facts.ParsedFileDigest{Path: p, Sha256: h})
	}
	sort.Slice(out, func(i, j int) bool {
		if out[i].Path != out[j].Path {
			return out[i].Path < out[j].Path
		}
		return out[i].Sha256 < out[j].Sha256
	})
	return out, candidateDirs, true
}

// verifyRemoteImportCandidates checks, on disk, every module-cache module that competes for a
// loaded import path: a module whose path prefixes the import but which is not the module the
// package was loaded from.
//
// `cmd/go` reads module-cache directories through its module index, which it keeps in GOCACHE
// on the assumption that the module cache never changes. A `.go` file written into a competing
// module's directory after the index was built is invisible to that load, yet a load with a fresh
// GOCACHE reports `ambiguous import`. The external dependency digest already records these
// directories, so a later edit changes the key; this check refuses to publish when the conflict
// was already on disk. Only the version `cmd/go` selected is checked (older versions of a parent
// module routinely still contain a since-split subpackage), at the module-cache directory it
// reads that version (or its remote replacement) from; a directory that was never extracted was
// never consulted. Repositories without overlapping module paths pay no extra `go` call.
func verifyRemoteImportCandidates(targetDir, gomodcache string, env []string, allResults []*load.Result, preGraph preLoadModuleGraph) bool {
	if preGraph.vendorMode || len(preGraph.remoteModules) == 0 {
		return true
	}
	modulePathOf := make(map[string]string)
	resolved := map[string]bool{"unsafe": true}
	visited := make(map[*packages.Package]bool)
	var visit func(*packages.Package)
	visit = func(pkg *packages.Package) {
		if pkg == nil || visited[pkg] {
			return
		}
		visited[pkg] = true
		if pkg.PkgPath != "" {
			resolved[pkg.PkgPath] = true
			if pkg.Module != nil {
				modulePathOf[pkg.PkgPath] = pkg.Module.Path
			}
		}
		for _, imp := range pkg.Imports {
			visit(imp)
		}
	}
	for _, res := range allResults {
		if res == nil {
			continue
		}
		for _, pkg := range res.Packages {
			visit(pkg)
		}
	}
	competing := make(map[string]map[string]bool)
	for pkgPath := range resolved {
		if pkgPath == "" || pkgPath == "command-line-arguments" || pkgPath == "C" {
			continue
		}
		rootsOnly := preGraph.resolvedFromRoots(modulePathOf[pkgPath])
		for _, rm := range preGraph.remoteModules {
			modPath := rm.declaredPath
			if modPath == "" || modPath == modulePathOf[pkgPath] {
				continue
			}
			if rootsOnly && !preGraph.isRoot(modPath) {
				continue
			}
			rel := ""
			if pkgPath != modPath {
				rest, ok := strings.CutPrefix(pkgPath, modPath+"/")
				if !ok {
					continue
				}
				rel = rest
			}
			if competing[modPath] == nil {
				competing[modPath] = make(map[string]bool)
			}
			competing[modPath][rel] = true
		}
	}
	if len(competing) == 0 {
		return true
	}
	paths := make([]string, 0, len(competing))
	for modPath := range competing {
		paths = append(paths, modPath)
	}
	sort.Strings(paths)
	selected, err := load.ListSelectedModules(targetDir, env, paths)
	if err != nil {
		return false
	}
	for _, modPath := range paths {
		sm, ok := selected[modPath]
		if !ok || sm.Version == "" {
			continue
		}
		effPath, effVer := sm.Path, sm.Version
		if sm.ReplacePath != "" {
			if sm.ReplaceVersion == "" {
				// A local directory replacement is a local candidate root.
				continue
			}
			effPath, effVer = sm.ReplacePath, sm.ReplaceVersion
		}
		if gomodcache == "" {
			return false
		}
		segs, ok := validRelSegments(escapeGoModCacheString(effPath) + "@" + escapeGoModCacheString(effVer))
		if !ok {
			return false
		}
		modDir := filepath.Join(append([]string{gomodcache}, segs...)...)
		for rel := range competing[modPath] {
			cur := filepath.Clean(modDir)
			exists := true
			for _, seg := range strings.Split(rel, "/") {
				if seg == "" {
					continue
				}
				if seg == "." || seg == ".." {
					return false
				}
				cur = filepath.Join(cur, seg)
				fi, err := os.Lstat(cur)
				if err != nil {
					if os.IsNotExist(err) {
						exists = false
						break
					}
					return false
				}
				if fi.Mode()&os.ModeSymlink != 0 || !fi.IsDir() {
					return false
				}
			}
			// A nested `go.mod` is deliberately no shield here: the module index leaves such a
			// directory out, but `cmd/go` falls back to reading the directory whenever it cannot
			// index the module (a symlink anywhere in it suffices), and then it is a candidate.
			// Genuine module zips never contain nested modules, so this only declines caching
			// for a hand-edited module cache.
			if !exists {
				continue
			}
			hasGo, ok := dirHasAnyGoEntry(cur)
			if !ok || hasGo {
				return false
			}
		}
	}
	return true
}

type shieldGoMod struct {
	path string
	sum  [32]byte
}

// collectImportCandidateDirs returns every competing local import candidate directory of the
// loaded packages, after proving each one holds no `.go` file, plus the digest of every nested
// `go.mod` that removed a would-be candidate from its module.
//
// The paths checked are the ones `cmd/go` resolved (each loaded package's own path, plus
// `unsafe`), not every spelling that appears in an import. A standard-library package's
// `golang.org/x/...` import is satisfied from GOROOT's own `vendor/` tree under a `vendor/...`
// path; `cmd/go` never resolves that spelling through modules, so no module competes for it.
//
// `cmd/go` resolves an import path by collecting every candidate directory: the GOROOT package
// for a standard-library path, then each module whose path prefixes the import (vendor mode: the
// main modules and `vendor/`). It reports `ambiguous import` when more than one candidate holds
// a `.go` file. That test ignores build constraints and the `_`/`.` name prefixes: any directory
// entry named `*.go` that is (or links to) a regular file counts. A missing candidate path is
// simply not a candidate, but a path component that exists and is not a directory fails the
// load (`not a directory`). In a local module tree (a main module or a local replacement) a
// directory below the module root that holds its own `go.mod` belongs to another module and is
// not a candidate.
//
// A clean load therefore proves that, while `go list` ran, every candidate outside the module
// each package was loaded from was missing or held no `.go` file, and that no candidate path
// was obstructed. Checking that again here, and having the host check the returned directories
// before it caches and on every cache read, means a competing package that was only missing
// while `go list` ran (and so hid an `ambiguous import`) cannot leave a clean graph behind.
//
// A candidate is identified by its module, never by where its path resolves: a symlinked path
// component declines instead of being compared with the loaded directory. The candidate roots
// are a superset of the modules `cmd/go` actually consults (a declared but unrequired
// replacement is included), so this can only decline more often, never less.
func collectImportCandidateDirs(
	allResults []*load.Result,
	preGraph preLoadModuleGraph,
) ([]string, []shieldGoMod, bool) {
	modulePathOf := make(map[string]string)
	resolved := map[string]bool{"unsafe": true}
	fromVendor := make(map[string]bool)
	loadedFromVendor := false
	loadedFromModuleDir := false
	visited := make(map[*packages.Package]bool)
	var visit func(*packages.Package)
	visit = func(pkg *packages.Package) {
		if pkg == nil || visited[pkg] {
			return
		}
		visited[pkg] = true
		if pkg.PkgPath != "" {
			resolved[pkg.PkgPath] = true
			if pkg.Module != nil {
				modulePathOf[pkg.PkgPath] = pkg.Module.Path
			}
			// `cmd/go` reports no module directory for a dependency it reads from `vendor/`, and
			// always reports one in module mode, including for a module that happens to live under
			// `vendor/`. A main-module package is evidence of neither.
			if pkg.Dir != "" && pkg.Module != nil && !pkg.Module.Main {
				if pkg.Module.Dir == "" && preGraph.vendorDirPath != "" && isPathUnderDir(filepath.Clean(pkg.Dir), preGraph.vendorDirPath) {
					fromVendor[pkg.PkgPath] = true
					loadedFromVendor = true
				} else if pkg.Module.Dir != "" {
					loadedFromModuleDir = true
				}
			}
		}
		for _, imp := range pkg.Imports {
			visit(imp)
		}
	}
	for _, res := range allResults {
		if res == nil {
			continue
		}
		for _, pkg := range res.Packages {
			visit(pkg)
		}
	}

	// The pre-load module graph (remote requirements, replacement manifests) was collected for the
	// predicted mode. A load that contradicts it was never fully covered.
	if (preGraph.vendorMode && loadedFromModuleDir) || (!preGraph.vendorMode && loadedFromVendor) {
		return nil, nil, false
	}

	type candidateRoot struct {
		modPath string
		dir     string
		// local is `cmd/go`'s `isLocal`: nested `go.mod` files split the tree into modules.
		local bool
		// replacement marks a local replacement, which competes with a package resolved from the
		// roots of a pruned graph only when it is a root itself.
		replacement bool
	}
	roots := make([]candidateRoot, 0, len(preGraph.mainModuleRoots)+len(preGraph.localReplaceRoots)+1)
	for _, mr := range preGraph.mainModuleRoots {
		roots = append(roots, candidateRoot{modPath: mr.modPath, dir: mr.dir, local: true})
	}
	// How dependencies were loaded proves the mode `cmd/go` ran in, whatever was predicted: only
	// vendor mode reads a dependency from `vendor/` (and never consults replacements), and only
	// module mode reads one from its own module directory (and never consults `vendor/`).
	// Unproven, both kinds of root are kept.
	if !loadedFromVendor {
		for _, rr := range preGraph.localReplaceRoots {
			roots = append(roots, candidateRoot{modPath: rr.modPath, dir: rr.dir, local: true, replacement: true})
		}
	}
	if !loadedFromModuleDir && preGraph.vendorDirPath != "" && preGraph.vendorDirState == vendorDirDir {
		roots = append(roots, candidateRoot{modPath: "", dir: preGraph.vendorDirPath, local: false})
	}

	// Standard-library packages compete with modules too, and `unsafe` is resolved for every load.
	paths := make([]string, 0, len(resolved))
	for pkgPath := range resolved {
		paths = append(paths, pkgPath)
	}
	sort.Strings(paths)
	candidates := make(map[string]bool)
	shields := make(map[string][32]byte)
	for _, pkgPath := range paths {
		if pkgPath == "" || pkgPath == "command-line-arguments" || pkgPath == "C" {
			continue
		}
		rootsOnly := preGraph.resolvedFromRoots(modulePathOf[pkgPath])
		for _, root := range roots {
			if rootsOnly && root.replacement && !preGraph.isRoot(root.modPath) {
				continue
			}
			rel := ""
			switch {
			case root.modPath == "":
				if fromVendor[pkgPath] {
					continue
				}
				rel = pkgPath
			case pkgPath == root.modPath:
			case strings.HasPrefix(pkgPath, root.modPath+"/"):
				rel = pkgPath[len(root.modPath)+1:]
			default:
				continue
			}
			// The module the package was loaded from is not its own competitor. `cmd/go`
			// selects one version per module path, so the path identifies it.
			if root.modPath != "" && root.modPath == modulePathOf[pkgPath] {
				continue
			}
			cand := filepath.Clean(filepath.Join(root.dir, filepath.FromSlash(rel)))
			if candidates[cand] {
				continue
			}
			shielded := false
			exists := true
			cur := root.dir
			for _, seg := range strings.Split(rel, "/") {
				if seg == "" {
					continue
				}
				if seg == "." || seg == ".." {
					return nil, nil, false
				}
				cur = filepath.Join(cur, seg)
				fi, err := os.Lstat(cur)
				if err != nil {
					if os.IsNotExist(err) {
						exists = false
						break
					}
					return nil, nil, false
				}
				// A component that is not a directory fails the load, and a symlinked one could
				// resolve anywhere; neither was there while `go list` ran.
				if fi.Mode()&os.ModeSymlink != 0 || !fi.IsDir() {
					return nil, nil, false
				}
				if !root.local {
					continue
				}
				gm := filepath.Join(cur, "go.mod")
				st := inspectGoModManifest(gm)
				switch st.kind {
				case metaFileInvalid:
					return nil, nil, false
				case metaFileRegular:
					shields[gm] = st.sum
					shielded = true
				}
				if shielded {
					break
				}
			}
			if shielded {
				continue
			}
			if exists {
				hasGo, ok := dirHasAnyGoEntry(cand)
				if !ok || hasGo {
					return nil, nil, false
				}
			}
			candidates[cand] = true
		}
	}

	dirs := make([]string, 0, len(candidates))
	for d := range candidates {
		dirs = append(dirs, d)
	}
	sort.Strings(dirs)
	shieldList := make([]shieldGoMod, 0, len(shields))
	for p, sum := range shields {
		shieldList = append(shieldList, shieldGoMod{path: p, sum: sum})
	}
	sort.Slice(shieldList, func(i, j int) bool { return shieldList[i].path < shieldList[j].path })
	return dirs, shieldList, true
}

// dirHasAnyGoEntry reports whether `dir` holds a directory entry named `*.go` that is not a
// directory, matching `cmd/go`'s `IsGoDir` (no build constraints, no `_`/`.` filter). A missing
// `dir` holds none; one that is not a directory fails, as it fails `cmd/go`. Entries that are
// neither directories nor regular files (dangling links, FIFOs) count as present, which can only
// decline caching.
func dirHasAnyGoEntry(dir string) (bool, bool) {
	fi, err := os.Stat(dir)
	if err != nil {
		if os.IsNotExist(err) {
			return false, true
		}
		return false, false
	}
	if !fi.IsDir() {
		return false, false
	}
	entries, err := os.ReadDir(dir)
	if err != nil {
		return false, false
	}
	for _, entry := range entries {
		if !strings.HasSuffix(entry.Name(), ".go") {
			continue
		}
		if entry.IsDir() {
			continue
		}
		if entry.Type()&os.ModeSymlink != 0 {
			if fi, err := os.Stat(filepath.Join(dir, entry.Name())); err == nil && fi.IsDir() {
				continue
			}
		}
		return true, true
	}
	return false, true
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

// loadedRootDirsOf returns the distinct local (non-GOROOT, non-GOMODCACHE) source directories
// of ONLY the root packages directly matched by a single `load.Result` (`res.Packages`), never
// recursing into transitive `pkg.Imports`. Preserving per-scope root membership lets the host
// distinguish a transitively imported package from a pattern-selected route/schema root.
func loadedRootDirsOf(goroot, gomodcache string, res *load.Result) []string {
	if res == nil {
		return nil
	}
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
	for _, pkg := range res.Packages {
		if pkg == nil || pkg.Dir == "" {
			continue
		}
		clean := filepath.Clean(pkg.Dir)
		if isUnder(clean, cleanGoroot, evalGoroot) {
			continue
		}
		if isRemoteCachedModule(pkg) && isUnder(clean, cleanGomodcache, evalGomodcache) {
			continue
		}
		seen[clean] = true
	}
	out := make([]string, 0, len(seen))
	for d := range seen {
		out = append(out, d)
	}
	sort.Strings(out)
	return out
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

	recordDir := func(pkg *packages.Package, dir string) bool {
		if dir == "" {
			return false
		}
		clean := filepath.Clean(dir)
		if rel, ok := relUnder(clean, cleanGoroot, evalGoroot); ok {
			if rel != "" && rel != "." {
				seenGoroot[rel] = true
			}
			return false
		}
		if remoteMod := remoteCachedModuleOf(pkg); remoteMod != nil {
			if rel, ok := relUnder(clean, cleanGomodcache, evalGomodcache); ok {
				if rel != "" && rel != "." {
					seenModcache[rel] = true
				}
				return true
			}
		}
		return false
	}

	var visit func(*packages.Package)
	visit = func(pkg *packages.Package) {
		if pkg == nil || visited[pkg] {
			return
		}
		visited[pkg] = true
		usedModcache := recordDir(pkg, pkg.Dir)
		for _, f := range pkg.GoFiles {
			if recordDir(pkg, filepath.Dir(f)) {
				usedModcache = true
			}
		}
		for _, f := range pkg.OtherFiles {
			if recordDir(pkg, filepath.Dir(f)) {
				usedModcache = true
			}
		}
		if remoteMod := remoteCachedModuleOf(pkg); remoteMod != nil {
			if recordDir(pkg, remoteMod.Dir) {
				usedModcache = true
			}
			// Only record GOMODCACHE download metadata when this package actually resolved
			// under GOMODCACHE; vendored packages populate pkg.Module while loading from
			// `<module>/vendor/` and must not consult GOMODCACHE.
			if usedModcache && remoteMod.Path != "" && remoteMod.Version != "" {
				metaBase := "cache/download/" + escapeGoModCacheString(remoteMod.Path) + "/@v/" + escapeGoModCacheString(remoteMod.Version)
				seenMeta[metaBase] = true
			}
		}
		for _, imp := range pkg.Imports {
			visit(imp)
		}
	}
	hasAnyPkg := false
	for _, res := range results {
		if res == nil {
			continue
		}
		for _, pkg := range res.Packages {
			if pkg != nil {
				hasAnyPkg = true
			}
			visit(pkg)
		}
	}
	// `go/packages` under `NeedTypesSizes` independently loads `unsafe` from `GOROOT/src/unsafe`
	// to determine compiler type sizes even when no user package imports `unsafe`.
	if hasAnyPkg && cleanGoroot != "" {
		if info, err := os.Stat(filepath.Join(cleanGoroot, "src", "unsafe")); err == nil && info.IsDir() {
			seenGoroot["src/unsafe"] = true
		}
	}

	sortedKeys := func(m map[string]bool) []string {
		out := make([]string, 0, len(m))
		for k := range m {
			out = append(out, k)
		}
		sort.Strings(out)
		return out
	}

	return sortedKeys(seenGoroot), sortedKeys(seenModcache), sortedKeys(seenMeta)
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

// packageInputsAcceptable reports whether every build input of a package directory, whether
// build constraints select it or not and test files included, passes the checks `cmd/go`'s module
// index applies to each file before it evaluates any build constraint: a safe file name
// (`load.SafeArg`: the first byte is an ASCII letter or digit, `.`, `_`, `/`, or non-ASCII), a
// header that reads and parses (package clause, imports, valid import paths), and well-formed
// build constraints (one `//go:build` line at most). No test file may import "C" either. Go's
// index, or a scan it cached, can describe the package without such a file while a fresh load
// rejects it, so the bytes on disk decide.
//
// Each `.go` file is imported on its own with `UseAllFiles`, which runs exactly those per-file
// checks while no file can conflict with another, so a valid generator under `//go:build ignore`
// with its own `package main` stays acceptable. Names starting with `.` or `_` are never read by
// `cmd/go`.
func packageInputsAcceptable(base build.Context, dir string, files map[string][]byte, bpkg *build.Package) bool {
	for name, data := range files {
		if strings.HasPrefix(name, ".") || strings.HasPrefix(name, "_") {
			continue
		}
		c := name[0]
		if !('0' <= c && c <= '9' || 'A' <= c && c <= 'Z' || 'a' <= c && c <= 'z' || c >= utf8.RuneSelf) {
			return false
		}
		if strings.HasSuffix(name, ".go") && !goFileAcceptableAlone(base, dir, name, data) {
			return false
		}
	}
	for _, imp := range append(append([]string(nil), bpkg.TestImports...), bpkg.XTestImports...) {
		if imp == "C" {
			return false
		}
	}
	return true
}

// goFileAcceptableAlone imports one `.go` file as the only file of `dir`, with build constraints
// ignored, and reports whether `go/build` accepts its header and constraints.
func goFileAcceptableAlone(base build.Context, dir, name string, data []byte) bool {
	ctx := base
	ctx.UseAllFiles = true
	ctx.IsDir = func(p string) bool { return filepath.Clean(p) == dir }
	ctx.HasSubdir = func(root, d string) (string, bool) { return "", false }
	ctx.ReadDir = func(p string) ([]fs.FileInfo, error) {
		if filepath.Clean(p) != dir {
			return nil, os.ErrNotExist
		}
		return []fs.FileInfo{memGoFileInfo{name: name, size: int64(len(data))}}, nil
	}
	ctx.OpenFile = func(p string) (io.ReadCloser, error) {
		if filepath.Clean(filepath.Dir(p)) != dir || filepath.Base(p) != name {
			return nil, os.ErrNotExist
		}
		return io.NopCloser(bytes.NewReader(data)), nil
	}
	_, err := ctx.ImportDir(dir, 0)
	var noGo *build.NoGoError
	return err == nil || errors.As(err, &noGo)
}

// moduleCachePackageWithinItsModule reports whether no `go.mod` sits between a module-cache
// package's directory and its module root. A `go.mod` written there afterwards makes the directory
// a separate module that a fresh load cannot find (`no required module provides package`), while a
// stale module index still serves it from the parent module.
func moduleCachePackageWithinItsModule(pkg *packages.Package) bool {
	if pkg.Module == nil || pkg.Module.Main || pkg.Module.Dir == "" || pkg.Dir == "" {
		return true
	}
	modDir := filepath.Clean(pkg.Module.Dir)
	rel, err := filepath.Rel(modDir, filepath.Clean(pkg.Dir))
	if err != nil || rel == ".." || strings.HasPrefix(rel, ".."+string(os.PathSeparator)) {
		return false
	}
	if rel == "." {
		return true
	}
	cur := modDir
	for _, seg := range strings.Split(rel, string(os.PathSeparator)) {
		cur = filepath.Join(cur, seg)
		if _, err := os.Lstat(filepath.Join(cur, "go.mod")); err == nil || !os.IsNotExist(err) {
			return false
		}
	}
	return true
}

type memGoFileInfo struct {
	name string
	size int64
}

func (m memGoFileInfo) Name() string       { return m.name }
func (m memGoFileInfo) Size() int64        { return m.size }
func (m memGoFileInfo) Mode() fs.FileMode  { return 0o444 }
func (m memGoFileInfo) ModTime() time.Time { return time.Time{} }
func (m memGoFileInfo) IsDir() bool        { return false }
func (m memGoFileInfo) Sys() any           { return nil }

func verifyExternalPackagesWithGoBuild(
	goroot string,
	gomodcache string,
	dirFiles map[string]map[string][]byte,
	integrity *extDepsLoadIntegrity,
	isUnderExternalRoot func(string) bool,
	isModifiedAfterPreLoad func(os.FileInfo) bool,
) bool {
	if integrity == nil || len(integrity.results) == 0 {
		return true
	}
	baseCtx := integrity.buildCtx
	if goroot != "" {
		baseCtx.GOROOT = goroot
	}
	baseCtx.UseAllFiles = false

	visited := map[*packages.Package]bool{}
	var visit func(*packages.Package) bool
	visit = func(pkg *packages.Package) bool {
		if pkg == nil || visited[pkg] {
			return true
		}
		visited[pkg] = true
		if pkg.Dir != "" && isUnderExternalRoot(pkg.Dir) {
			cleanDir := filepath.Clean(pkg.Dir)
			files := dirFiles[cleanDir]
			if files == nil {
				if eDir, err := filepath.EvalSymlinks(cleanDir); err == nil && eDir != "" {
					files = dirFiles[filepath.Clean(eDir)]
				}
			}
			if files == nil {
				return false
			}
			ctx := baseCtx
			ctx.IsDir = func(p string) bool {
				return filepath.Clean(p) == cleanDir
			}
			ctx.HasSubdir = func(root, dir string) (string, bool) {
				return "", false
			}
			ctx.ReadDir = func(p string) ([]fs.FileInfo, error) {
				if filepath.Clean(p) != cleanDir {
					return nil, os.ErrNotExist
				}
				names := make([]string, 0, len(files))
				for name := range files {
					names = append(names, name)
				}
				sort.Strings(names)
				out := make([]fs.FileInfo, 0, len(names))
				for _, name := range names {
					out = append(out, memGoFileInfo{name: name, size: int64(len(files[name]))})
				}
				return out, nil
			}
			ctx.OpenFile = func(p string) (io.ReadCloser, error) {
				if filepath.Clean(filepath.Dir(p)) != cleanDir {
					return nil, os.ErrNotExist
				}
				data, ok := files[filepath.Base(p)]
				if !ok {
					return nil, os.ErrNotExist
				}
				return io.NopCloser(bytes.NewReader(data)), nil
			}

			bpkg, err := ctx.ImportDir(cleanDir, 0)
			if err != nil || hasCaseInsensitiveFilenameCollision(bpkg) {
				return false
			}
			if bpkg.Name != pkg.Name {
				return false
			}
			// Embedding declines caching. A module-cache package's embed patterns can come from a
			// stale module index, so the bytes on disk decide.
			if len(bpkg.EmbedPatterns) > 0 || !packageInputsAcceptable(baseCtx, cleanDir, files, bpkg) {
				return false
			}
			if !moduleCachePackageWithinItsModule(pkg) {
				return false
			}
			gotActive := make([]string, 0, len(bpkg.GoFiles)+len(bpkg.CgoFiles))
			gotActive = append(gotActive, bpkg.GoFiles...)
			gotActive = append(gotActive, bpkg.CgoFiles...)
			sort.Strings(gotActive)

			wantActive := make([]string, 0, len(pkg.GoFiles))
			for _, f := range pkg.GoFiles {
				wantActive = append(wantActive, filepath.Base(f))
			}
			sort.Strings(wantActive)
			if !sameStrings(gotActive, wantActive) {
				return false
			}

			gotIgnored := append([]string(nil), bpkg.IgnoredGoFiles...)
			sort.Strings(gotIgnored)
			wantIgnored := make([]string, 0, len(pkg.IgnoredFiles))
			for _, f := range pkg.IgnoredFiles {
				base := filepath.Base(f)
				if strings.HasSuffix(base, ".go") {
					wantIgnored = append(wantIgnored, base)
				}
			}
			sort.Strings(wantIgnored)
			if !sameStrings(gotIgnored, wantIgnored) {
				return false
			}
			gotOther := collectGoBuildOtherFiles(bpkg)
			wantOther := make([]string, 0, len(pkg.OtherFiles))
			for _, f := range pkg.OtherFiles {
				base := filepath.Base(f)
				if isGoPackageBuildInputFile(base) && !strings.HasSuffix(base, ".go") {
					wantOther = append(wantOther, base)
				}
			}
			sort.Strings(wantOther)
			if !sameStrings(gotOther, wantOther) {
				return false
			}
			gotIgnoredOther := append([]string(nil), bpkg.IgnoredOtherFiles...)
			sort.Strings(gotIgnoredOther)
			wantIgnoredOther := make([]string, 0, len(pkg.IgnoredFiles))
			for _, f := range pkg.IgnoredFiles {
				base := filepath.Base(f)
				if isGoPackageBuildInputFile(base) && !strings.HasSuffix(base, ".go") {
					wantIgnoredOther = append(wantIgnoredOther, base)
				}
			}
			sort.Strings(wantIgnoredOther)
			if !sameStrings(gotIgnoredOther, wantIgnoredOther) {
				return false
			}
		}
		for _, imp := range pkg.Imports {
			if !visit(imp) {
				return false
			}
		}
		return true
	}

	for _, res := range integrity.results {
		if res == nil {
			continue
		}
		for _, pkg := range res.Packages {
			if !visit(pkg) {
				return false
			}
		}
	}
	return true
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
	h.Write([]byte("gnr8-go-ext-deps-v6\x00"))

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
	dirFiles := make(map[string]map[string][]byte)

	hashDirs := func(tag, root string, relDirs []string, checkUnpackedGoMod bool) bool {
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
			cDir := filepath.Clean(dir)
			eDir, eDirErr := filepath.EvalSymlinks(cDir)
			var knownInDir map[string]bool
			if integrity != nil && len(integrity.knownListedByDir) > 0 {
				knownInDir = integrity.knownListedByDir[cDir]
				if knownInDir == nil && eDirErr == nil && eDir != "" {
					knownInDir = integrity.knownListedByDir[filepath.Clean(eDir)]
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
			captured := make(map[string][]byte, len(names))
			h.Write([]byte("dir\x00"))
			h.Write([]byte(rel))
			h.Write([]byte{0})
			for _, name := range names {
				full := filepath.Join(dir, name)
				b, ok := readRegularFileBytes(full)
				if !ok {
					return false
				}
				captured[name] = b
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
				if checkUnpackedGoMod && name == "go.mod" && integrity != nil && len(integrity.preLoadUnpackedMod) > 0 {
					if pre, ok := integrity.preLoadUnpackedMod[rel+"/go.mod"]; ok {
						if pre.kind != metaFileRegular || pre.sum != sum {
							return false
						}
					}
				}
				h.Write([]byte(name))
				h.Write([]byte{0})
				h.Write([]byte(hex.EncodeToString(sum[:])))
				h.Write([]byte{'\n'})
			}
			dirFiles[cDir] = captured
			if eDirErr == nil && eDir != "" {
				dirFiles[filepath.Clean(eDir)] = captured
			}
		}
		return true
	}

	if !hashDirs("goroot-dirs\x00", goroot, gorootRelDirs, false) {
		return ""
	}
	if !hashDirs("gomodcache-dirs\x00", gomodcache, gomodcacheRelDirs, true) {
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
		if gomodcache != "" {
			for unpackedRel, pre := range integrity.preLoadUnpackedMod {
				if pre.kind != metaFileRegular {
					continue
				}
				segs, ok := validRelSegments(unpackedRel)
				if !ok {
					return ""
				}
				unpackedAbs := filepath.Join(append([]string{gomodcache}, segs...)...)
				cur := inspectMetaFile(unpackedAbs, integrity.preLoadTime)
				if cur != pre {
					return ""
				}
			}
		}
		if !verifyExternalPackagesWithGoBuild(goroot, gomodcache, dirFiles, integrity, isUnderExternalRoot, isModifiedAfterPreLoad) {
			return ""
		}
	}

	h.Write([]byte("gomodcache-meta\x00"))
	if len(gomodcacheMetaRelPaths) > 0 {
		if gomodcache == "" {
			return ""
		}
		preTime := time.Time{}
		if integrity != nil {
			preTime = integrity.preLoadTime
		}
		for _, base := range gomodcacheMetaRelPaths {
			segs, ok := validRelSegments(base)
			if !ok {
				return ""
			}
			fullBase := filepath.Join(append([]string{gomodcache}, segs...)...)
			if vinfo, err := os.Stat(filepath.Dir(fullBase)); err == nil {
				if !vinfo.IsDir() || isModifiedAfterPreLoad(vinfo) {
					return ""
				}
			} else if !os.IsNotExist(err) {
				return ""
			}
			if _, err := os.Lstat(fullBase + ".partial"); err == nil || !os.IsNotExist(err) {
				return ""
			}
			modState := inspectMetaFile(fullBase+".mod", preTime)
			if modState.kind == metaFileInvalid {
				return ""
			}
			zipState := inspectMetaFile(fullBase+".ziphash", preTime)
			if zipState.kind == metaFileInvalid {
				return ""
			}
			if integrity != nil {
				if pre, ok := integrity.preLoadModMeta[base]; ok {
					if pre.hasPartial || pre.modState != modState || pre.zipState != zipState {
						return ""
					}
				}
			}
			h.Write([]byte("meta\x00"))
			h.Write([]byte(base))
			h.Write([]byte("\x00mod:"))
			if modState.kind == metaFileRegular {
				h.Write([]byte(hex.EncodeToString(modState.sum[:])))
			} else {
				h.Write([]byte("absent"))
			}
			h.Write([]byte("\x00ziphash:"))
			if zipState.kind == metaFileRegular {
				h.Write([]byte(hex.EncodeToString(zipState.sum[:])))
			} else {
				h.Write([]byte("absent"))
			}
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
	hasAnyPkg := false
	for _, res := range results {
		if res == nil {
			continue
		}
		for _, pkg := range res.Packages {
			if pkg != nil {
				hasAnyPkg = true
			}
			visit(pkg)
		}
	}
	// `go/packages` under `NeedTypesSizes` implicitly queries `unsafe` via `go list` even for
	// zero-import packages; include it so local/remote `replace unsafe => ...` and shadowing
	// checks always track it.
	if hasAnyPkg {
		seen["unsafe"] = true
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

// loadedHasEmbedOf reports whether any package in the loaded transitive closure (main module,
// local replacement, vendored package, GOMODCACHE dependency, or GOROOT package) declares
// go:embed patterns or resolves embedded files. Embedded non-Go assets and glob matches live
// outside the narrowed Go build-input surface, so the host declines caching whenever any loaded
// package uses go:embed.
func loadedHasEmbedOf(results ...*load.Result) bool {
	visited := map[*packages.Package]bool{}
	found := false
	var visit func(*packages.Package)
	visit = func(pkg *packages.Package) {
		if found || pkg == nil || visited[pkg] {
			return
		}
		visited[pkg] = true
		if len(pkg.EmbedPatterns) > 0 || len(pkg.EmbedFiles) > 0 {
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
