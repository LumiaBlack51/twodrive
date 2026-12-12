use super::http::{parse_retry_after_seconds, retry_request_checked};
use super::model::{GraphDeltaResponse, GraphDriveItem};
use super::paths::{encode_graph_path, graph_parent_lookup_url, validate_graph_file_path};
use super::upload::{
    PersistedUploadSession, UPLOAD_FRAGMENT_SIZE, UploadSessionStore, query_upload_offset,
    shared_upload_session_store, simple_upload_url, upload_session_create_url, upload_session_file,
    upload_session_request_body, uses_upload_session,
};
use crate::MockBackend;
use reqwest::blocking::Client;
use std::fs::{self};
#[cfg(test)]
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::time::Duration;
use tiny_http::{Response, Server};
use twodrive_core::now_unix;

use super::*;
use std::sync::mpsc;
use std::thread;
use tiny_http::{Header, StatusCode};

#[test]
fn delta_accepts_negative_folder_sizes_without_corrupting_file_sizes() {
    let page: GraphDeltaResponse = serde_json::from_value(serde_json::json!({
        "value": [
            {"id":"folder", "name":"moving", "folder":{}, "size":-11644867},
            {"id":"paper", "name":"paper.pdf", "size":744541},
            {"id":"deleted", "deleted":{}, "size":-3116084}
        ],
        "@odata.deltaLink":"next-delta"
    }))
    .unwrap();
    let mut items = page.value.into_iter();
    let folder = items.next().unwrap().into_metadata().unwrap();
    assert!(folder.is_dir);
    assert_eq!(folder.size, 0);
    assert_eq!(items.next().unwrap().into_metadata().unwrap().size, 744541);
    assert!(items.next().unwrap().deleted.is_some());
    for at_path in [false, true] {
        let item: GraphDriveItem = serde_json::from_value(serde_json::json!({
            "id":"invalid", "name":"invalid.pdf", "size":-1
        }))
        .unwrap();
        assert!(
            if at_path {
                item.into_metadata_at_path("/invalid.pdf")
            } else {
                item.into_metadata()
            }
            .is_none()
        );
    }
}

#[test]
fn unsupported_graph_names_fail_before_network_io() {
    assert!(validate_graph_file_path("/survey/From Tiny: A Survey.pdf").is_err());
    assert!(validate_graph_file_path("/survey/From Tiny： A Survey.pdf").is_ok());
    assert!(validate_graph_file_path("/survey/literal%3a.pdf").is_ok());
}

