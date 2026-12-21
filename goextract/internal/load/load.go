// Package load wraps golang.org/x/tools/go/packages in full-type mode
// (LoadAllSyntax) so the caller gets ASTs, complete type info, and positions in a
// single pass (GO-01, RESEARCH Pattern 1).
//
// NeedDeps is the load-bearing mode bit: it makes imported packages (uuid, time,
// gin) fully typed rather than placeholder stubs, which is required to resolve
// uuid.UUID / time.Time identities (RESEARCH §1).
package load

import (
	"bytes"
	"crypto/sha256"
	"encoding/json"
	"errors"
	"go/ast"
	"go/build"
	"go/parser"
	"go/token"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"sync"

	"golang.org/x/tools/go/packages"
)

// loadMode is the LoadAllSyntax bitset plus NeedModule.
// NeedName|NeedFiles|NeedImports|NeedDeps|NeedTypes|NeedTypesSizes|NeedSyntax|NeedTypesInfo
// is LoadAllSyntax; NeedModule additionally populates pkg.Module so the caller can
// identify the main module (used to scope extraction to the target's own packages).
const loadMode = packages.NeedName |
	packages.NeedFiles |
	packages.NeedCompiledGoFiles |
	packages.NeedImports |
	packages.NeedDeps |
	packages.NeedTypes |
	packages.NeedTypesSizes |
	packages.NeedSyntax |
	packages.NeedTypesInfo |
	packages.NeedModule |
	packages.NeedEmbedFiles |
	packages.NeedEmbedPatterns

// LoadError is a structured per-package error the caller turns into a diagnostic
// (GO-06): packages.Load reports per-package errors instead of failing hard, so
// they must not be silently dropped (Pitfall 2).
type LoadError struct {
	// Pkg is the package path the error belongs to (may be empty).
	Pkg string
	// Pos is the source position "file:line:col" if go/packages provided one.
	Pos string
	// Msg is the underlying error text.
	Msg string
	// Kind names the loader stage that produced the error, taken from
	// packages.Error.Kind. Which stage failed decides what the reader has to fix,
	// and the loader already states it — dropping it left every failure reading as
	// one undifferentiated "load error".
	Kind string
}

// ErrorKind names the loader stage behind a packages.Error.
//
// The four values mirror packages.ErrorKind exactly, so the caller renders the
// loader's own classification rather than a gnr8 invention:
//
//   - "list"    the go command could not describe the package (module, build, or
//     toolchain resolution failed) — the environment, not the code;
//   - "parse"   a source file did not parse;
//   - "type"    type-checking rejected the package;
//   - "unknown" the loader did not classify it.
func ErrorKind(kind packages.ErrorKind) string {
	switch kind {
	case packages.ListError:
		return "list"
	case packages.ParseError:
		return "parse"
	case packages.TypeError:
		return "type"
	case packages.UnknownError:
		return "unknown"
	default:
		return "unknown"
	}
}

// Result bundles the loaded packages, the shared FileSet for span resolution, and
// any per-package errors collected during loading.
type Result struct {
	Packages            []*packages.Package
	Fset                *token.FileSet
	Errors              []LoadError
	ParsedFileHashes    map[string][32]byte
	ParsedRawFileHashes map[string][32]byte
	ParsedFileHashError bool
}

// Load type-checks the module rooted at targetDir in full-type mode and returns
// the packages, a shared FileSet, and any per-package errors.
//
// When patterns is empty, it loads "./..." for the historical whole-module
// behavior. Callers may pass package patterns such as "./internal/foo/ports" to
// scope extraction in large modules that contain non-contract examples, tools,
// generated files, or fixtures.
//
// A non-nil error is returned only for hard loader failures (e.g. the directory
// is not a module); per-package type/parse errors are returned in Result.Errors
// for the caller to diagnose without aborting (GO-06).
func Load(targetDir string, patterns ...string) (*Result, error) {
	return loadInternal(targetDir, nil, loadMode, false, patterns...)
}

