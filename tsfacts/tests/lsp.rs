//! The language server, driven over in-memory stdio on testdata/workspace.

use std::path::{Path, PathBuf};

use serde_json::{Value as Json, json};

fn root() -> PathBuf {
    std::fs::canonicalize(Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/workspace")).unwrap()
}

fn uri(rel: &str) -> String {
    format!("file://{}", root().join(rel).display())
}

fn frame(message: Json) -> String {
    let body = message.to_string();
    format!("Content-Length: {}\r\n\r\n{body}", body.len())
}

/// Run a session (`exit` is appended) and return the replies by id.
fn session(utf8: bool, requests: &[Json]) -> Vec<Json> {
    let encodings = if utf8 {
        json!(["utf-8", "utf-16"])
    } else {
        json!(["utf-16"])
    };
    let mut input = frame(json!({
        "jsonrpc": "2.0", "id": 0, "method": "initialize",
        "params": {
            "rootUri": format!("file://{}", root().display()),
            "capabilities": { "general": { "positionEncodings": encodings } },
        },
    }));
    input += &frame(json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }));
    let mut id = 0;
    for request in requests {
        let mut request = request.clone();
        request["jsonrpc"] = json!("2.0");
        if request
            .as_object_mut()
            .unwrap()
            .remove("notification")
            .is_none()
        {
            id += 1;
            request["id"] = json!(id);
        }
        input += &frame(request);
    }
    input += &frame(json!({ "jsonrpc": "2.0", "method": "exit" }));

    let mut output = Vec::new();
    tsfacts::lsp::run(input.as_bytes(), &mut output).unwrap();
    let output = String::from_utf8(output).unwrap();
    let mut replies = Vec::new();
    let mut rest = output.as_str();
    while let Some((header, after)) = rest.split_once("\r\n\r\n") {
        let len: usize = header
            .strip_prefix("Content-Length: ")
            .unwrap()
            .parse()
            .unwrap();
        replies.push(serde_json::from_str(&after[..len]).unwrap());
        rest = &after[len..];
    }
    replies
}

fn position(rel: &str, line: usize, character: usize) -> Json {
    json!({ "textDocument": { "uri": uri(rel) }, "position": { "line": line, "character": character } })
}

fn range_at(rel: &str, line: usize, start: usize, end: usize) -> Json {
    json!({
        "uri": uri(rel),
        "range": {
            "start": { "line": line, "character": start },
            "end": { "line": line, "character": end },
        },
    })
}

const MAIN: &str = "packages/app/src/main.ts";
const HELPER: &str = "packages/lib/src/util/helper.ts";

#[test]
fn definition_and_references() {
    let mut refs = position(HELPER, 0, 18);
    refs["context"] = json!({ "includeDeclaration": false });
    let replies = session(
        true,
        &[
            json!({ "method": "textDocument/definition", "params": position(MAIN, 6, 2) }),
            json!({ "method": "textDocument/references", "params": refs }),
            json!({ "method": "textDocument/hover", "params": position(MAIN, 6, 2) }),
            json!({ "method": "shutdown" }),
        ],
    );
    assert_eq!(
        replies[0]["result"]["capabilities"]["positionEncoding"],
        "utf-8"
    );
    assert_eq!(replies[1]["result"], json!([range_at(HELPER, 0, 16, 22)]));
    let refs = replies[2]["result"].as_array().unwrap();
    assert_eq!(refs.len(), 5, "{refs:?}"); // the six references less the declaration
    assert!(refs.contains(&range_at("packages/lib/src/index.ts", 0, 9, 15)));
    assert_eq!(replies[3]["error"]["code"], -32601);
    assert_eq!(replies[4]["result"], Json::Null);
}

#[test]
fn files_outside_the_project_have_no_answers() {
    let mut outside = position(MAIN, 0, 0);
    outside["textDocument"]["uri"] = json!("file:///nonexistent/x.ts");
    let replies = session(
        false,
        &[json!({ "method": "textDocument/definition", "params": outside })],
    );
    assert_eq!(
        replies[0]["result"]["capabilities"]["positionEncoding"],
        "utf-16"
    );
    assert_eq!(replies[1]["result"], json!([]));
}

fn notification(method: &str, params: Json) -> Json {
    json!({ "method": method, "params": params, "notification": true })
}

#[test]
fn unsaved_edits_are_answered_from_the_buffer() {
    let main = std::fs::read_to_string(root().join(MAIN)).unwrap();
    let helper = std::fs::read_to_string(root().join(HELPER)).unwrap();
    // The buffer moves `helper` down two lines and adds a caller at the top.
    let edited_helper = format!("// one\n// two\n{helper}");
    let edited_main = format!("{main}more + helper(2);\n");
    let open = |rel: &str, text: &str| {
        notification(
            "textDocument/didOpen",
            json!({ "textDocument": { "uri": uri(rel), "languageId": "typescript", "version": 1, "text": text } }),
        )
    };
    let change = |rel: &str, text: &str| {
        notification(
            "textDocument/didChange",
            json!({ "textDocument": { "uri": uri(rel), "version": 2 }, "contentChanges": [{ "text": text }] }),
        )
    };
    let new_file = "packages/app/src/fresh.ts";
    let replies = session(
        true,
        &[
            open(HELPER, &helper),
            change(HELPER, &edited_helper),
            open(MAIN, &main),
            change(MAIN, &edited_main),
            // `helper` in the new last line of main.ts goes to the moved declaration.
            json!({ "method": "textDocument/definition", "params": position(MAIN, 7, 8) }),
            // A new, unsaved file importing it.
            open(
                new_file,
                "import { helper } from '@acme/lib';\nhelper(3);\n",
            ),
            change(
                new_file,
                "import { helper } from '@acme/lib';\nhelper(3);\n",
            ),
            json!({ "method": "textDocument/definition", "params": position(new_file, 1, 0) }),
            json!({ "method": "textDocument/references", "params": position(HELPER, 2, 18) }),
            // Closing without saving goes back to the disk contents.
            notification(
                "textDocument/didClose",
                json!({ "textDocument": { "uri": uri(HELPER) } }),
            ),
            json!({ "method": "textDocument/definition", "params": position(MAIN, 6, 2) }),
        ],
    );
    let results: Vec<&Json> = replies[1..].iter().map(|r| &r["result"]).collect();
    assert_eq!(*results[0], json!([range_at(HELPER, 2, 16, 22)]));
    assert_eq!(*results[1], json!([range_at(HELPER, 2, 16, 22)]));
    let refs = results[2].as_array().unwrap();
    assert!(refs.contains(&range_at(MAIN, 7, 7, 13)), "{refs:?}");
    assert!(refs.contains(&range_at(new_file, 1, 0, 6)), "{refs:?}");
    // The six of the disk version, the new call in main.ts, and the import
    // and the call in fresh.ts.
    assert_eq!(refs.len(), 9, "{refs:?}");
    assert_eq!(*results[3], json!([range_at(HELPER, 0, 16, 22)]));
}
