//! Python servers in a writer's folder that answer one connection after the other.
//!
//! A product that holds a connection open, as every browser and crawler does, keeps such a server from all others, and
//! then looks as if it were stuck itself. Seen live: five tasks in a row looked for the fault in a crawler that waited
//! for the stand-in of its test.

use std::collections::BTreeMap;

/// The classes of Python's library that do so. Others end with their names and are not meant.
const ONE_BY_ONE: [&str; 2] = ["HTTPServer", "TCPServer"];
/// What answers side by side, also as a class of the file's own.
const SIDE_BY_SIDE: &str = "ThreadingMixIn";

/// Whether `line` makes a server that answers one connection after the other, or a class of such servers. Seen live:
/// a file's own class, made only to take a port again at once, was as slow, and nobody was told.
fn makes_one(line: &str) -> bool {
    let line = line.trim_start();
    let class = line.starts_with("class ");
    ONE_BY_ONE.iter().any(|name| {
        line.match_indices(name).any(|(at, _)| {
            let before = line.get(..at).and_then(|before| before.chars().next_back());
            let after = line.get(at + name.len()..).unwrap_or_default().trim_start();
            let whole = !before.is_some_and(|c| c.is_alphanumeric() || c == '_');
            whole && (after.starts_with('(') || class && after.starts_with([')', ',']))
        })
    })
}

/// Whether `text` starts a server that answers one connection after the other.
fn waits(text: &str) -> bool {
    !text.contains(SIDE_BY_SIDE) && text.lines().any(makes_one)
}

/// What the writer of `files` is told of such servers. It is no fault that has to be mended: some hold what only one
/// thread may use, such as an open database.
pub(super) fn told(files: &BTreeMap<String, String>) -> String {
    let python = files.iter().filter(|(name, _)| name.ends_with(".py"));
    let found: Vec<String> = python.filter(|(_, text)| waits(text)).map(|(name, _)| format!("`{name}`")).collect();
    if found.is_empty() {
        return String::new();
    }
    format!(
        "\n\nNote: `HTTPServer` and `TCPServer` answer one connection after the other (in {}). While the product holds one \
         open, as a browser or a crawler does, every other one waits, and the product looks stuck. \
         `ThreadingHTTPServer` and `ThreadingTCPServer` answer them side by side.",
        found.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_that_keeps_others_waiting_is_named() {
        let files = |text: &str| BTreeMap::from([("stand-ins/site.py".to_owned(), text.to_owned())]);
        for one in [
            "HTTPServer((\"127.0.0.1\", 80), Site).serve_forever()",
            "http.server.HTTPServer (at, Site)",
            "from http.server import HTTPServer, ThreadingHTTPServer\nHTTPServer(at, Site)",
            "class Again(HTTPServer):\n    allow_reuse_address = True\nAgain(at, Site)",
            "class Again(socketserver.TCPServer):\n    pass\nwith Again(at, Site) as server:\n    pass",
            "class Again(http.server.HTTPServer, Named): pass",
        ] {
            assert!(told(&files(one)).contains("(in `stand-ins/site.py`)"), "{one}");
        }
        for other in [
            "ThreadingHTTPServer(at, Site)",
            "from http.server import HTTPServer\nprint('é HTTPServer')",
            "from http.server import (HTTPServer, ThreadingHTTPServer)\nThreadingHTTPServer(at, Site)",
            "class Again(ThreadingHTTPServer): pass\nclass Mail(socketserver.ThreadingTCPServer): pass",
            "class HTTPServerTest: pass",
            "class Server(ThreadingMixIn, HTTPServer): pass\nServer(at, Site)",
            "",
        ] {
            assert_eq!(told(&files(other)), "", "{other}");
        }
        assert_eq!(told(&BTreeMap::from([("notes.md".to_owned(), "HTTPServer(at)".to_owned())])), "");
    }
}
