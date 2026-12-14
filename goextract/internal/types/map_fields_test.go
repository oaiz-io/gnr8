package types

import (
	"reflect"
	"testing"
)

func TestMapFieldsUsesPayloadNamesAndOnlyDirectLiteralMaps(t *testing.T) {
	source := "package books\ntype Record struct {\n" +
		"Labels *map[string]any `json:\"other,omitempty\"`\n" +
		"Other any `json:\"labels\"`\n" +
		"Rows [2][]*map[string]interface{} `form:\"rows\"`\n" +
		"Untitled map[string]any\n" +
		"Hidden map[string]any `json:\"-\"`\n" +
		"Number map[int]any\nKey map[Key]any\nNamed Dictionary\n" +
		"Values map[string]string\n}"
	want := []MapField{
		{"f.go", "Record", "Labels", "other", 0},
		{"f.go", "Record", "Rows", "rows", 2},
		{"f.go", "Record", "Untitled", "Untitled", 0},
	}
	if got := MapFields("example.org/books", map[string]string{"f.go": source})["f.go"]["Record"]; !reflect.DeepEqual(got, want) {
		t.Fatalf("got %#v, want %#v", got, want)
	}
	if got := MapFields("example.org/books", map[string]string{"f.go": source + " invalid"}); len(got) > 0 {
		t.Fatalf("accepted partial syntax tree: %#v", got)
	}
}

func TestMapFieldsKeepsTheDeclaringOwnerOfAnEmbeddedMap(t *testing.T) {
	fields := MapFields("example.org/books", map[string]string{"f.go": `package books
type Dict map[string]any
type Alias = Dict
type Details struct { Labels map[string]any }
type Record struct { *Details }
type Chain struct { Record }
type Multiple struct { Details; More }
type External struct { other.Details }
`})["f.go"]
	if !reflect.DeepEqual(fields["Dict"], []MapField{{"f.go", "Dict", "Dict", "", 0}}) ||
		!reflect.DeepEqual(fields["Record"], []MapField{{"f.go", "Details", "Labels", "Labels", 0}}) {
		t.Fatalf("lost declaration identity: %#v", fields)
	}
	for _, name := range []string{"Alias", "Chain", "Multiple", "External"} {
		if len(fields[name]) != 0 {
			t.Errorf("guessed a field for %s", name)
		}
	}
}

func TestMapFieldsRejectsShadowedTypesOnlyInAffectedPackage(t *testing.T) {
	const record = "package books; type Record struct { Labels map[string]any }"
	for _, decl := range []string{"type string = int", "type any = interface{ Read() }", "type Broken"} {
		fields := MapFields("example.org/books", map[string]string{
			"a/record.go": record, "a/other.go": "package books; " + decl,
			"b/record.go": record,
		})
		if len(fields) != 1 || len(fields["b/record.go"]["Record"]) != 1 {
			t.Errorf("%s: %#v", decl, fields)
		}
	}
}

func TestMapFieldsFollowsOnlyUnambiguousModuleDeclarations(t *testing.T) {
	sources := map[string]string{
		"shared/data.go": "package books; type Details struct { Labels map[string]any }",
		"shared/item.go": "package books; type Item struct { *Details }",
		"a.go":           `package api; import "example.org/api/shared"; type A struct { books.Details }`,
		"b.go":           `package api; import src "example.org/api/shared"; type B struct { *src.Details }`,
		"c.go":           `package api; import "external/shared"; type C struct { books.Details }`,
	}
	fields := MapFields("example.org/api", sources)
	want := []MapField{{"shared/data.go", "Details", "Labels", "Labels", 0}}
	for file, name := range map[string]string{"shared/item.go": "Item", "a.go": "A", "b.go": "B"} {
		if got := fields[file][name]; !reflect.DeepEqual(got, want) {
			t.Errorf("%s: %#v", file, got)
		}
	}
	if len(fields["c.go"]) != 0 {
		t.Errorf("bound an external type: %#v", fields)
	}
	sources["shared/other.go"] = "package books; type Details struct { Labels any }"
	if got := MapFields("example.org/api", sources); len(got) != 0 {
		t.Errorf("guessed between two declarations: %#v", got)
	}
}