#[test]
fn invalid_rename_and_folder_names_are_rejected_before_authentication_or_network() {
    use twodrive_core::{AppPaths, TokenData, TokenStore};
    let root = std::env::temp_dir().join(format!(
        "td-name-preflight-{}-{}",
        std::process::id(),
        rand::random::<u64>()
    ));
    let paths = AppPaths {
        config_dir: root.clone(),
        config_path: root.join("config.toml"),
        data_dir: root.clone(),
        cache_dir: root.join("cache"),
        db_path: root.join("db"),
        mount_dir: root.join("mount"),
        token_path: root.join("tokens.json"),
    };
    TokenStore::new(&paths.token_path)
        .save(&TokenData {
            access_token: "synthetic-expired".into(),
            refresh_token: None,
            expires_at_unix: 0,
        })
        .unwrap();
    let graph = GraphBackend::from_paths(&paths).unwrap();
    for path in [
        "/Draft: proposal.docx",
        "/folder?/proposal.docx",
        "/bad*/file",
        "/bad|name",
        "/bad\u{0001}name",
    ] {
        for error in [
            graph.rename("synthetic-id", path).unwrap_err(),
            graph.create_folder(path).unwrap_err(),
        ] {
            assert!(
                error.to_string().contains("unsupported OneDrive file name"),
                "{error}"
            );
        }
    }
    for path in ["/Draft： proposal.docx", "/literal%3a.docx", "/valid.docx"] {
        assert!(
            graph
                .rename("synthetic-id", path)
                .unwrap_err()
                .to_string()
                .contains("access token expired")
        );
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn graph_move_resolves_the_parent_item_instead_of_sending_a_path() {
    assert_eq!(
        graph_parent_lookup_url("/"),
        "https://graph.microsoft.com/v1.0/me/drive/root"
    );
    assert_eq!(
        graph_parent_lookup_url("/Course Work/Week #1"),
        "https://graph.microsoft.com/v1.0/me/drive/root:/Course%20Work/Week%20%231"
    );
}

#[test]
fn graph_paths_encode_each_segment_without_encoding_separators() {
    assert_eq!(
        encode_graph_path("/资料/notes & tasks.txt"),
        "%E8%B5%84%E6%96%99/notes%20%26%20tasks.txt"
    );
}

#[test]
fn mock_upload_with_matching_etag_replaces_existing_file() {
    let backend = MockBackend::new();
    let uploaded = backend
        .upload_with_etag(
            "/README-cloud.txt",
            b"new content".to_vec(),
            Some("etag-file-readme"),
        )
        .unwrap();

    assert_eq!(uploaded.path, "/README-cloud.txt");
    assert_eq!(
        backend.download(&uploaded.remote_id).unwrap(),
        b"new content".to_vec()
    );
}

#[test]
fn mock_upload_with_stale_etag_fails_precondition() {
    let backend = MockBackend::new();
    let error = backend
        .upload_with_etag(
            "/README-cloud.txt",
            b"stale content".to_vec(),
            Some("etag-from-an-old-generation"),
        )
        .unwrap_err()
        .to_string();

    assert!(error.contains("HTTP 412"));
}

#[test]
fn retry_after_seconds_are_not_shortened() {
    assert_eq!(parse_retry_after_seconds("2"), Some(Duration::from_secs(2)));
    assert_eq!(
        parse_retry_after_seconds("120"),
        Some(Duration::from_secs(120))
    );
    assert_eq!(parse_retry_after_seconds("not-a-number"), None);
}

#[test]
fn large_files_use_graph_upload_sessions_with_valid_fragment_sizes() {
    assert!(!uses_upload_session(10 * 1024 * 1024));
    assert!(uses_upload_session(10 * 1024 * 1024 + 1));
}

#[test]
fn new_upload_session_uses_parent_item_id_and_encoded_file_name() {
    assert_eq!(
        upload_session_create_url(None, Some("parent-id"), "JFLAP notes #1.jar").unwrap(),
        "https://graph.microsoft.com/v1.0/me/drive/items/parent-id:/JFLAP%20notes%20%231.jar:/createUploadSession"
    );
    assert!(upload_session_create_url(None, None, "large.bin").is_err());
}

#[test]
fn simple_upload_keeps_cloud_identity_after_local_rename() {
    assert_eq!(
        simple_upload_url("/renamed note.md", Some("original-id")),
        "https://graph.microsoft.com/v1.0/me/drive/items/original-id/content"
    );
    assert_eq!(
        simple_upload_url("/new note.md", None),
        "https://graph.microsoft.com/v1.0/me/drive/root:/new%20note.md:/content"
    );
}

#[test]
fn existing_upload_session_uses_remote_item_id() {
    assert_eq!(
        upload_session_create_url(Some("remote-id"), None, "ignored.bin").unwrap(),
        "https://graph.microsoft.com/v1.0/me/drive/items/remote-id/createUploadSession"
    );
}

#[test]
fn upload_session_body_uses_graph_compatible_minimal_properties() {
    assert_eq!(
        upload_session_request_body(false),
        serde_json::json!({
            "item": {
                "@microsoft.graph.conflictBehavior": "replace"
            }
        })
    );
}

#[test]
fn cancellation_interrupts_retry_backoff() {
    let server = Server::http("127.0.0.1:0").unwrap();
    let url = format!("http://{}/download", server.server_addr());
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let signal = Arc::clone(&cancel);
    let worker = thread::spawn(move || {
        let response = Response::from_string("retry later")
            .with_status_code(503)
            .with_header(tiny_http::Header::from_bytes("Retry-After", "30").unwrap());
        server.recv().unwrap().respond(response).unwrap();
        signal.store(true, std::sync::atomic::Ordering::Relaxed);
    });
    let start = std::time::Instant::now();
    let result = retry_request_checked(|| Client::new().get(&url), &mut || {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            anyhow::bail!("cancelled");
        }
        Ok(())
    });
    assert!(result.is_err());
    assert!(start.elapsed() < Duration::from_secs(2));
    worker.join().unwrap();
}

#[test]
fn upload_session_status_distinguishes_expiry_from_temporary_failure() {
    for (status, body, expected) in [
        (
            200,
            r#"{"nextExpectedRanges":["327680-"]}"#,
            Some(Some(327680)),
        ),
        (404, "expired", Some(None)),
        (410, "expired", Some(None)),
        (503, "temporarily unavailable", None),
        (429, "throttled", None),
    ] {
        let server = Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}/session", server.server_addr());
        let worker = thread::spawn(move || {
            server
                .recv()
                .unwrap()
                .respond(Response::from_string(body).with_status_code(status))
                .unwrap();
        });
        assert_eq!(query_upload_offset(&Client::new(), &url).ok(), expected);
        worker.join().unwrap();
    }
}

