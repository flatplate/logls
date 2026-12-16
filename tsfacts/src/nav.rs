//! Go to definition and find references, computed by the rules in
//! `rules/nav.dl` (TypeScript) and `rules/go.dl` (Go) for a cursor position.

use tslog::{Atom, Checkpoint, Const, Database, Error, Magic, Program, Term, Value};

pub const RULES: &str = include_str!("../rules/nav.dl");
pub const GO_RULES: &str = include_str!("../rules/go.dl");

/// A source position, 0-based; `col` is a UTF-8 byte offset within the line.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Location {
    pub path: String,
    pub line: usize,
    pub col: usize,
}

#[derive(Debug, Default)]
pub struct Answers {
    pub definitions: Vec<Location>,
    pub references: Vec<Location>,
    /// Directories of the Go packages whose imports the query looked at.
    /// Dependencies among them that are not extracted yet are worth
    /// extracting and asking again (see `Extractor::load_go_packages`).
    pub go_dirs: Vec<String>,
}

/// Byte offset of a 0-based line and character column in `src`.
pub fn offset_of(src: &str, line: usize, col: usize) -> Option<usize> {
    let mut start = 0;
    for _ in 0..line {
        start += src[start..].find('\n')? + 1;
    }
    let line_text = src[start..].split('\n').next().unwrap_or("");
    let in_line = match line_text.char_indices().nth(col) {
        Some((i, _)) => i,
        None if line_text.chars().count() == col => line_text.len(),
        None => return None,
    };
    Some(start + in_line)
}

/// What to compute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Query {
    Definitions,
    References,
    Both,
}

/// How to evaluate the rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Eval {
    /// Magic sets: derive only what the query needs.
    Demand,
    /// Every relation in full, for the whole repository.
    Full,
}

/// Evaluate the navigation rules over `db` with the cursor at byte `offset`
/// of `path` (spelled as in `file/2`), under magic sets. Returns the answers
/// and the evaluated database.
pub fn at_cursor(db: Database, path: &str, offset: usize) -> Result<(Answers, Database), Error> {
    ask(db, path, offset, Query::Both, Eval::Demand)
}

/// The navigation rules with the queries for `query`, before any rewrite.
pub fn program(query: Query) -> Result<Program, Error> {
    // Module resolution is part of the query: under magic sets only the
    // specifiers a query reaches are resolved.
    let mut program = Program::parse(&format!("{RULES}\n{}\n{GO_RULES}", crate::MODULE_RULES))?;
    let answer = |pred: &str| Atom::new(pred, ["Path", "Line", "Col"].into_iter().map(Term::var));
    if query != Query::References {
        program.queries.push(answer("goto"));
    }
    if query != Query::Definitions {
        program.queries.push(answer("reference"));
    }
    Ok(program)
}

/// Like [`at_cursor`], choosing what to compute and how.
pub fn ask(
    db: Database,
    path: &str,
    offset: usize,
    query: Query,
    eval: Eval,
) -> Result<(Answers, Database), Error> {
    let program = program(query)?;
    let db = with_cursor(db, path, offset)?;
    let db = match eval {
        Eval::Demand => program.magic()?.evaluate_on(db)?,
        Eval::Full => program.evaluate_on(db)?,
    };
    Ok((read_answers(&db, query), db))
}

/// Like [`ask`], extracting the Go dependency packages the query reaches
/// and asking again until it reaches no new ones.
pub fn ask_loading(
    extractor: &mut crate::Extractor,
    mut db: Database,
    path: &str,
    offset: usize,
    query: Query,
    eval: Eval,
) -> Result<(Answers, Database), Error> {
    loop {
        let base = db.checkpoint();
        let (answers, mut out) = ask(db, path, offset, query, eval)?;
        out.rollback(&base);
        if extractor.load_go_packages(&answers.go_dirs, &mut out)? == 0 {
            return Ok((answers, out));
        }
        db = out;
    }
}

/// Answers many queries over one database, as a long-running process would:
/// the rules are rewritten once, and after each query the database is rolled
/// back to the extracted facts, keeping the indexes built so far.
pub struct Navigator {
    db: Option<Database>,
    base: Checkpoint,
    programs: Vec<(Query, Magic)>,
}

impl Navigator {
    /// Rewrite the rules and build every index they can use on `db`, so
    /// that even the first query is fast.
    pub fn new(mut db: Database) -> Result<Self, Error> {
        let programs: Vec<(Query, Magic)> = [Query::Definitions, Query::References, Query::Both]
            .into_iter()
            .map(|q| Ok((q, program(q)?.magic()?)))
            .collect::<Result<_, Error>>()?;
        for (_, magic) in &programs {
            magic.prepare(&mut db)?;
        }
        Ok(Navigator {
            base: db.checkpoint(),
            db: Some(db),
            programs,
        })
    }

    /// Note on `db` every index the queries can use, for
    /// [`Database::save`] to write, without building them.
    pub fn plan_indexes(db: &mut Database) -> Result<(), Error> {
        for query in [Query::Definitions, Query::References, Query::Both] {
            program(query)?.magic()?.plan_indexes(db)?;
        }
        Ok(())
    }

    pub fn ask(&mut self, path: &str, offset: usize, query: Query) -> Result<Answers, Error> {
        let db = self.db.take().expect("an earlier query failed");
        let magic = &self.programs.iter().find(|(q, _)| *q == query).unwrap().1;
        let mut db = magic.evaluate_on(with_cursor(db, path, offset)?)?;
        let answers = read_answers(&db, query);
        db.rollback(&self.base);
        self.db = Some(db);
        Ok(answers)
    }

    /// Roll the database back to `to` (taken on [`Navigator::database`]),
    /// apply `change`, and answer later queries from the result. Indexes on
    /// relations that `change` only extends are kept up to date, not rebuilt.
    pub fn rebase(
        &mut self,
        to: &Checkpoint,
        change: impl FnOnce(&mut Database) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let db = self.db.as_mut().expect("an earlier query failed");
        db.rollback(to);
        change(db)?;
        self.base = db.checkpoint();
        Ok(())
    }

    pub fn database(&self) -> &Database {
        self.db.as_ref().expect("an earlier query failed")
    }
}

fn with_cursor(mut db: Database, path: &str, offset: usize) -> Result<Database, Error> {
    let cursor = db.relation("cursor", 2)?;
    let path = db.sym(path);
    db.insert(cursor, &[path, Value::Int(offset as i64)]);
    Ok(db)
}

fn read_answers(db: &Database, query: Query) -> Answers {
    let read = |pred: &str| -> Vec<Location> {
        db.tuples(pred)
            .into_iter()
            .map(|t| match &t[..] {
                [Const::Sym(path), Const::Int(line), Const::Int(col)] => Location {
                    path: path.clone(),
                    line: *line as usize,
                    col: *col as usize,
                },
                _ => unreachable!("{pred} has (path, line, col) tuples"),
            })
            .collect()
    };
    let mut go_dirs: Vec<String> = db
        .predicates()
        .into_iter()
        .filter(|p| p.starts_with("go_import_dir$"))
        .flat_map(|p| db.tuples(p))
        .filter_map(|t| match &t[1] {
            Const::Sym(dir) => Some(dir.clone()),
            _ => None,
        })
        .collect();
    go_dirs.sort();
    go_dirs.dedup();
    Answers {
        go_dirs,
        definitions: if query == Query::References {
            Vec::new()
        } else {
            read("goto")
        },
        references: if query == Query::Definitions {
            Vec::new()
        } else {
            read("reference")
        },
    }
}
