package edge

import "example.com/shop/store"

type Pair[K comparable, V any] struct {
	Key K
	Val V
}

func First[T any](xs []T) T { return xs[0] }

func Kinds(v any) string {
	switch t := v.(type) {
	case int:
		return "int"
	case string:
		return t
	}
	return ""
}

func Items() []store.Item {
	items := []store.Item{{ID: "a"}, {Owner: &store.Owner{Email: "e"}}}
	byID := map[string]*store.Item{}
	for _, it := range items {
		byID[it.ID] = &it
	}
	byID["a"].Owner.Email = "f"
	p := Pair[string, int]{Key: "k", Val: 1}
	_ = p.Key
	f := func(s *store.Store) int { return s.Count() }
	_ = f
	return items
}