#[test]
fn upload_session_sends_sequential_ranges_and_finishes_with_metadata() {
    let server = Server::http("127.0.0.1:0").unwrap();
    let upload_url = format!("http://{}/upload", server.server_addr());
    let (range_tx, range_rx) = mpsc::channel();
    let server_thread = thread::spawn(move || {
        for index in 0..2 {
            let mut request = server.recv().unwrap();
            let range = request
                .headers()
                .iter()
                .find(|header| header.field.equiv("Content-Range"))
                .map(|header| header.value.as_str().to_string())
                .unwrap();
            std::io::copy(request.as_reader(), &mut std::io::sink()).unwrap();
            range_tx.send(range).unwrap();

            let response = if index == 0 {
                Response::from_string(format!(
                    r#"{{"nextExpectedRanges":["{}-"]}}"#,
                    UPLOAD_FRAGMENT_SIZE
                ))
                .with_status_code(StatusCode(202))
            } else {
                Response::from_string(format!(
                    r#"{{"id":"large-id","name":"large.bin","size":{},"eTag":"large-etag"}}"#,
                    UPLOAD_FRAGMENT_SIZE + 3
                ))
                .with_status_code(StatusCode(201))
            }
            .with_header(Header::from_bytes("Content-Type", "application/json").unwrap());
            request.respond(response).unwrap();
        }
    });

    let source_path = std::env::temp_dir().join(format!(
        "twodrive-upload-session-{}-{}.bin",
        std::process::id(),
        now_unix()
    ));
    let source = fs::File::create(&source_path).unwrap();
    source.set_len(UPLOAD_FRAGMENT_SIZE as u64 + 3).unwrap();
    drop(source);
    let mut progress = Vec::new();
    let mut reader = fs::File::open(&source_path).unwrap();
    let contents = super::upload::UploadContents::inspect(&mut reader).unwrap();
    let uploaded = upload_session_file(
        &Client::new(),
        &upload_url,
        "/large.bin",
        &mut reader,
        &contents,
        0,
        &mut |done, total| {
            progress.push((done, total));
            Ok(())
        },
    )
    .unwrap();

    server_thread.join().unwrap();
    fs::remove_file(source_path).unwrap();
    assert_eq!(
        range_rx.into_iter().collect::<Vec<_>>(),
        vec![
            format!(
                "bytes 0-{}/{}",
                UPLOAD_FRAGMENT_SIZE - 1,
                UPLOAD_FRAGMENT_SIZE + 3
            ),
            format!(
                "bytes {}-{}/{}",
                UPLOAD_FRAGMENT_SIZE,
                UPLOAD_FRAGMENT_SIZE + 2,
                UPLOAD_FRAGMENT_SIZE + 3
            ),
        ]
    );
    assert_eq!(uploaded.remote_id, "large-id");
    assert_eq!(uploaded.path, "/large.bin");
    assert_eq!(
        progress.last(),
        Some(&(
            UPLOAD_FRAGMENT_SIZE as u64 + 3,
            UPLOAD_FRAGMENT_SIZE as u64 + 3
        ))
    );
}

