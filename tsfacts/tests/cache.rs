//! The facts cache: a workspace served from the cache, with files changed,
//! added and deleted since on top, answers every query like a fresh
//! extraction; touched-only files count as unchanged; config changes
//! rebuild it.

use std::path::{Path, PathBuf};

use tsfacts::cache::{Opened, open_in};
use tsfacts::nav::{Navigator, Query};

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let path = entry.unwrap().path();
        let target = to.join(path.file_name().unwrap());
        if path.is_dir() {
            copy_dir(&path, &target);
        } else {
            std::fs::copy(&path, &target).unwrap();
        }
    }
}

/// A navigator over `opened`, set up the way the language server does.
fn serve(opened: Opened) -> Navigator {
    let Opened {
        extractor,
        mut db,
        fresh,
        ..
    } = opened;
    if let Some(snapshot) = fresh {
        Navigator::plan_indexes(&mut db).unwrap();
        db = snapshot.save(&extractor, &db).unwrap();
    }
    Navigator::new(db).unwrap()
}

/// Definitions and references at the start of words: half the words of the
/// package the test changes, a sample elsewhere (debug builds are slow).
fn everything(nav: &mut Navigator, root: &Path) -> Vec<(String, usize, String)> {
    let mut out = Vec::new();
    for file in tsfacts::find_sources(root).unwrap() {
        let path = file.to_string_lossy().into_owned();
        let src = std::fs::read_to_string(&file).unwrap();
        let bytes = src.as_bytes();
        let step = if path.contains("store/") { 2 } else { 12 };
        let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
        let starts = (0..bytes.len())
            .filter(|&i| bytes[i].is_ascii_alphabetic() && (i == 0 || !word(bytes[i - 1])));
        for i in starts.step_by(step) {
            {
                let a = nav.ask(&path, i, Query::Both).unwrap();
                out.push((
                    path.clone(),
                    i,
                    format!("{:?} {:?}", a.definitions, a.references),
                ));
            }
        }
    }
    out
}

fn fresh(root: &Path) -> Vec<(String, usize, String)> {
    everything(&mut serve(open_in(root, None).unwrap()), root)
}

#[test]
fn cache_follows_changes_on_disk() {
    let tmp = std::env::temp_dir().join(format!("tsfacts-cache-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let root: PathBuf = std::path::absolute(tmp.join("ws")).unwrap();
    let cache = tmp.join("cache");
    let testdata = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    copy_dir(&testdata.join("go"), &root.join("go"));
    copy_dir(&testdata.join("nav"), &root.join("nav"));

    let first = open_in(&root, Some(&cache)).unwrap();
    assert!(first.fresh.is_some(), "no cache yet");
    let mut nav = serve(first);
    let expected = everything(&mut nav, &root);
    drop(nav);
    let names: Vec<_> = std::fs::read_dir(&cache)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names.len(), 1, "one cache file: {names:?}");

    // Unchanged, and rewritten with the same contents: served as cached.
    let store = root.join("go/store/store.go");
    std::fs::write(&store, std::fs::read(&store).unwrap()).unwrap();
    let again = open_in(&root, Some(&cache)).unwrap();
    assert!(again.fresh.is_none());
    assert_eq!(again.changed, Vec::<String>::new());
    assert_eq!(everything(&mut serve(again), &root), expected);

    // A pull: one file edited, one added, one deleted.
    let text = std::fs::read_to_string(&store).unwrap();
    std::fs::write(
        &store,
        text.replace("func New(", "func Extra() int { return Max }\n\nfunc New("),
    )
    .unwrap();
    std::fs::write(
        root.join("go/store/extra.go"),
        "package store\n\nfunc UsesExtra() int { return Extra() + helper() }\n",
    )
    .unwrap();
    std::fs::remove_file(root.join("nav/settings.ts")).unwrap();
    let pulled = open_in(&root, Some(&cache)).unwrap();
    assert!(pulled.fresh.is_none());
    let mut changed = pulled.changed.clone();
    changed.sort();
    let p = |f: &str| root.join(f).to_string_lossy().into_owned();
    assert_eq!(
        changed,
        vec![
            p("go/store/extra.go"),
            p("go/store/store.go"),
            p("nav/settings.ts")
        ]
    );
    let answers = everything(&mut serve(pulled), &root);
    assert_eq!(answers, fresh(&root));
    assert_ne!(answers, expected);
    // Sanity: the new function's definition is found from the new file.
    assert!(
        answers
            .iter()
            .any(|(path, _, a)| path.ends_with("extra.go") && a.contains("store.go"))
    );

    // A config change rebuilds the cache.
    let gomod = root.join("go/go.mod");
    let text = std::fs::read_to_string(&gomod).unwrap();
    std::fs::write(&gomod, format!("{text}\n// changed\n")).unwrap();
    let rebuilt = open_in(&root, Some(&cache)).unwrap();
    assert!(rebuilt.fresh.is_some(), "a config changed");
    assert_eq!(everything(&mut serve(rebuilt), &root), fresh(&root));
    let after = open_in(&root, Some(&cache)).unwrap();
    assert!(after.fresh.is_none() && after.changed.is_empty());

    std::fs::remove_dir_all(&tmp).unwrap();
}