// LoadWithHashes behaves like Load, and additionally records the SHA-256 digest of the exact raw
// source bytes passed to go/parser for every parsed Go file so callers can verify that external
// and local dependencies did not change between parsing and post-load verification.
func LoadWithHashes(targetDir string, patterns ...string) (*Result, error) {
	return loadInternal(targetDir, nil, loadMode, true, patterns...)
}

// LoadWithEnv loads packages using an explicit environment slice (single source of truth matching
// the host-resolved toolchain settings) and optionally records parsed-file SHA-256 digests.
func LoadWithEnv(targetDir string, env []string, recordHashes bool, patterns ...string) (*Result, error) {
	return loadInternal(targetDir, env, loadMode, recordHashes, patterns...)
}

// QueryBuildContext asks `cmd/go` directly for its active `build.Context` settings (GOOS, GOARCH,
// CgoEnabled, Compiler, InstallSuffix, BuildTags, ToolTags, ReleaseTags) under `env` so in-memory
// `go/build.ImportDir` verification matches cross-compilation (`GOARCH=arm`, `GOAMD64=v3`,
// `GOEXPERIMENT=...`) and `GOFLAGS` (`-tags`, `-race`, `-compiler`, ...) identically to `cmd/go`.
func QueryBuildContext(targetDir string, env []string) (build.Context, error) {
	ctx, _, err := QueryBuildContextText(targetDir, env)
	return ctx, err
}

// QueryBuildContextText behaves like QueryBuildContext and also returns the exact `go list` output
// it parsed, which the host keys Go source caching on with the same template, so a publication
// can require that extraction ran under the very build context its cache key names.
func QueryBuildContextText(targetDir string, env []string) (build.Context, string, error) {
	const format = "{{printf \"GOOS %q\\n\" context.GOOS}}" +
		"{{printf \"GOARCH %q\\n\" context.GOARCH}}" +
		"{{printf \"CGO %t\\n\" context.CgoEnabled}}" +
		"{{printf \"COMPILER %q\\n\" context.Compiler}}" +
		"{{printf \"SUFFIX %q\\n\" context.InstallSuffix}}" +
		"{{range context.BuildTags}}{{printf \"BTAG %q\\n\" .}}{{end}}" +
		"{{range context.ToolTags}}{{printf \"TTAG %q\\n\" .}}{{end}}" +
		"{{range context.ReleaseTags}}{{printf \"RTAG %q\\n\" .}}{{end}}"
	cmd := exec.Command("go", "list", "-e", "-f", format, "unsafe")
	cmd.Dir = targetDir
	if len(env) > 0 {
		cmd.Env = env
	}
	out, err := cmd.Output()
	if err != nil {
		return build.Context{}, "", err
	}
	ctx := build.Default
	ctx.BuildTags = nil
	ctx.ToolTags = nil
	ctx.ReleaseTags = nil
	ctx.UseAllFiles = false
	var sawGOOS, sawGOARCH, sawCGO, sawCompiler bool
	for _, rawLine := range strings.Split(string(out), "\n") {
		line := strings.TrimRight(rawLine, "\r")
		if line == "" {
			continue
		}
		key, val, ok := strings.Cut(line, " ")
		if !ok {
			return build.Context{}, "", errors.New("malformed go list context line")
		}
		switch key {
		case "GOOS":
			s, uerr := strconv.Unquote(val)
			if uerr != nil || s == "" {
				return build.Context{}, "", errors.New("invalid GOOS in go list context")
			}
			ctx.GOOS = s
			sawGOOS = true
		case "GOARCH":
			s, uerr := strconv.Unquote(val)
			if uerr != nil || s == "" {
				return build.Context{}, "", errors.New("invalid GOARCH in go list context")
			}
			ctx.GOARCH = s
			sawGOARCH = true
		case "CGO":
			b, perr := strconv.ParseBool(val)
			if perr != nil {
				return build.Context{}, "", perr
			}
			ctx.CgoEnabled = b
			sawCGO = true
		case "COMPILER":
			s, uerr := strconv.Unquote(val)
			if uerr != nil || s == "" {
				return build.Context{}, "", errors.New("invalid COMPILER in go list context")
			}
			ctx.Compiler = s
			sawCompiler = true
		case "SUFFIX":
			s, uerr := strconv.Unquote(val)
			if uerr != nil {
				return build.Context{}, "", uerr
			}
			ctx.InstallSuffix = s
		case "BTAG":
			s, uerr := strconv.Unquote(val)
			if uerr != nil {
				return build.Context{}, "", uerr
			}
			ctx.BuildTags = append(ctx.BuildTags, s)
		case "TTAG":
			s, uerr := strconv.Unquote(val)
			if uerr != nil {
				return build.Context{}, "", uerr
			}
			ctx.ToolTags = append(ctx.ToolTags, s)
		case "RTAG":
			s, uerr := strconv.Unquote(val)
			if uerr != nil {
				return build.Context{}, "", uerr
			}
			ctx.ReleaseTags = append(ctx.ReleaseTags, s)
		}
	}
	if !sawGOOS || !sawGOARCH || !sawCGO || !sawCompiler {
		return build.Context{}, "", errors.New("incomplete go list build context")
	}
	return ctx, string(out), nil
}

