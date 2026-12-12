use super::*;
use serde_json::json;
use std::io::Cursor;
use tiny_http::{Response, Server};

const A: &str = "https://graph.microsoft.com/v1.0/me/drive/root/delta?token=PRIVATE_A";
const B: &str = "https://graph.microsoft.com/v1.0/me/drive/root/delta?token=PRIVATE_B";
const C: &str = "https://graph.microsoft.com/v1.0/me/drive/root/delta?token=PRIVATE_C";

// Use the real blocking Graph client. An independent HTTP cap prevents a
// regression from leaving a test in a successful-response loop.
fn serve<T>(
    mut reply: impl FnMut(usize) -> Response<Cursor<Vec<u8>>> + Send,
    run: impl FnOnce(&GraphBackend) -> T,
) -> (T, Vec<String>) {
    let server = Server::http("127.0.0.1:0").unwrap();
    let mut graph = browse::tests::backend(&server);
    graph.client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let result = std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            let mut requests = Vec::new();
            while let Some(req) = server.recv_timeout(Duration::from_secs(5)).unwrap() {
                let header = req.headers().iter().find(|h| h.field.equiv("Range"));
                requests.push(header.map_or_else(|| req.url().to_owned(), |h| h.value.to_string()));
                if requests.len() > 8 {
                    req.respond(Response::empty(400)).unwrap();
                    break;
                }
                req.respond(reply(requests.len() - 1)).unwrap();
            }
            requests
        });
        let result = run(&graph);
        server.unblock();
        (result, worker.join().unwrap())
    });
    let root = graph.upload_sessions_path.parent().unwrap().to_owned();
    drop(graph);
    fs::remove_dir_all(root).unwrap();
    result
}

fn partial(body: &[u8], spec: &str) -> Response<Cursor<Vec<u8>>> {
    Response::from_data(body)
        .with_status_code(206)
        .with_header(tiny_http::Header::from_bytes("Content-Range", spec).unwrap())
}

#[test]
fn a_duplicate_prefix_must_not_complete_a_same_length_file() {
    for second in [
        Some("bytes 0-1/4"),
        Some("bytes 2-3/8"),
        Some("bytes 2-2/4"),
        None,
    ] {
        let mut bytes = Vec::new();
        let (result, requests) = serve(
            |i| {
                if i == 0 {
                    partial(b"ab", "bytes 0-1/4")
                } else if let Some(spec) = second {
                    partial(b"ab", spec)
                } else {
                    Response::from_data(b"ab".to_vec())
                }
            },
            |graph| graph.download_sized_to("PRIVATE_ID", 4, &mut bytes, &mut |_| Ok(())),
        );
        assert_eq!(requests, ["bytes=0-3", "bytes=2-3"]);
        assert!(result.is_err(), "{bytes:?} accepted with {second:?}");
        assert_eq!(bytes, b"ab");
    }
}

#[test]
fn an_ignored_initial_range_may_return_the_entire_file() {
    let mut bytes = Vec::new();
    let (result, requests) = serve(
        |_| Response::from_data(b"abcd".to_vec()),
        |graph| graph.download_sized_to("PRIVATE_ID", 4, &mut bytes, &mut |_| Ok(())),
    );
    assert_eq!(requests, ["bytes=0-3"]);
    assert_eq!(result.unwrap(), 4);
    assert_eq!(bytes, b"abcd");
}

fn range(parts: &[&[u8]], size: u64) -> (anyhow::Result<u64>, Vec<u8>, Vec<String>) {
    let mut bytes = Vec::new();
    let (result, requests) = serve(
        |i| {
            let offset = parts.iter().take(i).map(|chunk| chunk.len()).sum::<usize>();
            let Some(body) = parts.get(i) else {
                return partial(b"", &format!("bytes {offset}-{}/{size}", size - 1));
            };
            let end = offset + body.len() - 1;
            partial(body, &format!("bytes {offset}-{end}/{size}"))
        },
        |graph| graph.download_sized_to("PRIVATE_ID", size, &mut bytes, &mut |_| Ok(())),
    );
    (result, bytes, requests)
}