#[test]
fn upload_session_resumes_from_a_persisted_offset() {
    let server = Server::http("127.0.0.1:0").unwrap();
    let upload_url = format!("http://{}/upload", server.server_addr());
    let (range_tx, range_rx) = mpsc::channel();
    let server_thread = thread::spawn(move || {
        let mut request = server.recv().unwrap();
        let range = request
            .headers()
            .iter()
            .find(|header| header.field.equiv("Content-Range"))
            .map(|header| header.value.as_str().to_string())
            .unwrap();
        std::io::copy(request.as_reader(), &mut std::io::sink()).unwrap();
        range_tx.send(range).unwrap();
        request
            .respond(
                Response::from_string(format!(
                    r#"{{"id":"resumed-id","name":"large.bin","size":{},"eTag":"etag"}}"#,
                    UPLOAD_FRAGMENT_SIZE + 3
                ))
                .with_status_code(StatusCode(201))
                .with_header(Header::from_bytes("Content-Type", "application/json").unwrap()),
            )
            .unwrap();
    });

    let source_path = std::env::temp_dir().join(format!(
        "twodrive-upload-resume-{}-{}.bin",
        std::process::id(),
        now_unix()
    ));
    let source = fs::File::create(&source_path).unwrap();
    source.set_len(UPLOAD_FRAGMENT_SIZE as u64 + 3).unwrap();
    drop(source);
    let mut reader = fs::File::open(&source_path).unwrap();
    let contents = super::upload::UploadContents::inspect(&mut reader).unwrap();
    let uploaded = upload_session_file(
        &Client::new(),
        &upload_url,
        "/large.bin",
        &mut reader,
        &contents,
        UPLOAD_FRAGMENT_SIZE as u64,
        &mut |_, _| Ok(()),
    )
    .unwrap();

    server_thread.join().unwrap();
    fs::remove_file(source_path).unwrap();
    assert_eq!(
        range_rx.recv().unwrap(),
        format!(
            "bytes {}-{}/{}",
            UPLOAD_FRAGMENT_SIZE,
            UPLOAD_FRAGMENT_SIZE + 2,
            UPLOAD_FRAGMENT_SIZE + 3
        )
    );
    assert_eq!(uploaded.remote_id, "resumed-id");
}

