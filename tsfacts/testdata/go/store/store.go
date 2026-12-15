package store

import "errors"

// Max is the most items a store holds.
const Max = 10

var ErrMissing = errors.New("missing")

type Owner struct {
	Email string
}

type Item struct {
	ID    string
	Owner *Owner
}

type Repo interface {
	Find(id string) (*Item, error)
}

type Base struct{}

func (b *Base) Hello() string { return "hi" }

type Store struct {
	Base
	items []Item
	limit int
}

func New() *Store {
	return &Store{limit: Max}
}

func (s *Store) Find(id string) (*Item, error) {
	for i, it := range s.items {
		if it.ID == id {
			return &s.items[i], nil
		}
	}
	return nil, ErrMissing
}