fn empty_response(prefix: &[&[u8]], expected: &[&str], bytes: &[u8]) {
    let (result, written, requests) = range(prefix, 4);
    assert_eq!(written, bytes);
    assert_eq!(requests, expected);
    let err = result.unwrap_err();
    assert_eq!(err.to_string(), "download_range_no_progress");
    assert!(!format!("{err:?}").contains("PRIVATE"));
}

#[test]
fn empty_initial_response_stops_at_offset_zero() {
    empty_response(&[], &["bytes=0-3"], b"");
}

#[test]
fn empty_response_after_short_range_stops_at_new_offset() {
    empty_response(&[b"ab"], &["bytes=0-3", "bytes=2-3"], b"ab");
}

#[test]
fn short_ranges_continue_and_empty_files_do_not_request_content() {
    let (result, written, requests) = range(&[b"ab", b"cd"], 4);
    assert_eq!(result.unwrap(), 4);
    assert_eq!(written, b"abcd");
    assert_eq!(requests, ["bytes=0-3", "bytes=2-3"]);
    let (result, written, requests) = range(&[], 0);
    assert_eq!(result.unwrap(), 0);
    assert!(written.is_empty() && requests.is_empty());
}

#[test]
fn cancellation_precedes_the_next_request() {
    for cancel_at in [0, 2] {
        let mut written = Vec::new();
        let (result, requests) = serve(
            |_| partial(b"ab", "bytes 0-1/4"),
            |graph| {
                graph.download_sized_to("PRIVATE_ID", 4, &mut written, &mut |done| {
                    anyhow::ensure!(done < cancel_at, "cancelled");
                    Ok(())
                })
            },
        );
        assert_eq!(result.unwrap_err().to_string(), "cancelled");
        assert_eq!(requests.len(), usize::from(cancel_at > 0));
        assert_eq!(written.len() as u64, cancel_at);
    }
}

fn page(next: Option<&str>) -> Response<Cursor<Vec<u8>>> {
    let mut body = json!({"value":[{"id":"1","name":"one"},{"id":"2","name":"two"},
        {"id":"3","name":"three"},{"id":"4","name":"four"}]});
    if let Some(next) = next {
        body["@odata.nextLink"] = next.into();
    } else {
        body["@odata.deltaLink"] =
            "https://graph.microsoft.com/v1.0/me/drive/root/delta?token=end".into();
    }
    Response::from_string(body.to_string())
}

fn reject_cycle(links: &[&str]) {
    let (result, requests) = serve(
        |i| page(Some(links[i % links.len()])),
        |graph| graph.list_delta(Some(A)),
    );
    assert_eq!(requests.len(), links.len());
    let err = result.unwrap_err();
    assert_eq!(err.to_string(), "delta_continuation_loop");
    assert!(!format!("{err:?}").contains("PRIVATE"));
}

#[test]
fn delta_self_loop_does_not_repeat_a_page() {
    reject_cycle(&[A]);
}

#[test]
fn delta_cycle_back_to_the_initial_cursor_is_rejected() {
    reject_cycle(&[B, A]);
}

#[test]
fn delta_distinct_pages_return_all_entries_and_final_cursor() {
    let (result, requests) = serve(
        |i| page([B, C].get(i).copied()),
        |graph| graph.list_delta(Some(A)),
    );
    let batch = result.unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(batch.entries.len(), 12);
    assert!(batch.delta_link.unwrap().ends_with("token=end"));
}

#[test]
fn delta_stops_between_pages_and_before_retrying() {
    use std::sync::atomic::{AtomicBool, Ordering};
    for retry in [false, true] {
        let stop = AtomicBool::new(false);
        let (result, requests) = serve(
            |_| {
                stop.store(true, Ordering::Relaxed);
                if retry {
                    Response::from_data(Vec::<u8>::new()).with_status_code(503)
                } else {
                    page(Some(B))
                }
            },
            |graph| {
                graph.list_delta_checked(Some(A), &mut || {
                    anyhow::ensure!(!stop.load(Ordering::Relaxed), "cancelled");
                    Ok(())
                })
            },
        );
        assert_eq!(result.unwrap_err().to_string(), "cancelled");
        assert_eq!(requests.len(), 1);
    }
}

