//! No Apple traffic. Only cfg(test) can route validated URLs to this mock.
use super::*;
use base64::engine::general_purpose::STANDARD;
use std::sync::{Arc, Mutex};
use tiny_http::{Header, Response, Server};

#[derive(Default)]
struct Store {
    files: Vec<(Value, Vec<u8>)>,
    next: usize,
    uploaded: Vec<u8>,
    calls: Vec<String>,
    partial: bool,
    reject: bool,
}
struct Fixture {
    _tmp: tempfile::TempDir,
    state: State,
    url: String,
    store: Arc<Mutex<Store>>,
    server: Arc<Server>,
    worker: Option<thread::JoinHandle<()>>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.unblock();
        if let Some(worker) = self.worker.take() {
            worker.join().unwrap();
        }
    }
}
impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let state = State::new(temp.path().join("state")).unwrap();
        let server = Arc::new(Server::http("127.0.0.1:0").unwrap());
        let url = format!("http://{}", server.server_addr());
        let store = Arc::new(Mutex::new(Store::default()));
        let worker = {
            let server = server.clone();
            let store = store.clone();
            thread::spawn(move || {
                while let Ok(mut req) = server.recv() {
                    let path = req.url().split('?').next().unwrap().to_owned();
                    let mut data = Vec::new();
                    req.as_reader().read_to_end(&mut data).unwrap();
                    let body = serde_json::from_slice::<Value>(&data).unwrap_or(Value::Null);
                    assert!(!String::from_utf8_lossy(&data).contains("fictional password"));
                    let mut db = store.lock().unwrap();
                    db.calls.push(path.clone());
                    let cookie = req
                        .headers()
                        .iter()
                        .any(|h| h.field.equiv("Cookie") && !h.value.as_str().is_empty());
                    let mut status = 200;
                    let mut headers = Vec::new();
                    let value = match path.as_str() {
                        "/appleauth/auth/authorize/signin" | "/appleauth/auth/federate" => {
                            json!({})
                        }
                        "/appleauth/auth/signin/init" => {
                            assert_eq!(body["accountName"], "user@example.invalid");
                            assert_eq!(
                                STANDARD.decode(body["a"].as_str().unwrap()).unwrap().len(),
                                256
                            );
                            json!({"salt":STANDARD.encode([42u8;16]),"b":STANDARD.encode([11u8;256]),"iteration":20,"protocol":"s2k","c":"challenge-secret"})
                        }
                        "/appleauth/auth/signin/complete" => {
                            assert!(body["m1"].is_string() && body["m2"].is_string());
                            status = 409;
                            headers.extend([
                                ("scnt", "state-secret"),
                                ("X-Apple-ID-Session-Id", "session-secret"),
                            ]);
                            json!({"authType":"hsa2"})
                        }
                        "/appleauth/auth" => {
                            json!({"phoneNumberVerification":{"trustedPhoneNumbers":[{"id":7}]}})
                        }
                        "/appleauth/auth/verify/phone" => {
                            assert_eq!(body["phoneNumber"]["id"], 7);
                            json!({})
                        }
                        "/appleauth/auth/verify/trusteddevice/securitycode"
                        | "/appleauth/auth/verify/phone/securitycode" => {
                            if req.method().as_str() == "POST" {
                                assert!(
                                    req.headers().iter().any(|h| h.field.equiv("scnt")
                                        && h.value.as_str() == "state-secret")
                                );
                                if path.contains("/phone/") {
                                    assert_eq!(body["phoneNumber"]["id"], 7);
                                }
                                status = 409;
                                if body["securityCode"]["code"] == "123456" {
                                    headers.push(("X-Apple-Session-Token", "token-secret"));
                                }
                            }
                            json!({"message":"private-response"})
                        }
                        "/appleauth/auth/2sv/trust" => {
                            headers.push(("X-Apple-TwoSV-Trust-Token", "trust-secret"));
                            json!({})
                        }
                        "/setup/ws/1/accountLogin" | "/setup/ws/1/validate" => {
                            if path.ends_with("accountLogin") {
                                assert_eq!(body["dsWebAuthToken"], "token-secret");
                                assert_eq!(body["trustToken"], "trust-secret");
                            } else {
                                assert!(cookie);
                            }
                            headers.push((
                                "Set-Cookie",
                                "X-APPLE-WEBAUTH-USER=v=1:d=4321; Secure; HttpOnly",
                            ));
                            json!({"dsInfo":{"dsid":"4321"},"webservices":{"drivews":{"url":"https://p01-drivews.icloud.com"},"docws":{"url":"https://p01-docws.icloud.com"}}})
                        }
                        "/setup/ws/1/storageUsageInfo" => {
                            json!({"storageUsageInfo":{"totalStorageInBytes":50,"usedStorageInBytes":17}})
                        }
                        "/retrieveItemDetailsInFolders" => {
                            assert!(cookie);
                            let folder = &body[0]["drivewsid"];
                            let rows: Vec<_> = db
                                .files
                                .iter()
                                .filter(|(v, _)| v["parentId"] == *folder)
                                .map(|(v, _)| v.clone())
                                .collect();
                            json!([{"drivewsid":folder,"items":rows,"numberOfItems":rows.len()+usize::from(db.partial)}])
                        }
                        "/createFolders" => {
                            db.next += 1;
                            let item = json!({"name":body["folders"][0]["name"],"type":"FOLDER","etag":"1","parentId":body["destinationDrivewsId"],"drivewsid":format!("FOLDER::com.apple.CloudDocs::{}",db.next),"status":"OK"});
                            db.files.push((item.clone(), vec![]));
                            json!({"folders":[item]})
                        }
                        "/ws/com.apple.CloudDocs/upload/web" => {
                            db.next += 1;
                            json!([{"document_id":db.next.to_string(),"url":"https://upload.icloud-content.com/blob"}])
                        }
                        "/blob" => {
                            assert!(!cookie);
                            db.uploaded = data;
                            json!({"singleFile":{"size":db.uploaded.len(),"receipt":"ok","referenceChecksum":"ref","fileChecksum":"sum","wrappingKey":"mock"}})
                        }
                        "/ws/com.apple.CloudDocs/update/documents" => {
                            assert_eq!(body["allow_conflict"], false);
                            let id = body["document_id"].as_str().unwrap();
                            let folder = body["path"]["starting_document_id"].as_str().unwrap();
                            let data = db.uploaded.clone();
                            let item = json!({"type":"FILE","name":body["path"]["path"],"drivewsid":format!("FILE::com.apple.CloudDocs::{id}"),"etag":"1","parentId":format!("FOLDER::com.apple.CloudDocs::{folder}"),"size":data.len()});
                            db.files.push((item, data));
                            json!({"results":[{"document":{"document_id":id}}]})
                        }
                        "/ws/com.apple.CloudDocs/download/by_id" => {
                            let id = req.url().split('=').next_back().unwrap();
                            json!({"document_id":id,"data_token":{"url":format!("https://download.icloud-content.com/file/{id}")}})
                        }
                        _ if path.starts_with("/file/") => {
                            assert!(!cookie);
                            let id = format!("FILE::com.apple.CloudDocs::{}", &path[6..]);
                            let file = db.files.iter().find(|(v, _)| v["drivewsid"] == id).unwrap();
                            req.respond(Response::from_data(file.1.clone())).unwrap();
                            continue;
                        }
                        "/moveItemsToTrash" | "/renameItems" | "/moveItems" => {
                            let item = &body["items"][0];
                            let index = db
                                .files
                                .iter()
                                .position(|(r, _)| r["drivewsid"] == item["drivewsid"])
                                .unwrap();
                            if db.reject || db.files[index].0["etag"] != item["etag"] {
                                json!({"items":[{"status":"ETAG_CONFLICT"}]})
                            } else {
                                match path.as_str() {
                                    "/renameItems" => {
                                        db.files[index].0["name"] = item["name"].clone()
                                    }
                                    "/moveItems" => {
                                        db.files[index].0["parentId"] =
                                            body["destinationDrivewsId"].clone()
                                    }
                                    _ => {
                                        db.files.remove(index);
                                    }
                                }
                                json!({"items":[{"status":"OK","drivewsid":item["drivewsid"]}]})
                            }
                        }
                        _ => panic!("unexpected request {path}"),
                    };
                    let mut response =
                        Response::from_string(value.to_string()).with_status_code(status);
                    for (k, v) in headers {
                        response.add_header(Header::from_bytes(k, v).unwrap())
                    }
                    req.respond(response).unwrap();
                }
            })
        };
        Self {
            _tmp: temp,
            state,
            url,
            store,
            server,
            worker: Some(worker),
        }
    }
    fn http(&self) -> Http {
        let mut http = Http::new("direct").unwrap();
        http.test_server = Some(self.url.clone());
        http
    }
    fn auth(&self, action: &str, args: Value) -> anyhow::Result<Value> {
        auth::run(
            &self.state,
            action,
            &args,
            &AtomicBool::new(false),
            |route| {
                assert_eq!(route, "direct");
                Ok(self.http())
            },
        )
    }
    fn start(&self) -> Value {
        self.auth("configure",json!({"apple_id":"USER@example.invalid","password":"fictional password","network_route":"direct"})).unwrap()
    }
    fn login(&self) {
        let start = self.start();
        self.auth(
            "auth_reply",
            json!({"attempt":start["auth"]["attempt"],"answer":"123456"}),
        )
        .unwrap();
    }
    fn connect(&self) -> ICloudDrive {
        ICloudDrive::connect_with(self.state.clone(), self.http(), &AtomicBool::new(false))
            .unwrap()
            .with_writable(true)
    }
}
#[test]
fn device_sms_one_time_attempts_and_failed_reauth_preserve_last_good_session() {
    let f = Fixture::new();
    let question = f.start();
    assert!(!question.to_string().contains("-secret"));
    let old = json!({"attempt":question["auth"]["attempt"],"answer":"sms"});
    let sms = f.auth("auth_reply", old.clone()).unwrap();
    assert_ne!(sms["auth"]["attempt"], question["auth"]["attempt"]);
    assert!(f.auth("auth_reply", old).is_err());
    let args = json!({"attempt":sms["auth"]["attempt"],"answer":"123456","network_route":"system"});
    assert_eq!(
        f.auth("auth_reply", args.clone()).unwrap()["authenticated"],
        true
    );
    assert!(f.auth("auth_reply", args).is_err());
    let saved = fs::read(f.state.dir.join(MANIFEST)).unwrap();
    let text = String::from_utf8_lossy(&saved);
    for secret in [
        "-secret",
        "fictional password",
        "user@example.invalid",
        "123456",
        "WEBAUTH",
    ] {
        assert!(!text.contains(secret));
    }
    let challenge = f.start();
    let err = f
        .auth(
            "auth_reply",
            json!({"attempt":challenge["auth"]["attempt"],"answer":"333333"}),
        )
        .unwrap_err();
    assert!(!err.to_string().contains("private-response"));
    let challenge = f.start();
    f.auth(
        "auth_cancel",
        json!({"attempt":challenge["auth"]["attempt"]}),
    )
    .unwrap();
    f.store.lock().unwrap().partial = true;
    let challenge = f.start();
    assert!(
        f.auth(
            "auth_reply",
            json!({"attempt":challenge["auth"]["attempt"],"answer":"123456"})
        )
        .is_err()
    );
    assert_eq!(saved, fs::read(f.state.dir.join(MANIFEST)).unwrap());
    f.store.lock().unwrap().partial = false;
    let drive = f.connect();
    assert_eq!(
        drive.storage_usage(&mut || Ok(())).unwrap().unwrap().free,
        Some(33)
    );
    assert!(sign_out(f.state.clone()).is_err());
    drop(drive);
    sign_out(f.state.clone()).unwrap();
    assert!(!f.state.dir.join(MANIFEST).exists());
}
#[test]
fn native_drive_roundtrip_replacement_recovery_move_conflict_and_trash() {
    let f = Fixture::new();
    f.login();
    let drive = f.connect();
    assert!(!drive.capabilities().conditional_upload);
    let local = f.state.dir.join("sample");
    let put = |id: Option<&str>, version: Option<&str>| {
        drive.manual_upload("/测试.bin", &local, id, version, Arc::new(|_, _| Ok(())))
    };
    let data = vec![37u8; 170000];
    fs::write(&local, &data).unwrap();
    let old = put(None, None).unwrap();
    assert_eq!(drive.download(&old.remote_id).unwrap(), data);
    fs::write(&local, b"second").unwrap();
    let current = put(Some(&old.remote_id), Some(&old.etag)).unwrap();
    assert_eq!(drive.download(&current.remote_id).unwrap(), b"second");
    assert!(put(Some(&old.remote_id), Some(&old.etag)).is_err());
    assert!(drive.download(&old.remote_id).is_err());
    let dir = drive.create_folder("/folder").unwrap();
    let moved = drive.rename(&current.remote_id, "/folder/edited").unwrap();
    assert!(drive.delete(&dir.remote_id).is_err());
    f.store.lock().unwrap().reject = true;
    assert!(drive.delete(&moved.remote_id).is_err());
    assert_eq!(drive.download(&moved.remote_id).unwrap(), b"second");
    f.store.lock().unwrap().reject = false;
    drive.delete(&moved.remote_id).unwrap();
    drive.delete(&dir.remote_id).unwrap();
    assert!(drive.list_directory("/").unwrap().is_empty());
    assert!(
        fs::read_dir(f.state.dir.join("recovery"))
            .unwrap()
            .flatten()
            .any(|e| fs::read(e.path().join("before.bin")).is_ok_and(|bytes| bytes == data))
    );
}
#[test]
fn restrict_origins_and_reject_partial_or_mixed_account_results() {
    for raw in [
        "http://docws.icloud.com",
        "https://icloud.com.invalid",
        "https://secret@docws.icloud.com",
        "https://docws.icloud.com:444",
        "https://localhost",
    ] {
        assert!(transport::trusted_url(raw, true).is_err());
    }
    assert!(transport::trusted_url("https://upload.icloud-content.com", false).is_err());
    let f = Fixture::new();
    f.login();
    let drive = f.connect();
    f.store.lock().unwrap().partial = true;
    assert!(drive.list_directory("/").is_err());
    let mut session = credentials::load(&f.state).unwrap();
    session.dsid = "999".into();
    assert!(auth::validate(&f.http(), &mut session, false).is_err());
    let mut envelope: Value = f.state.read(MANIFEST).unwrap();
    envelope["binding"] = json!("unrelated");
    f.state.save(MANIFEST, &envelope).unwrap();
    assert!(credentials::load(&f.state).is_err());
}
#[test]
fn imports_only_encrypted_legacy_cookies_and_keeps_binding_without_replaying_password() {
    use crypto_secretbox::{KeyInit, Nonce, XSalsa20Poly1305, aead::Aead};
    let f = Fixture::new();
    let binding = format!(
        "icloud:{}:existing",
        credentials::identity("user@example.invalid")
    );
    let pass = b"synthetic-pass";
    twodrive_core::private_file::write_secret(&f.state.dir.join("config-key.secret"), pass)
        .unwrap();
    let cipher = XSalsa20Poly1305::new(&Sha256::digest(b"[synthetic-pass][rclone-config]"));
    let nonce = Nonce::from_slice(&[8; 24]);
    let data=b"[twodrive]\ntype = iclouddrive\napple_id = user@example.invalid\npassword = never-decode\ncookies = X-APPLE-WEBAUTH-USER=v=1:d=4321; X-APPLE-WEBAUTH-TOKEN=synthetic\n";
    let encrypted = cipher.encrypt(nonce, data.as_slice()).unwrap();
    let old = format!(
        "# Encrypted rclone configuration File\nRCLONE_ENCRYPT_V0:\n{}",
        STANDARD.encode([nonce.as_slice(), &encrypted].concat())
    );
    fs::write(f.state.dir.join("rclone.conf"), &old).unwrap();
    f.state
        .save(
            MANIFEST,
            &json!({"kind":"icloud","binding":binding,"ready":true}),
        )
        .unwrap();
    let drive = f.connect();
    assert_eq!(drive.binding, binding);
    assert_eq!(
        fs::read_to_string(f.state.dir.join("rclone.conf")).unwrap(),
        old
    );
    assert!(
        !f.store
            .lock()
            .unwrap()
            .calls
            .iter()
            .any(|s| s.contains("appleauth"))
    );
    drop(drive);
    fs::write(f.state.dir.join("rclone.conf"), b"corrupt").unwrap();
    assert_eq!(f.connect().binding, binding);
}

