//! ```text
//! tsfacts [--stats] PATH...                         print the extracted facts
//! tsfacts [--stats] --rules FILE... PATH...         run rules, print their `?-` answers
//! tsfacts [--stats] --def FILE:LINE:COL PATH...     go to definition (1-based line/col)
//! tsfacts [--stats] --refs FILE:LINE:COL PATH...    find references
//! tsfacts --serve PATH...                           load once, then answer
//!                                                   `def|refs FILE:LINE:COL` lines from stdin
//! tsfacts --lsp                                     language server on stdio (see `tsfacts::lsp`)
//! ```
//!
//! Rules are evaluated with magic sets, deriving only what the queries need;
//! `--full` evaluates every relation in full instead.

use std::path::Path;
use std::process::ExitCode;
use std::time::Instant;

use tsfacts::{Extractor, nav};
use tslog::{Atom, Database, Program, Term};

const USAGE: &str = "usage: tsfacts [--stats] [--full] [--rules FILE]... [--def|--refs FILE:LINE:COL | --serve] PATH...\n       tsfacts --lsp";

enum Mode {
    Dump,
    Serve,
    Rules(Vec<String>),
    Nav {
        refs: bool,
        file: String,
        line: usize,
        col: usize,
    },
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn parse_position(arg: &str) -> Option<(String, usize, usize)> {
    let mut parts = arg.rsplitn(3, ':');
    let col = parts.next()?.parse::<usize>().ok()?.checked_sub(1)?;
    let line = parts.next()?.parse::<usize>().ok()?.checked_sub(1)?;
    Some((parts.next()?.to_owned(), line, col))
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut mode = Mode::Dump;
    let mut paths = Vec::new();
    let mut stats = false;
    let mut full = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--stats" => stats = true,
            "--full" => full = true,
            "--serve" => mode = Mode::Serve,
            "--lsp" => {
                let stdin = std::io::stdin().lock();
                return Ok(tsfacts::lsp::run(stdin, std::io::stdout().lock())?);
            }
            "--rules" => {
                let file = args.next().ok_or(USAGE)?;
                match &mut mode {
                    Mode::Rules(files) => files.push(file),
                    _ => mode = Mode::Rules(vec![file]),
                }
            }
            "--def" | "--refs" => {
                let pos = args.next().ok_or(USAGE)?;
                let (file, line, col) = parse_position(&pos).ok_or("expected FILE:LINE:COL")?;
                mode = Mode::Nav {
                    refs: arg == "--refs",
                    file,
                    line,
                    col,
                };
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            _ => paths.push(arg),
        }
    }
    if paths.is_empty() {
        return Err(USAGE.into());
    }

    let start = Instant::now();
    let roots: Vec<&Path> = paths.iter().map(Path::new).collect();
    let (mut extractor, db) = tsfacts::load(&roots)?;
    if stats {
        let s = extractor.stats;
        eprintln!(
            "extracted {} files ({} of dependencies, {} with syntax errors), {} nodes, \
             {} facts in {:.2?}; resolved {}/{} module specifiers",
            s.files,
            s.dependency_files,
            s.files_with_errors,
            s.nodes,
            db.total_len(),
            start.elapsed(),
            s.resolved_specifiers,
            s.module_specifiers,
        );
    }