type goListModuleJSON struct {
	Path      string            `json:"Path"`
	Version   string            `json:"Version"`
	Main      bool              `json:"Main"`
	Dir       string            `json:"Dir"`
	GoMod     string            `json:"GoMod"`
	GoVersion string            `json:"GoVersion"`
	Replace   *goListModuleJSON `json:"Replace"`
}

func (m *goListModuleJSON) toPackagesModule() *packages.Module {
	if m == nil {
		return nil
	}
	return &packages.Module{
		Path:      m.Path,
		Version:   m.Version,
		Main:      m.Main,
		Dir:       m.Dir,
		GoMod:     m.GoMod,
		GoVersion: m.GoVersion,
		Replace:   m.Replace.toPackagesModule(),
	}
}

type goListErrorJSON struct {
	Pos string `json:"Pos"`
	Err string `json:"Err"`
}

type goListPackageJSON struct {
	ImportPath        string            `json:"ImportPath"`
	DepOnly           bool              `json:"DepOnly"`
	Name              string            `json:"Name"`
	Dir               string            `json:"Dir"`
	GoFiles           []string          `json:"GoFiles"`
	CgoFiles          []string          `json:"CgoFiles"`
	TestGoFiles       []string          `json:"TestGoFiles"`
	XTestGoFiles      []string          `json:"XTestGoFiles"`
	OtherFiles        []string          `json:"OtherFiles"`
	CFiles            []string          `json:"CFiles"`
	CXXFiles          []string          `json:"CXXFiles"`
	MFiles            []string          `json:"MFiles"`
	HFiles            []string          `json:"HFiles"`
	FFiles            []string          `json:"FFiles"`
	SFiles            []string          `json:"SFiles"`
	SwigFiles         []string          `json:"SwigFiles"`
	SwigCXXFiles      []string          `json:"SwigCXXFiles"`
	SysoFiles         []string          `json:"SysoFiles"`
	IgnoredGoFiles    []string          `json:"IgnoredGoFiles"`
	IgnoredOtherFiles []string          `json:"IgnoredOtherFiles"`
	EmbedPatterns     []string          `json:"EmbedPatterns"`
	EmbedFiles        []string          `json:"EmbedFiles"`
	Module            *goListModuleJSON `json:"Module"`
	Error             *goListErrorJSON  `json:"Error"`
}