#[cfg(all(target_os = "linux", feature = "mount"))]
#[test]
#[ignore = "requires Linux FUSE and fusermount3; only a loopback iCloud fixture"]
fn indexed_fuse_uses_the_native_icloud_protocol() {
    let f = Fixture::new();
    f.login();
    let target = f.state.dir.join("mount");
    fs::create_dir(&target).unwrap();
    let cache = f.state.dir.join("cache");
    fs::create_dir(&cache).unwrap();
    let mounted = crate::readonly_mount::mount_indexed(
        crate::provider::Backend::new(f.connect()),
        &cache,
        Some(&cache.join("recovery")),
        true,
        &target,
        "twodrive-native-icloud".into(),
    )
    .unwrap()
    .spawn()
    .unwrap();
    let path = target.join("file.txt");
    fs::write(&path, b"first").unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"first");
    fs::write(&path, b"second").unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"second");
    let other = target.join("renamed.txt");
    fs::rename(&path, &other).unwrap();
    assert_eq!(fs::read(&other).unwrap(), b"second");
    fs::remove_file(&other).unwrap();
    assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
    mounted.join();
    assert!(f.connect().list_directory("/").unwrap().is_empty());
}

use std::sync::mpsc;
#[test]
fn operation_lock_waits_for_another_reader_then_acquires() {
    let backend = Fixture::new();
    let held = private_lock(&backend.state, "operation.lock").unwrap();
    held.try_lock_exclusive().unwrap();
    let probe = private_lock(&backend.state, "operation.lock").unwrap();
    let error = probe.try_lock_exclusive().unwrap_err();
    assert_eq!(
        error.raw_os_error(),
        fs2::lock_contended_error().raw_os_error()
    );
    eprintln!(
        "local lock contention: kind={:?}, code={:?}",
        error.kind(),
        error.raw_os_error()
    );
    let (started, ready) = mpsc::channel();
    let (send, receive) = mpsc::channel();
    let worker = thread::spawn(move || {
        started.send(()).unwrap();
        let result =
            wait_for_operation(&backend.state, Duration::from_secs(2), || Ok(())).map(|_lock| ());
        send.send(result).unwrap();
    });
    ready.recv_timeout(Duration::from_secs(2)).unwrap();
    let early = receive.recv_timeout(Duration::from_millis(120));
    drop(held);
    assert!(
        matches!(early, Err(mpsc::RecvTimeoutError::Timeout)),
        "a contended reader must wait instead of reporting account busy"
    );
    receive
        .recv_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap();
    worker.join().unwrap();
}