#[test]
fn upload_session_store_round_trips_with_private_permissions() {
    let root = std::env::temp_dir().join(format!(
        "twodrive-upload-store-{}-{}",
        std::process::id(),
        now_unix()
    ));
    fs::create_dir_all(&root).unwrap();
    let path = root.join("upload-sessions.json");
    let mut store = UploadSessionStore::default();
    store.sessions.insert(
        "/large.bin".to_string(),
        PersistedUploadSession {
            upload_url: "https://upload.example/session".to_string(),
            source_size: 42,
            create_only: false,
            content_id: Some("test-content".into()),
            remote_id: Some("remote-id".to_string()),
            if_match: Some("etag".to_string()),
        },
    );
    store.save(&path).unwrap();

    let loaded = UploadSessionStore::load(&path).unwrap();
    let session = loaded.sessions.get("/large.bin").unwrap();
    assert_eq!(session.source_size, 42);
    assert_eq!(session.remote_id.as_deref(), Some("remote-id"));
    #[cfg(unix)]
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    // A newly constructed backend must use the persisted content identity.
    let paths = AppPaths {
        config_dir: root.clone(),
        config_path: root.join("config.toml"),
        data_dir: root.clone(),
        cache_dir: root.join("cache"),
        db_path: root.join("db"),
        mount_dir: root.join("mount"),
        token_path: root.join("tokens.json"),
    };
    TokenStore::new(&paths.token_path)
        .save(&TokenData {
            access_token: "synthetic-expired".into(),
            refresh_token: None,
            expires_at_unix: 0,
        })
        .unwrap();
    let graph = GraphBackend::from_paths(&paths).unwrap();
    let matching = |graph: &GraphBackend, digest: &str| {
        graph
            .matching_upload_session("/large.bin", 42, digest, Some("remote-id"), Some("etag"))
            .unwrap()
            .is_some()
    };
    assert!(matching(&graph, "test-content"));
    let mut unbound = loaded.sessions["/large.bin"].clone();
    unbound.remote_id = None;
    unbound.if_match = None;
    let can_resume = || {
        graph
            .matching_upload_session("/new.bin", 42, "test-content", None, None)
            .unwrap()
            .is_some()
    };
    graph
        .save_upload_session("/new.bin".into(), unbound.clone())
        .unwrap();
    assert!(
        !can_resume(),
        "old replace sessions must never resume as create-only"
    );
    unbound.create_only = true;
    graph
        .save_upload_session("/new.bin".into(), unbound)
        .unwrap();
    assert!(can_resume());
    assert!(!matching(&graph, "different-equal-length-content"));
    drop(graph);
    let mut legacy: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    legacy["sessions"]["/large.bin"]
        .as_object_mut()
        .unwrap()
        .remove("content_id");
    fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
    let graph = GraphBackend::from_paths(&paths).unwrap();
    assert!(!matching(&graph, "test-content"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn upload_session_store_is_shared_for_the_same_data_path() {
    let root = std::env::temp_dir().join(format!(
        "twodrive-shared-upload-store-{}-{}",
        std::process::id(),
        now_unix()
    ));
    fs::create_dir_all(&root).unwrap();
    let path = root.join("upload-sessions.json");

    let first = shared_upload_session_store(&path).unwrap();
    let second = shared_upload_session_store(&path).unwrap();

    assert!(Arc::ptr_eq(&first, &second));
    drop(first);
    drop(second);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn changed_tail_after_first_put_never_reaches_session_commit() {
    let server = Server::http("127.0.0.1:0").unwrap();
    let url = format!("http://{}/upload", server.server_addr());
    let worker = thread::spawn(move || {
        let mut request = server
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        let mut body = Vec::new();
        request.as_reader().read_to_end(&mut body).unwrap();
        assert_eq!(body, vec![0; UPLOAD_FRAGMENT_SIZE]);
        request
            .respond(
                Response::from_string(format!(
                    r#"{{"nextExpectedRanges":["{}-"]}}"#,
                    UPLOAD_FRAGMENT_SIZE
                ))
                .with_status_code(202),
            )
            .unwrap();
        if let Some(req) = server.recv_timeout(Duration::from_secs(1)).unwrap() {
            req.respond(
                Response::from_string(
                    r#"{"id":"mixed","name":"x.pptx","size":10485763,"eTag":"mixed"}"#,
                )
                .with_status_code(201),
            )
            .unwrap();
            panic!("a mixed revision reached the server");
        }
    });
    let source = tempfile::NamedTempFile::new().unwrap();
    source
        .as_file()
        .set_len(UPLOAD_FRAGMENT_SIZE as u64 + 3)
        .unwrap();
    let mut reader = fs::File::open(source.path()).unwrap();
    let old = super::upload::UploadContents::inspect(&mut reader).unwrap();
    let result = upload_session_file(
        &Client::new(),
        &url,
        "/x.pptx",
        &mut reader,
        &old,
        0,
        &mut |done, _| {
            if done == UPLOAD_FRAGMENT_SIZE as u64 {
                fs::write(source.path(), vec![0x42; UPLOAD_FRAGMENT_SIZE + 3])?;
            }
            Ok(())
        },
    );
    worker.join().unwrap();
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("local content changed")
    );
    let new = super::upload::UploadContents::inspect(&mut reader).unwrap();
    assert_ne!(old.id, new.id);
}

#[test]
fn graph_first_creation_is_exclusive_for_both_transports() {
    let client = Client::new();
    for session in [false, true] {
        let request = |create| {
            let url = "http://127.0.0.1:1/upload";
            let builder = if session {
                client.post(url).json(&upload_session_request_body(create))
            } else {
                upload_request(&client, url, "synthetic", None, b"edit")
            };
            versioned_request(
                builder,
                create,
                (!create).then_some("known-version"),
                session,
            )
            .build()
            .unwrap()
        };
        let new = request(true);
        assert_eq!(new.headers()["If-None-Match"], "*");
        assert!(!new.headers().contains_key("If-Match"));
        let known = request(false);
        assert_eq!(known.headers()["If-Match"], "known-version");
        assert!(!known.headers().contains_key("If-None-Match"));
        assert!(known.url().query().is_none());
        if session {
            let body: serde_json::Value =
                serde_json::from_slice(new.body().unwrap().as_bytes().unwrap()).unwrap();
            assert_eq!(body["item"]["@microsoft.graph.conflictBehavior"], "fail");
        } else {
            assert!(
                new.url()
                    .query_pairs()
                    .any(|(k, v)| k == "@microsoft.graph.conflictBehavior" && v == "fail")
            );
        }
    }
}

#[test]
fn last_fragment_name_collision_is_a_typed_conflict() {
    let server = Server::http("127.0.0.1:0").unwrap();
    let url = format!("http://{}/upload", server.server_addr());
    let worker = thread::spawn(move || {
        let request = server
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        request
            .respond(
                Response::from_string(r#"{"error":{"code":"nameAlreadyExists"}}"#)
                    .with_status_code(409),
            )
            .unwrap();
    });
    let mut source = std::io::Cursor::new(b"first-create");
    let content = UploadContents::inspect(&mut source).unwrap();
    let err = upload_session_file(
        &Client::new(),
        &url,
        "/file",
        &mut source,
        &content,
        0,
        &mut |_, _| Ok(()),
    )
    .unwrap_err();
    worker.join().unwrap();
    assert!(is_conflict_error(&err));
    assert!(!is_conflict_error(
        &crate::diagnostics::RequestFailure::new(409, crate::diagnostics::RequestOperation::Graph)
            .into()
    ));
}
