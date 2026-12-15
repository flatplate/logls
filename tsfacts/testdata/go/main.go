package main

import (
	"fmt"

	"example.com/shop/store"
	shop "example.com/shop/store"
)

type wrapper struct {
	inner *store.Store
}

func (w wrapper) count() int { return w.inner.Count() }

func main() {
	s := store.New()
	item, err := s.Find("x")
	if err != nil {
		fmt.Println(err)
		return
	}
	item, err = s.Find("y")
	fmt.Println(item.Owner.Email, s.Hello())
	x := 1
	{
		x := 2
		fmt.Println(x)
	}
	fmt.Println(x)
	var r store.Repo = s
	found, _ := r.Find("z")
	w := wrapper{inner: shop.New()}
	fmt.Println(found.ID, w.count(), store.Max)
	var direct store.Item
	direct.ID = "d"
}
