//! `tslog [--stats] <file.dl | ->`
//!
//! Evaluates the program. If it contains `?- atom.` queries, prints the
//! matching facts for each; otherwise prints every relation.

use std::io::Read;
use std::process::ExitCode;
use std::time::Instant;

use tslog::{Atom, Const, Program, Term};

fn main() -> ExitCode {
    let mut stats = false;
    let mut path = None;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--stats" => stats = true,
            "-h" | "--help" => {
                eprintln!("usage: tslog [--stats] <file.dl | ->");
                return ExitCode::SUCCESS;
            }
            _ => path = Some(arg),
        }
    }
    let Some(path) = path else {
        eprintln!("usage: tslog [--stats] <file.dl | ->");
        return ExitCode::FAILURE;
    };

    let src = if path == "-" {
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s).map(|_| s)
    } else {
        std::fs::read_to_string(&path)
    };
    let src = match src {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: cannot read {path}: {e}");
            return ExitCode::FAILURE;
        }
    };

    let start = Instant::now();
    let result = Program::parse(&src).and_then(|p| Ok((p.evaluate()?, p)));
    let elapsed = start.elapsed();
    let (db, program) = match result {
        Ok(ok) => ok,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };

    let print = |pred: &str, tuple: Vec<Const>| {
        println!("{}.", Atom::new(pred, tuple.into_iter().map(Term::Const)));
    };
    if program.queries.is_empty() {
        for pred in db.predicates() {
            db.tuples(pred).into_iter().for_each(|t| print(pred, t));
        }
    } else {
        for query in &program.queries {
            let answers = db.query(query);
            println!("?- {query}.  % {} answer(s)", answers.len());
            answers.into_iter().for_each(|t| print(&query.pred, t));
        }
    }

    if stats {
        eprintln!("evaluated in {elapsed:.2?}");
        for pred in db.predicates() {
            eprintln!("  {pred}: {} tuples", db.len(pred));
        }
    }
    ExitCode::SUCCESS
}