// LoadImplicitMainDeps queries `go list -e -deps=true -test=false -json` directly for `package main`
// targets using the exact same effective environment, capturing every linker-implicit dependency
// that `cmd/go` itself loads (such as `runtime`, `math` on soft-float ARM, `runtime/cgo` under
// external linking, or instrumentation runtimes) without hardcoding package lists.
func LoadImplicitMainDeps(targetDir string, env []string, mainPatterns []string) (*Result, error) {
	if len(mainPatterns) == 0 {
		return &Result{}, nil
	}
	args := []string{
		"list",
		"-e",
		"-deps=true",
		"-test=false",
		"-json=ImportPath,Name,Dir,GoFiles,CgoFiles,OtherFiles,CFiles,CXXFiles,MFiles,HFiles,FFiles,SFiles,SwigFiles,SwigCXXFiles,SysoFiles,IgnoredGoFiles,IgnoredOtherFiles,EmbedPatterns,EmbedFiles,Module,Error",
		"--",
	}
	args = append(args, mainPatterns...)
	cmd := exec.Command("go", args...)
	cmd.Dir = targetDir
	if len(env) > 0 {
		cmd.Env = env
	}
	out, err := cmd.Output()
	if err != nil {
		return nil, err
	}
	joinFiles := func(dir string, lists ...[]string) []string {
		var res []string
		for _, list := range lists {
			for _, f := range list {
				if f == "" {
					continue
				}
				if filepath.IsAbs(f) || dir == "" {
					res = append(res, filepath.Clean(f))
				} else {
					res = append(res, filepath.Join(dir, f))
				}
			}
		}
		return res
	}
	var pkgs []*packages.Package
	var loadErrs []LoadError
	dec := json.NewDecoder(bytes.NewReader(out))
	for {
		var raw goListPackageJSON
		if err := dec.Decode(&raw); err != nil {
			if errors.Is(err, io.EOF) {
				break
			}
			return nil, err
		}
		if raw.Error != nil {
			loadErrs = append(loadErrs, LoadError{
				Pkg:  raw.ImportPath,
				Pos:  raw.Error.Pos,
				Msg:  raw.Error.Err,
				Kind: "list",
			})
		}
		goFiles := joinFiles(raw.Dir, raw.GoFiles, raw.CgoFiles)
		otherFiles := joinFiles(
			raw.Dir,
			raw.OtherFiles,
			raw.CFiles,
			raw.CXXFiles,
			raw.MFiles,
			raw.HFiles,
			raw.FFiles,
			raw.SFiles,
			raw.SwigFiles,
			raw.SwigCXXFiles,
			raw.SysoFiles,
		)
		ignoredFiles := joinFiles(raw.Dir, raw.IgnoredGoFiles, raw.IgnoredOtherFiles)
		embedFiles := joinFiles(raw.Dir, raw.EmbedFiles)
		pkgs = append(pkgs, &packages.Package{
			ID:              raw.ImportPath,
			Name:            raw.Name,
			PkgPath:         raw.ImportPath,
			Dir:             raw.Dir,
			GoFiles:         goFiles,
			CompiledGoFiles: goFiles,
			OtherFiles:      otherFiles,
			IgnoredFiles:    ignoredFiles,
			EmbedPatterns:   raw.EmbedPatterns,
			EmbedFiles:      embedFiles,
			Module:          raw.Module.toPackagesModule(),
		})
	}
	return &Result{
		Packages: pkgs,
		Errors:   loadErrs,
	}, nil
}

// VerifiedPackage holds the post-load `cmd/go` metadata for a package returned by
// `VerifyPatternClosure`.
type VerifiedPackage struct {
	ImportPath        string
	Name              string
	Dir               string
	DepOnly           bool
	GoFiles           []string
	OtherFiles        []string
	IgnoredGoFiles    []string
	IgnoredOtherFiles []string
	TestGoFiles       []string
	XTestGoFiles      []string
	Module            *packages.Module
}