#[test]
fn operation_lock_wait_is_bounded_and_cancellation_does_not_release_owner() {
    let backend = Fixture::new();
    let held = private_lock(&backend.state, "operation.lock").unwrap();
    held.try_lock_exclusive().unwrap();
    let start = Instant::now();
    let mut checks = 0;
    let error = wait_for_operation(&backend.state, Duration::from_secs(2), || {
        checks += 1;
        ensure!(checks < 3, "synthetic cancellation");
        Ok(())
    })
    .unwrap_err();
    assert!(error.to_string().contains("synthetic cancellation"));
    assert!(start.elapsed() < Duration::from_secs(1));
    let error =
        wait_for_operation(&backend.state, Duration::from_millis(60), || Ok(())).unwrap_err();
    assert!(error.to_string().contains("等待超时"));
    let probe = private_lock(&backend.state, "operation.lock").unwrap();
    assert!(
        probe.try_lock_exclusive().is_err(),
        "cancel must not unlock another operation"
    );
    drop(held);
    assert!(probe.try_lock_exclusive().is_ok());
}

#[test]
fn root_retries_only_temporary_reads_and_honors_cancellation() {
    let mut delays = vec![];
    let result = initial_root::<()>(
        || Err(transport::Temporary.into()),
        |delay| {
            delays.push(delay.as_secs());
            Ok(())
        },
    );
    assert!(result.is_err());
    assert_eq!(delays, [2, 5, 10]);
    assert!(
        initial_root::<()>(
            || bail!("account expired"),
            |_| panic!("permanent failure retried")
        )
        .is_err()
    );
    let mut calls = 0;
    assert!(
        initial_root::<()>(
            || {
                calls += 1;
                Err(transport::Temporary.into())
            },
            |_| bail!("cancelled")
        )
        .is_err()
    );
    assert_eq!(calls, 1);
}

#[test]
fn stale_snapshot_wrong_binding_and_cancelled_transfer_fail_closed() {
    let f = Fixture::new();
    f.login();
    let drive = f.connect();
    let source = f.state.dir.join("test-bytes");
    fs::write(&source, vec![42; 2048]).unwrap();
    let before = drive
        .manual_upload("/sample", &source, None, None, Arc::new(|_, _| Ok(())))
        .unwrap();
    assert!(Snapshot::decode(&before.remote_id, "other").is_err());
    f.store.lock().unwrap().files[0].0["etag"] = json!("2");
    assert!(drive.download(&before.remote_id).is_err());
    let current = drive.get_metadata_by_path("/sample").unwrap().unwrap();
    assert!(
        drive
            .download_to(&current.remote_id, &mut Vec::new(), &mut |_| bail!(
                "cancel"
            ))
            .is_err()
    );
    assert!(
        drive
            .manual_upload(
                "/cancel",
                &source,
                None,
                None,
                Arc::new(|_, _| bail!("cancel"))
            )
            .is_err()
    );
    assert!(drive.get_metadata_by_path("/cancel").unwrap().is_none());
    assert!(
        drive
            .list_directory_checked("/", &mut || bail!("cancel"))
            .is_err()
    );
}