#[test]
fn delta_checks_page_item_and_response_limits_without_returning_a_partial_batch() {
    let page_size = page(Some(B)).data_length().unwrap() as u64;
    let exact = DeltaLimits {
        pages: 3,
        items: 12,
        page_bytes: page_size.max(page(None).data_length().unwrap() as u64),
        total_bytes: 2 * page_size + page(None).data_length().unwrap() as u64,
    };
    let run = |limits| {
        serve(
            |i| page([B, C].get(i).copied()),
            |graph| graph.list_delta_bounded(Some(A), limits, &mut || Ok(())),
        )
    };
    assert_eq!(run(exact).0.unwrap().entries.len(), 12);
    for (limits, reason, count) in [
        (DeltaLimits { pages: 2, ..exact }, "delta_page_limit", 2),
        (DeltaLimits { items: 7, ..exact }, "delta_item_limit", 2),
        (
            DeltaLimits {
                page_bytes: page_size - 1,
                ..exact
            },
            "delta_response_too_large",
            1,
        ),
        (
            DeltaLimits {
                total_bytes: 2 * page_size - 1,
                ..exact
            },
            "delta_response_too_large",
            2,
        ),
    ] {
        let (result, requests) = run(limits);
        let err = result.unwrap_err();
        assert_eq!(requests.len(), count);
        assert_eq!(err.to_string(), reason);
        assert!(!format!("{err:?}").contains("PRIVATE"));
    }
}

#[test]
fn delta_rejects_bad_continuations_and_malformed_pages_without_disclosing_urls() {
    for body in [
        json!({"value":[], "@odata.nextLink":"https://invalid.test/PRIVATE"}).to_string(),
        json!({"value":[], "@odata.deltaLink":"https://invalid.test/PRIVATE"}).to_string(),
        r#"{"value":"PRIVATE"}"#.to_string(),
        json!({"value":[]}).to_string(),
    ] {
        let (result, requests) = serve(
            |_| Response::from_string(body.clone()),
            |graph| graph.list_delta(Some(A)),
        );
        assert_eq!(requests.len(), 1);
        assert!(!format!("{:?}", result.unwrap_err()).contains("PRIVATE"));
    }
}

#[test]
fn invalid_range_headers_take_precedence_over_an_empty_body() {
    for spec in ["bytes 2-3/4", "bytes 0-3/8", "bytes 0-4/4", "bad"] {
        let mut bytes = Vec::new();
        let (result, requests) = serve(
            |_| partial(b"", spec),
            |graph| graph.download_sized_to("PRIVATE_ID", 4, &mut bytes, &mut |_| Ok(())),
        );
        assert_eq!(requests, ["bytes=0-3"]);
        assert_eq!(result.unwrap_err().to_string(), "invalid_content_range");
        assert!(bytes.is_empty());
    }
}

#[test]
fn invalid_range_is_rejected_while_body_is_still_withheld() {
    use std::io::BufRead;
    use std::sync::mpsc;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let server = Server::http("127.0.0.1:0").unwrap();
    let mut graph = browse::tests::backend(&server);
    graph.test_endpoint = Some(format!("http://{}", listener.local_addr().unwrap()));
    graph.client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let (done, wait) = mpsc::channel();
    std::thread::scope(|scope| {
        let client = scope.spawn(|| {
            let result = graph.download_sized_to("PRIVATE_ID", 4, &mut Vec::new(), &mut |_| Ok(()));
            let _ = done.send(result.map_err(|e| e.to_string()));
        });
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut socket = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("test connection failed: {e}"),
            }
        };
        socket.set_nonblocking(false).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        for line in std::io::BufReader::new(&socket).lines() {
            if line.unwrap().is_empty() {
                break;
            }
        }
        socket.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 2-3/4\r\nContent-Length: 2\r\nConnection: close\r\n\r\n").unwrap();
        let result = wait.recv_timeout(Duration::from_secs(3));
        drop(socket);
        client.join().unwrap();
        assert_eq!(result, Ok(Err("invalid_content_range".into())));
    });
    let root = graph.upload_sessions_path.parent().unwrap().to_owned();
    drop(graph);
    fs::remove_dir_all(root).unwrap();
}