// VerifyPatternClosure queries `go list -e -deps=true -test=false -json=...` under `env` for
// `patterns` so post-load verification confirms the exact root package set (`!DepOnly`), every
// transitive dependency's resolved directory, module version/GoVersion/replace binding, active/
// ignored/other/test file lists, and freedom from `cmd/go` list errors (including case-insensitive
// filename collisions and language-version mismatches) in a single authoritative `cmd/go` call.
func VerifyPatternClosure(targetDir string, env []string, patterns []string) ([]*VerifiedPackage, map[string]*VerifiedPackage, error) {
	if len(patterns) == 0 {
		patterns = []string{"./..."}
	}
	args := make([]string, 0, 6+len(patterns))
	args = append(
		args,
		"list",
		"-e",
		"-deps=true",
		"-test=false",
		"-json=ImportPath,DepOnly,Name,Dir,GoFiles,CgoFiles,TestGoFiles,XTestGoFiles,OtherFiles,CFiles,CXXFiles,MFiles,HFiles,FFiles,SFiles,SwigFiles,SwigCXXFiles,SysoFiles,IgnoredGoFiles,IgnoredOtherFiles,Module,Error",
		"--",
	)
	args = append(args, patterns...)
	cmd := exec.Command("go", args...)
	cmd.Dir = targetDir
	if len(env) > 0 {
		cmd.Env = env
	}
	out, err := cmd.Output()
	if err != nil {
		return nil, nil, err
	}
	sortedBases := func(lists ...[]string) []string {
		var res []string
		for _, list := range lists {
			for _, f := range list {
				if f != "" {
					res = append(res, filepath.Base(f))
				}
			}
		}
		sort.Strings(res)
		return res
	}
	var roots []*VerifiedPackage
	byPath := make(map[string]*VerifiedPackage)
	dec := json.NewDecoder(bytes.NewReader(out))
	for {
		var raw goListPackageJSON
		if err := dec.Decode(&raw); err != nil {
			if errors.Is(err, io.EOF) {
				break
			}
			return nil, nil, err
		}
		if raw.Error != nil || raw.ImportPath == "" {
			return nil, nil, errors.New("package closure verification failed during post-load go list")
		}
		vp := &VerifiedPackage{
			ImportPath: raw.ImportPath,
			Name:       raw.Name,
			Dir:        raw.Dir,
			DepOnly:    raw.DepOnly,
			GoFiles:    sortedBases(raw.GoFiles, raw.CgoFiles),
			OtherFiles: sortedBases(
				raw.OtherFiles,
				raw.CFiles,
				raw.CXXFiles,
				raw.MFiles,
				raw.HFiles,
				raw.FFiles,
				raw.SFiles,
				raw.SwigFiles,
				raw.SwigCXXFiles,
				raw.SysoFiles,
			),
			IgnoredGoFiles:    sortedBases(raw.IgnoredGoFiles),
			IgnoredOtherFiles: sortedBases(raw.IgnoredOtherFiles),
			TestGoFiles:       sortedBases(raw.TestGoFiles),
			XTestGoFiles:      sortedBases(raw.XTestGoFiles),
			Module:            raw.Module.toPackagesModule(),
		}
		if !vp.DepOnly {
			roots = append(roots, vp)
		}
		byPath[vp.ImportPath] = vp
	}
	return roots, byPath, nil
}