    let start = Instant::now();
    let db = match mode {
        Mode::Serve => return serve(&extractor, db),
        Mode::Dump => {
            for pred in db.predicates() {
                for tuple in db.tuples(pred) {
                    println!("{}.", Atom::new(pred, tuple.into_iter().map(Term::Const)));
                }
            }
            return Ok(());
        }
        Mode::Rules(files) => {
            let mut program = Program::new();
            for file in &files {
                let src = std::fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?;
                program
                    .extend_from_str(&src)
                    .map_err(|e| format!("{file}: {e}"))?;
            }
            let db = if full {
                program.evaluate_on(db)?
            } else {
                program.magic()?.evaluate_on(db)?
            };
            for query in &program.queries {
                let answers = db.query(query);
                println!("?- {query}.  % {} answer(s)", answers.len());
                for tuple in answers {
                    println!(
                        "{}.",
                        Atom::new(&query.pred, tuple.into_iter().map(Term::Const))
                    );
                }
            }
            db
        }
        Mode::Nav {
            refs,
            file,
            line,
            col,
        } => {
            let (recorded, offset) = locate(&extractor, &file, line, col)?;
            let query = if refs {
                nav::Query::References
            } else {
                nav::Query::Definitions
            };
            let eval = if full {
                nav::Eval::Full
            } else {
                nav::Eval::Demand
            };
            let (answers, db) = nav::ask_loading(
                &mut extractor,
                db,
                &recorded.to_string_lossy(),
                offset,
                query,
                eval,
            )?;
            let locations = if refs {
                answers.references
            } else {
                answers.definitions
            };
            for l in &locations {
                println!("{}:{}:{}", shown(&l.path), l.line + 1, l.col + 1);
            }
            if locations.is_empty() {
                eprintln!(
                    "no {} found",
                    if refs { "references" } else { "definition" }
                );
            }
            db
        }
    };
    if stats {
        eprintln!(
            "evaluated in {:.2?}, {} facts in total",
            start.elapsed(),
            db.total_len()
        );
        for pred in db.predicates() {
            eprintln!("  {pred}: {}", db.len(pred));
        }
    }
    Ok(())
}

/// The extracted file that `file` names (matched by canonical path), and the
/// byte offset of a 0-based line and column in it.
fn locate(
    extractor: &Extractor,
    file: &str,
    line: usize,
    col: usize,
) -> Result<(std::path::PathBuf, usize), Box<dyn std::error::Error>> {
    let wanted = std::fs::canonicalize(file).map_err(|e| format!("{file}: {e}"))?;
    let recorded = extractor
        .files()
        .iter()
        .find(|p| std::fs::canonicalize(p).is_ok_and(|p| p == wanted))
        .ok_or_else(|| format!("{file} is not among the extracted files"))?;
    let src = std::fs::read_to_string(recorded)?;
    let offset = nav::offset_of(&src, line, col).ok_or("position is outside the file")?;
    Ok((recorded.clone(), offset))
}

/// Answer `def FILE:LINE:COL` and `refs FILE:LINE:COL` lines from stdin, one
/// result block each, ended by a `% N result(s) in T` line.
fn serve(extractor: &Extractor, db: Database) -> Result<(), Box<dyn std::error::Error>> {
    use std::io::{BufRead, Write};
    let start = Instant::now();
    let mut navigator = nav::Navigator::new(db)?;
    eprintln!("ready (rules prepared in {:.2?})", start.elapsed());
    let stdout = std::io::stdout();
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        let mut out = stdout.lock();
        let Some((cmd, pos)) = line.trim().split_once(' ') else {
            continue;
        };
        let query = match cmd {
            "def" => nav::Query::Definitions,
            "refs" => nav::Query::References,
            _ => {
                writeln!(out, "% error: unknown command {cmd:?}")?;
                continue;
            }
        };
        let Some((file, l, c)) = parse_position(pos.trim()) else {
            writeln!(out, "% error: expected FILE:LINE:COL")?;
            continue;
        };
        let (path, offset) = match locate(extractor, &file, l, c) {
            Ok(found) => found,
            Err(e) => {
                writeln!(out, "% error: {e}")?;
                continue;
            }
        };
        let start = Instant::now();
        let answers = navigator.ask(&path.to_string_lossy(), offset, query)?;
        let elapsed = start.elapsed();
        let locations = match query {
            nav::Query::References => answers.references,
            _ => answers.definitions,
        };
        for l in &locations {
            writeln!(out, "{}:{}:{}", shown(&l.path), l.line + 1, l.col + 1)?;
        }
        writeln!(out, "% {} result(s) in {elapsed:.2?}", locations.len())?;
        out.flush()?;
    }
    Ok(())
}

/// `path` relative to the working directory if it is below it.
fn shown(path: &str) -> String {
    std::env::current_dir()
        .ok()
        .and_then(|cwd| {
            Some(
                Path::new(path)
                    .strip_prefix(cwd)
                    .ok()?
                    .display()
                    .to_string(),
            )
        })
        .unwrap_or_else(|| path.to_owned())
}
