package store

func (s *Store) Count() int {
	return len(s.items) + helper()
}

func helper() int { return Max }