func loadInternal(targetDir string, env []string, mode packages.LoadMode, recordHashes bool, patterns ...string) (*Result, error) {
	fset := token.NewFileSet()
	var (
		hashMu        sync.Mutex
		parsedHash    map[string][32]byte
		parsedRawHash map[string][32]byte
		hashConflict  bool
	)
	if recordHashes {
		parsedHash = make(map[string][32]byte)
		parsedRawHash = make(map[string][32]byte)
	}
	cfg := &packages.Config{
		Dir:   targetDir,
		Env:   env,
		Mode:  mode,
		Tests: false,
		Fset:  fset,
		// go/types resolves every identifier itself; skipping go/parser's redundant
		// AST-level object resolution avoids building ast.File.Scope/Ident.Obj
		// tables that neither go/types nor goextract reads.
		ParseFile: func(fset *token.FileSet, filename string, src []byte) (*ast.File, error) {
			if recordHashes {
				sum := sha256.Sum256(src)
				clean := filepath.Clean(filename)
				eval, evalErr := filepath.EvalSymlinks(clean)
				hashMu.Lock()
				if prev, ok := parsedRawHash[clean]; ok && prev != sum {
					hashConflict = true
				} else {
					parsedRawHash[clean] = sum
				}
				if prev, ok := parsedHash[clean]; ok && prev != sum {
					hashConflict = true
				} else {
					parsedHash[clean] = sum
				}
				if evalErr == nil && eval != "" && eval != clean {
					if prev, ok := parsedHash[eval]; ok && prev != sum {
						hashConflict = true
					} else {
						parsedHash[eval] = sum
					}
				}
				hashMu.Unlock()
			}
			return parser.ParseFile(
				fset,
				filename,
				src,
				parser.AllErrors|parser.ParseComments|parser.SkipObjectResolution,
			)
		},
	}

	if len(patterns) == 0 {
		patterns = []string{"./..."}
	}
	pkgs, err := packages.Load(cfg, patterns...)
	if err != nil {
		return nil, err
	}

	var loadErrs []LoadError
	packages.Visit(pkgs, nil, func(pkg *packages.Package) {
		for _, e := range pkg.Errors {
			loadErrs = append(loadErrs, LoadError{
				Pkg:  pkg.PkgPath,
				Pos:  e.Pos,
				Msg:  e.Msg,
				Kind: ErrorKind(e.Kind),
			})
		}
	})

	return &Result{
		Packages:            pkgs,
		Fset:                fset,
		Errors:              loadErrs,
		ParsedFileHashes:    parsedHash,
		ParsedRawFileHashes: parsedRawHash,
		ParsedFileHashError: hashConflict,
	}, nil
}

// SelectedModule is the version of one module path `cmd/go` selected for the build, and the
// module it is replaced by, if any (ReplaceVersion is empty for a local directory replacement).
// Version is empty when the path is not in the build list.
type SelectedModule struct {
	Path           string
	Version        string
	ReplacePath    string
	ReplaceVersion string
}

// ListSelectedModules asks `cmd/go` (`go list -m -mod=readonly -e -json`) which version of each module path it
// selected under `env`, without loading any package. Selection comes from `go.mod` files alone:
// a per-module error (such as a missing `.info` under `GOPROXY=off`) still reports the selected
// version and replacement, which is all a caller needs to locate the module-cache directory.
func ListSelectedModules(targetDir string, env []string, paths []string) (map[string]SelectedModule, error) {
	out := make(map[string]SelectedModule, len(paths))
	if len(paths) == 0 {
		return out, nil
	}
	// `-mod=readonly` overrides any `-mod=mod` in GOFLAGS: this probe must never record checksums
	// or requirements in the project's `go.sum` or `go.mod`. A selection that cannot be made
	// read-only fails the probe, which declines caching.
	args := append([]string{"list", "-m", "-mod=readonly", "-e", "-json=Path,Version,Replace", "--"}, paths...)
	cmd := exec.Command("go", args...)
	cmd.Dir = targetDir
	// Selection reads `go.mod` files already in the module cache; `GOPROXY=off` keeps a module
	// whose metadata is missing from triggering a network or VCS lookup that the load itself never
	// made (its version is still reported).
	base := env
	if len(base) == 0 {
		base = os.Environ()
	}
	cmd.Env = append(append([]string(nil), base...), "GOPROXY=off")
	raw, err := cmd.Output()
	if err != nil {
		return nil, err
	}
	dec := json.NewDecoder(bytes.NewReader(raw))
	for dec.More() {
		var m struct {
			Path    string
			Version string
			Replace *struct {
				Path    string
				Version string
			}
		}
		if err := dec.Decode(&m); err != nil {
			return nil, err
		}
		sm := SelectedModule{Path: m.Path, Version: m.Version}
		if m.Replace != nil {
			sm.ReplacePath = m.Replace.Path
			sm.ReplaceVersion = m.Replace.Version
		}
		out[m.Path] = sm
	}
	return out, nil
}
