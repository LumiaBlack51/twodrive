//! A separate DAV endpoint changes the source after PROPFIND, immediately
//! before it evaluates the actual mutation. Body and path are server state.
use reqwest::blocking::Client;
use std::{sync::Arc, thread, time::Duration};
use tiny_http::{Response, Server};
use twodrive_dev::{provider::Backend, readonly_mount::Bridge, webdav::WebDavBackend};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Change {
    None,
    BeforeLookup,
    BeforeMutation,
}

#[derive(Debug)]
struct Resource {
    path: Option<&'static str>,
    body: &'static str,
    attempts: Vec<Option<String>>,
}

const SOURCE: &str = "/parent/file.txt";
const TARGET: &str = "/parent/moved.txt";

fn exercise(
    method: &'static str,
    change: Change,
    initial_tag: &'static str,
) -> (u16, String, Resource) {
    let server = Arc::new(Server::http("127.0.0.1:0").unwrap());
    let url = format!("http://{}", server.server_addr());
    let endpoint = server.clone();
    let worker = thread::spawn(move || {
        let mut file = Resource {
            path: Some(SOURCE),
            body: "old",
            attempts: vec![],
        };
        let mut tag = initial_tag;
        let mut seen = false;
        while let Ok(Some(req)) = endpoint.recv_timeout(Duration::from_secs(20)) {
            let verb = req.method().as_str();
            let header = |name| {
                req.headers()
                    .iter()
                    .find(|h| h.field.equiv(name))
                    .map(|h| h.value.to_string())
            };
            let response = if verb == "PROPFIND" {
                if Some(req.url()) == file.path {
                    if seen && change == Change::BeforeLookup {
                        file.body = "new";
                        tag = "\"v2\"";
                    }
                    seen = true;
                    Response::from_string(format!(
                        r#"<multistatus xmlns="DAV:"><response><href>{}</href><propstat>
                        <prop><resourcetype/><getcontentlength>3</getcontentlength>
                        <getetag>{tag}</getetag></prop><status>HTTP/1.1 200 OK</status>
                        </propstat></response></multistatus>"#,
                        req.url()
                    ))
                    .with_status_code(207)
                } else {
                    Response::from_string("").with_status_code(404)
                }
            } else {
                assert_eq!(req.url(), SOURCE);
                assert_eq!(verb, method);
                if method == "MOVE" {
                    assert_eq!(header("Overwrite").as_deref(), Some("F"));
                    assert!(header("Destination").unwrap().ends_with(TARGET));
                }
                if change == Change::BeforeMutation {
                    file.body = "new";
                    tag = "\"v2\"";
                }
                let condition = header("If-Match");
                file.attempts.push(condition.clone());
                if condition.as_deref().is_some_and(|v| v != tag) {
                    Response::from_string("").with_status_code(412)
                } else {
                    file.path = (method == "MOVE").then_some(TARGET);
                    Response::from_string("").with_status_code(204)
                }
            };
            req.respond(response).unwrap();
        }
        file
    });
    let dir = tempfile::tempdir().unwrap();
    let bridge = Bridge::start_writable(
        Backend::new(WebDavBackend::new(&url, None, true).unwrap()),
        dir.path(),
        &dir.path().join("recovery"),
    )
    .unwrap();
    let c = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap();
    let source = format!("http://{}{SOURCE}", bridge.address);
    assert_eq!(
        c.head(&source)
            .bearer_auth(&bridge.token)
            .send()
            .unwrap()
            .status(),
        200
    );
    let response = c
        .request(method.parse().unwrap(), source)
        .bearer_auth(&bridge.token)
        .header("Destination", format!("http://{}{TARGET}", bridge.address))
        .send()
        .unwrap();
    server.unblock();
    (
        response.status().as_u16(),
        response.text().unwrap(),
        worker.join().unwrap(),
    )
}

#[test]
fn delete_checks_the_source_version_at_commit() {
    verify_mutation("DELETE");
}

#[test]
fn move_checks_the_source_version_at_commit() {
    verify_mutation("MOVE");
}

fn verify_mutation(method: &'static str) {
    for change in [Change::BeforeMutation, Change::BeforeLookup, Change::None] {
        let (status, _, file) = exercise(method, change, "\"v1\"");
        if change == Change::None {
            assert_eq!(status, 204);
            assert_eq!(file.path, (method == "MOVE").then_some(TARGET));
            assert_eq!(file.body, "old");
        } else {
            assert_eq!(file.path, Some(SOURCE), "{change:?}: {file:?}");
            assert_eq!(file.body, "new");
            assert_eq!(status, 409);
        }
        if change == Change::BeforeLookup {
            assert!(file.attempts.is_empty());
        } else {
            assert_eq!(file.attempts, [Some("\"v1\"".into())]);
        }
    }
}

#[test]
fn missing_or_weak_versions_never_authorize_a_mutation() {
    for method in ["DELETE", "MOVE"] {
        for tag in ["", "W/\"v1\"", "\"v1\", \"v2\""] {
            let (status, message, file) = exercise(method, Change::None, tag);
            assert!(file.attempts.is_empty(), "{method} {tag}: {file:?}");
            assert_eq!(file.path, Some(SOURCE));
            assert_eq!(status, 409);
            assert!(message.contains("ETag"));
        }
    }
}
