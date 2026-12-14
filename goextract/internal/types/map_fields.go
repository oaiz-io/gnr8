package types

import (
	"go/ast"
	"go/parser"
	"go/token"
	"path"
	"reflect"
	"strconv"
)

// MapField binds a free-form map diagnostic to the payload field it describes.
// A named map is itself the schema and has no wire field.
type MapField struct {
	File  string `json:"file"`
	Owner string `json:"owner"`
	Field string `json:"field"`
	Wire  string `json:"wire,omitempty"`
	Depth int    `json:"depth"`
}

// A declaration is identified within the Go module, independently of any
// public schema renames. Only an unambiguous single embedding is followed.
type declarationID struct {
	pkg  string
	name string
}

type declaration struct {
	file    string
	imports []*ast.ImportSpec
	fields  []MapField
	embed   ast.Expr
}

// MapFields checks committed declarations without loading imports or compiling
// a package. A declaration in any file can shadow a predeclared type for the
// entire package. Treat even build-tagged declarations as possible shadows.
func MapFields(module string, sources map[string]string) map[string]map[string][]MapField {
	decls := make(map[declarationID]declaration)
	packages := make(map[string]string)
	uncertain := make(map[string]bool)
	for name, source := range sources {
		pkg := path.Join(module, path.Dir(name))
		file, err := parser.ParseFile(token.NewFileSet(), "", source, parser.SkipObjectResolution)
		if err != nil || (packages[pkg] != "" && packages[pkg] != file.Name.Name) {
			uncertain[pkg] = true
			continue
		}
		packages[pkg] = file.Name.Name
		for _, decl := range file.Decls {
			group, ok := decl.(*ast.GenDecl)
			if !ok || group.Tok != token.TYPE {
				continue
			}
			for _, spec := range group.Specs {
				t := spec.(*ast.TypeSpec)
				id := declarationID{pkg, t.Name.Name}
				if id.name == "string" || id.name == "any" {
					uncertain[pkg] = true
				}
				if _, exists := decls[id]; exists || t.Assign.IsValid() || t.TypeParams != nil {
					decls[id] = declaration{}
					continue
				}
				d := declaration{file: name, imports: file.Imports}
				if st, ok := t.Type.(*ast.StructType); ok {
					d.fields, d.embed = structMaps(name, id.name, st)
				} else if depth, ok := stringMapDepth(t.Type); ok {
					d.fields = []MapField{{File: name, Owner: id.name, Field: id.name, Depth: depth}}
				}
				decls[id] = d
			}
		}
	}

	fields := make(map[string]map[string][]MapField)
	for id, d := range decls {
		if uncertain[id.pkg] || d.file == "" {
			continue
		}
		if d.embed != nil {
			child := d.embeddedID(id.pkg, packages)
			inner, ok := decls[child]
			if !ok || uncertain[child.pkg] || inner.file == "" || inner.embed != nil {
				continue
			}
			for _, field := range inner.fields {
				if field.Wire != "" {
					d.fields = append(d.fields, field)
				}
			}
		}
		if len(d.fields) > 0 {
			if fields[d.file] == nil {
				fields[d.file] = make(map[string][]MapField)
			}
			fields[d.file][id.name] = d.fields
		}
	}
	return fields
}

// Bind an import by its full path and actual package name or explicit alias.
// The last component of an import path need not be the package name.
func (d declaration) embeddedID(pkg string, packages map[string]string) declarationID {
	expr := d.embed
	if ptr, ok := expr.(*ast.StarExpr); ok {
		expr = ptr.X
	}
	if name, ok := expr.(*ast.Ident); ok {
		return declarationID{pkg, name.Name}
	}
	selector, ok := expr.(*ast.SelectorExpr)
	if !ok {
		return declarationID{}
	}
	qualifier, ok := selector.X.(*ast.Ident)
	if !ok {
		return declarationID{}
	}
	var id declarationID
	for _, imp := range d.imports {
		importPath, err := strconv.Unquote(imp.Path.Value)
		if err != nil {
			return declarationID{}
		}
		name := packages[importPath]
		if imp.Name != nil {
			name = imp.Name.Name
		}
		if name == qualifier.Name {
			if id.pkg != "" {
				return declarationID{}
			}
			id = declarationID{importPath, selector.Sel.Name}
		}
	}
	return id
}

func structMaps(file, owner string, st *ast.StructType) ([]MapField, ast.Expr) {
	var fields []MapField
	var child ast.Expr
	for _, f := range st.Fields.List {
		if len(f.Names) == 0 {
			if child != nil {
				return nil, nil
			}
			child = f.Type
			continue
		}
		depth, ok := stringMapDepth(f.Type)
		if !ok {
			continue
		}
		var tag string
		if f.Tag != nil {
			var err error
			tag, err = strconv.Unquote(f.Tag.Value)
			if err != nil {
				continue
			}
		}
		for _, name := range f.Names {
			wire, _, _, skip := parsePayloadTag(reflect.StructTag(tag), name.Name)
			if !skip {
				fields = append(fields, MapField{file, owner, name.Name, wire, depth})
			}
		}
	}
	return fields, child
}

// Require literal types. Named keys and aliases can change in other files.
func stringMapDepth(expr ast.Expr) (int, bool) {
	depth := 0
	for {
		switch t := ast.Unparen(expr).(type) {
		case *ast.StarExpr:
			expr = t.X
		case *ast.ArrayType:
			depth++
			expr = t.Elt
		case *ast.MapType:
			key, ok := ast.Unparen(t.Key).(*ast.Ident)
			if !ok || key.Name != "string" {
				return 0, false
			}
			switch value := ast.Unparen(t.Value).(type) {
			case *ast.Ident:
				return depth, value.Name == "any"
			case *ast.InterfaceType:
				return depth, len(value.Methods.List) == 0
			}
			return 0, false
		default:
			return 0, false
		}
	}
}
