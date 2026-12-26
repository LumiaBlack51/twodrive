use super::{
    auth::{self, Session},
    http::Api,
};
use crate::{
    model::CloudBackend,
    provider::Provider,
    state::{State, now},
};
use serde_json::{Value, json};
use sha2::Digest;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use url::Url;
fn json_reply(v: Value) -> tiny_http::Response<std::io::Cursor<Vec<u8>>> {
    tiny_http::Response::from_data(serde_json::to_vec(&v).unwrap())
}
use super::*;
use std::{collections::BTreeMap, sync::atomic::AtomicUsize};
use tiny_http::{Response, Server};
#[derive(Clone)]
struct Item {
    id: u64,
    data: Vec<u8>,
    dir: bool,
}
struct Cloud {
    files: BTreeMap<String, Item>,
    slices: BTreeMap<usize, Vec<u8>>,
}
struct Writes {
    #[cfg(all(target_os = "linux", feature = "mount"))]
    origin: String,
    root: tempfile::TempDir,
    backend: BaiduDrive,
    cloud: Arc<Mutex<Cloud>>,
    posts: Arc<AtomicUsize>,
    fail: Arc<AtomicBool>,
    collide_before_create: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}
fn parent(path: &str) -> &str {
    let p = path.rsplit_once('/').unwrap().0;
    if p.is_empty() { "/" } else { p }
}
fn item_row(path: &str, item: &Item) -> Value {
    json!({"fs_id":item.id,"path":path,"server_filename":path.rsplit('/').next().unwrap(),"size":item.data.len(),"md5":format!("{:x}",md5::Md5::digest(&item.data)),"isdir":u8::from(item.dir),"server_mtime":42})
}
impl Writes {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let state = State::new(root.path().join("account")).unwrap();
        auth::save(
            &state,
            &Session {
                app_key: "synthetic-key".into(),
                secret_key: "synthetic-secret".into(),
                access_token: "synthetic-access".into(),
                refresh_token: "synthetic-refresh".into(),
                expires_at: now() + 3600,
                uk: 7,
                name: "Fixture".into(),
                generation: "test-login".into(),
                identity_pending: false,
            },
        )
        .unwrap();
        let cloud = Arc::new(Mutex::new(Cloud {
            files: BTreeMap::new(),
            slices: BTreeMap::new(),
        }));
        let files = cloud.clone();
        let posts = Arc::new(AtomicUsize::new(0));
        let mutations = posts.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let fail = Arc::new(AtomicBool::new(false));
        let failure = fail.clone();
        let collide_before_create = Arc::new(AtomicBool::new(false));
        let collision = collide_before_create.clone();
        let server = Server::http("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", server.server_addr());
        let base = origin.clone();
        let thread = std::thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                let Some(mut request) = server.recv_timeout(Duration::from_millis(20)).unwrap()
                else {
                    continue;
                };
                let url = Url::parse(&format!("{base}{}", request.url())).unwrap();
                let q: BTreeMap<String, String> = url
                    .query_pairs()
                    .map(|(k, v)| (k.into_owned(), v.into_owned()))
                    .collect();
                assert_eq!(
                    q.get("access_token").map(String::as_str),
                    Some("synthetic-access")
                );
                let mut body = Vec::new();
                request.as_reader().read_to_end(&mut body).unwrap();
                let form: BTreeMap<String, String> = url::form_urlencoded::parse(&body)
                    .map(|(k, v)| (k.into_owned(), v.into_owned()))
                    .collect();
                let mut cloud = files.lock().unwrap();
                let reply = if request.method().as_str() == "POST" {
                    mutations.fetch_add(1, Ordering::Relaxed);
                    if url.path().contains("superfile2") {
                        let start = body.windows(4).position(|b| b == b"\r\n\r\n").unwrap() + 4;
                        let end = body.windows(4).rposition(|b| b == b"\r\n--").unwrap();
                        let data = body[start..end].to_vec();
                        let index = q["partseq"].parse().unwrap();
                        let md5 = format!("{:x}", md5::Md5::digest(&data));
                        cloud.slices.insert(index, data);
                        json_reply(json!({"errno":0,"md5":md5}))
                    } else {
                        match q["method"].as_str() {
                            "precreate" => {
                                cloud.slices.clear();
                                let blocks: Vec<String> =
                                    serde_json::from_str(&form["block_list"]).unwrap();
                                json_reply(
                                    json!({"errno":0,"uploadid":"synthetic-upload","block_list":(0..blocks.len()).collect::<Vec<_>>(),"return_type":1}),
                                )
                            }
                            "create" => {
                                if failure.load(Ordering::Relaxed) {
                                    json_reply(json!({"errno":31023}))
                                } else {
                                    let path = &form["path"];
                                    if collision.swap(false, Ordering::Relaxed) {
                                        cloud.files.insert(
                                            path.clone(),
                                            Item {
                                                id: 99,
                                                data: b"competing cloud file".to_vec(),
                                                dir: false,
                                            },
                                        );
                                    }
                                    if form["rtype"] == "0" && cloud.files.contains_key(path) {
                                        drop(cloud);
                                        request.respond(json_reply(json!({"errno": -8}))).unwrap();
                                        continue;
                                    }
                                    let dir = form["isdir"] == "1";
                                    let data = if dir {
                                        vec![]
                                    } else {
                                        cloud.slices.values().flatten().copied().collect()
                                    };
                                    let id = cloud
                                        .files
                                        .get(path)
                                        .map_or(cloud.files.len() as u64 + 10, |i| i.id);
                                    let item = Item { id, data, dir };
                                    let row = item_row(path, &item);
                                    cloud.files.insert(path.clone(), item);
                                    let mut row = row;
                                    row["errno"] = json!(0);
                                    json_reply(row)
                                }
                            }
                            "filemanager" => {
                                let rows: Vec<Value> =
                                    serde_json::from_str(&form["filelist"]).unwrap();
                                match q["opera"].as_str() {
                                    "move" => {
                                        let item = rows[0].as_object().unwrap();
                                        let path = item["path"].as_str().unwrap();
                                        let target = format!(
                                            "{}/{}",
                                            item["dest"].as_str().unwrap().trim_end_matches('/'),
                                            item["newname"].as_str().unwrap()
                                        );
                                        let source = cloud.files.remove(path).unwrap();
                                        assert!(!cloud.files.contains_key(&target));
                                        cloud.files.insert(target, source);
                                    }
                                    "delete" => {
                                        cloud.files.remove(rows[0].as_str().unwrap());
                                    }
                                    _ => panic!("unexpected operation"),
                                };
                                json_reply(json!({"errno":0,"info":[{"errno":0}]}))
                            }
                            _ => panic!("unexpected write"),
                        }
                    }
                } else {
                    match url.path() {
                        "/rest/2.0/xpan/nas" => json_reply(json!({"errno":0,"uk":7})),
                        "/rest/2.0/xpan/file" => json_reply(
                            json!({"errno":0,"list":cloud.files.iter().filter(|(p,_)|parent(p)==q["dir"]).map(|(p,i)|item_row(p,i)).collect::<Vec<_>>()}),
                        ),
                        "/rest/2.0/xpan/multimedia" => {
                            let ids: Vec<u64> = serde_json::from_str(&q["fsids"]).unwrap();
                            json_reply(
                                json!({"errno":0,"list":cloud.files.iter().filter(|(_,i)|ids.contains(&i.id)).map(|(p,i)|{let mut row=item_row(p,i);row["dlink"]=json!(format!("{base}/content/{}",i.id));row}).collect::<Vec<_>>()}),
                            )
                        }
                        p if p.starts_with("/content/") => {
                            let id = p.rsplit('/').next().unwrap().parse::<u64>().unwrap();
                            Response::from_data(
                                cloud
                                    .files
                                    .values()
                                    .find(|i| i.id == id)
                                    .unwrap()
                                    .data
                                    .clone(),
                            )
                        }
                        _ => panic!("unexpected read"),
                    }
                };
                drop(cloud);
                request.respond(reply).unwrap();
            }
        });
        let backend =
            BaiduDrive::connect_with(state, "/", Api::local(origin.clone()), &mut || Ok(()))
                .unwrap()
                .with_writable(true);
        Self {
            #[cfg(all(target_os = "linux", feature = "mount"))]
            origin,
            root,
            backend,
            cloud,
            posts,
            fail,
            collide_before_create,
            stop,
            thread: Some(thread),
        }
    }
    fn put(
        &self,
        path: &str,
        bytes: &[u8],
        old: Option<&crate::model::MetadataEntry>,
    ) -> anyhow::Result<crate::model::MetadataEntry> {
        let input = self.root.path().join("input");
        std::fs::write(&input, bytes).unwrap();
        self.backend.manual_upload(
            path,
            &input,
            old.map(|m| m.remote_id.as_str()),
            old.map(|m| m.etag.as_str()),
            Arc::new(|_, _| Ok(())),
        )
    }
}
#[test]
fn backup_baidu_create_leaves_a_same_name_file_committed_during_upload() {
    let f = Writes::new();
    let input = f.root.path().join("input");
    std::fs::write(&input, b"backup bytes").unwrap();
    f.collide_before_create.store(true, Ordering::Relaxed);
    let progress: crate::provider::Progress = Arc::new(|_, _| Ok(()));
    let path = "/file.twodrive-random.bin";
    assert!(
        f.backend
            .upload_backup_version(path, &input, progress.clone())
            .is_err()
    );
    assert_eq!(
        f.cloud.lock().unwrap().files[path].data,
        b"competing cloud file"
    );
    f.backend
        .upload_backup_version("/file.twodrive-fresh.bin", &input, progress)
        .unwrap();
    assert_eq!(
        f.cloud.lock().unwrap().files["/file.twodrive-fresh.bin"].data,
        b"backup bytes"
    );
}
impl Drop for Writes {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.take().unwrap().join().unwrap();
    }
}
#[test]
fn manual_baidu_writes_slice_verify_preserve_original_and_manage_opaque_ids() {
    let f = Writes::new();
    let data = vec![b'x'; 4 * 1024 * 1024 + 13];
    let first = f.put("/file.bin", &data, None).unwrap();
    let second = f.put("/file.bin", b"edited", Some(&first)).unwrap();
    assert_eq!(f.backend.download(&second.remote_id).unwrap(), b"edited");
    let recovery = f.root.path().join("account/recovery");
    assert!(
        std::fs::read_dir(recovery)
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| std::fs::read(e.path().join("before.bin")).is_ok_and(|b| b == data))
    );
    f.backend.create_folder("/folder").unwrap();
    let moved = f
        .backend
        .rename(&second.remote_id, "/folder/new.bin")
        .unwrap();
    f.backend.delete(&moved.remote_id).unwrap();
    f.backend
        .delete(
            &f.backend
                .get_metadata_by_path("/folder")
                .unwrap()
                .unwrap()
                .remote_id,
        )
        .unwrap();
    assert!(f.cloud.lock().unwrap().files.is_empty());
    assert!(!f.backend.capabilities().conditional_upload);
    assert!(!f.backend.capabilities().backup());
}
#[test]
fn stale_baidu_snapshot_refuses_mutation_and_failure_retains_edit_and_original() {
    let f = Writes::new();
    let first = f.put("/file", b"before", None).unwrap();
    f.cloud.lock().unwrap().files.get_mut("/file").unwrap().data = b"external".to_vec();
    let posts = f.posts.load(Ordering::Relaxed);
    assert!(f.put("/file", b"stale edit", Some(&first)).is_err());
    assert_eq!(f.posts.load(Ordering::Relaxed), posts);
    let current = f.backend.get_metadata_by_path("/file").unwrap().unwrap();
    f.fail.store(true, Ordering::Relaxed);
    assert!(
        f.put("/file", b"recover this edit", Some(&current))
            .is_err()
    );
    assert_eq!(f.cloud.lock().unwrap().files["/file"].data, b"external");
    let recovery = f.root.path().join("account/recovery");
    assert!(
        std::fs::read_dir(recovery)
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| std::fs::read(e.path().join("edited.bin"))
                .is_ok_and(|b| b == b"recover this edit")
                && std::fs::read(e.path().join("before.bin")).is_ok_and(|b| b == b"external"))
    );
}

#[test]
fn review_baidu_revision_rejects_changed_object_even_with_matching_bytes() {
    let f = Writes::new();
    let first = f.put("/a", b"A", None).unwrap();
    f.collide_before_create.store(true, Ordering::Relaxed);
    let error = f.put("/a", b"BB", Some(&first)).unwrap_err();
    assert!(error.to_string().contains("文件身份已改变"));
    assert_eq!(f.cloud.lock().unwrap().files["/a"].id, 99);
    assert!(
        std::fs::read_dir(f.root.path().join("account/recovery"))
            .unwrap()
            .flatten()
            .any(
                |e| std::fs::read(e.path().join("edited.bin")).is_ok_and(|b| b == b"BB")
                    && std::fs::read(e.path().join("before.bin")).is_ok_and(|b| b == b"A")
            )
    );
}

#[cfg(all(target_os = "linux", feature = "mount"))]
mod review {
    use super::*;
    use crate::provider::Backend;
    use twodrive_core::Database;

    fn mount(f: &Writes) -> Backend {
        let state = State::new(f.root.path().join("account")).unwrap();
        let drive =
            BaiduDrive::connect_with(state, "/", Api::local(f.origin.clone()), &mut || Ok(()))
                .unwrap();
        Backend::new(drive.with_writable(true)).for_mount()
    }

    #[test]
    fn review_baidu_short_path_hydrates() -> anyhow::Result<()> {
        let f = Writes::new();
        f.put("/a", b"x", None)?;
        let backend = mount(&f);
        let db = Database::new(f.root.path().join("review.sqlite3"));
        db.init()?;
        let generation = db.begin_directory_refresh("/")?;
        let entries = backend.directory_metadata("/")?;
        assert!(db.reconcile_directory_metadata("/", &entries, generation)?);
        let record = db.get_by_path("/a")?.unwrap();
        let path =
            twodrive_fs::hydrate_record(&db, &f.root.path().join("cache"), &backend, &record)?;
        assert!(path.file_name().unwrap().len() <= 255);
        assert_eq!(std::fs::read(path)?, b"x");
        Ok(())
    }

    #[test]
    fn review_baidu_successive_saves_update_one_object() -> anyhow::Result<()> {
        let f = Writes::new();
        let backend = mount(&f);
        let db = Database::new(f.root.path().join("review.sqlite3"));
        db.init()?;
        let cache = f.root.path().join("local");
        std::fs::write(&cache, b"A")?;
        let id = "local-upload-review";
        db.create_local_file(id, "/a", &cache)?;
        for bytes in [b"A".as_slice(), b"BB", b"CCC"] {
            let item = db.get_by_path("/a")?.unwrap();
            if item.cloud_remote_id.is_some() {
                assert!(db.begin_cached_write(&item)?);
            }
            std::fs::write(&cache, bytes)?;
            db.mark_dirty_with_size(id, bytes.len() as u64)?;
            assert_eq!(twodrive_fs::recover_dirty_uploads(&db, &backend)?, 1);
            let ack = db.get_by_path("/a")?.unwrap();
            let remote = backend.get_metadata_by_path("/a")?.unwrap();
            assert_eq!(ack.cloud_remote_id.as_ref(), Some(&remote.remote_id));
            assert_eq!(ack.metadata.etag, remote.etag);
            assert_eq!(ack.state, twodrive_core::FileState::Cached);
            let cloud = f.cloud.lock().unwrap();
            assert_eq!(cloud.files["/a"].data, bytes);
            assert_eq!(cloud.files.len(), 1);
        }
        Ok(())
    }

    #[test]
    fn review_baidu_conflict_refreshes_only_the_same_object() -> anyhow::Result<()> {
        for replaced in [false, true] {
            let f = Writes::new();
            let first = f.put("/a", b"A", None)?;
            let backend = mount(&f);
            let db = Database::new(f.root.path().join("review.sqlite3"));
            db.init()?;
            let cache = f.root.path().join("local");
            let id = "local-upload-conflict";
            std::fs::write(&cache, b"CCC")?;
            db.create_local_file(id, "/a", &cache)?;
            db.mark_dirty_with_size(id, 3)?;
            db.bind_cloud_identity(id, &first.remote_id, &first.etag)?;
            {
                let mut cloud = f.cloud.lock().unwrap();
                let remote = cloud.files.get_mut("/a").unwrap();
                remote.data = b"BB".to_vec();
                if replaced {
                    remote.id = 99;
                }
            }
            let winner = backend.get_metadata_by_path("/a")?.unwrap();
            assert_ne!(winner.remote_id, first.remote_id);
            assert_eq!(
                backend.same_file_identity(&first.remote_id, &winner.remote_id),
                !replaced
            );
            assert_eq!(backend.get_metadata(&first.remote_id)?.is_none(), replaced);
            let stale = db.begin_directory_refresh("/")?;
            assert_eq!(twodrive_fs::recover_dirty_uploads(&db, &backend)?, 1);
            assert!(!db.reconcile_directory_metadata("/", &[first], stale)?);
            if replaced {
                // A different fs_id at the same name never inherits the old local ID.
                assert!(db.get_by_remote_id(id)?.is_none());
                let generation = db.begin_directory_refresh("/")?;
                let entries = backend.directory_metadata("/")?;
                assert!(db.reconcile_directory_metadata("/", &entries, generation)?);
            }
            let original = db.get_by_path("/a")?.unwrap();
            assert_eq!(original.metadata.remote_id == id, !replaced);
            assert_eq!(original.cloud_remote_id.as_ref(), Some(&winner.remote_id));
            assert_eq!(original.metadata.etag, winner.etag);
            assert_eq!(original.state, twodrive_core::FileState::OnlineOnly);
            assert!(original.cache_path.is_none());
            let posts = f.posts.load(Ordering::Relaxed);
            assert_eq!(twodrive_fs::recover_dirty_uploads(&db, &backend)?, 0);
            assert_eq!(f.posts.load(Ordering::Relaxed), posts);
            assert!(db.pending_deletes()?.is_empty());
            let cloud = f.cloud.lock().unwrap();
            assert_eq!(cloud.files.len(), 2);
            assert_eq!(cloud.files["/a"].data, b"BB");
            let (path, copy) = cloud.files.iter().find(|(p, _)| *p != "/a").unwrap();
            assert!(path.contains("TwoDrive conflict"));
            assert_eq!(copy.data, b"CCC");
            let local = db.get_by_path(path)?.unwrap();
            assert_eq!(local.cache_path.as_ref(), Some(&cache));
            assert_eq!(std::fs::read(&cache)?, b"CCC");
        }
        Ok(())
    }

    #[test]
    fn review_baidu_overlapping_save_never_deletes_current_remote() -> anyhow::Result<()> {
        let f = Writes::new();
        let backend = mount(&f);
        let db = Database::new(f.root.path().join("review.sqlite3"));
        db.init()?;
        let cache = f.root.path().join("local");
        let id = "local-upload-overlap";
        std::fs::write(&cache, b"A")?;
        db.create_local_file(id, "/a", &cache)?;
        db.mark_dirty_with_size(id, 1)?;
        assert_eq!(twodrive_fs::recover_dirty_uploads(&db, &backend)?, 1);
        let first = db.get_by_path("/a")?.unwrap();
        assert!(db.begin_cached_write(&first)?);
        std::fs::write(&cache, b"BB")?;
        db.mark_dirty_with_size(id, 2)?;
        let second = db.get_by_path("/a")?.unwrap();
        let mut overlapped = false;
        // The upload is published, but the reply has not reached SQLite yet.
        twodrive_fs::recover_dirty_record(&db, &backend, second, &mut |_, _| {
            if !overlapped && f.cloud.lock().unwrap().files["/a"].data == b"BB" {
                let uploading = db.get_by_path("/a")?.unwrap();
                assert!(db.begin_cached_write(&uploading)?);
                std::fs::write(&cache, b"CCC")?;
                db.mark_dirty_with_size(id, 3)?;
                overlapped = true;
            }
            Ok(())
        })?;
        assert!(overlapped);
        assert_eq!(f.cloud.lock().unwrap().files["/a"].data, b"BB");
        let pending = db.pending_deletes()?.len();
        let deleted = twodrive_fs::recover_pending_deletes(&db, &backend)?;
        let exists = backend.get_metadata_by_path("/a")?.is_some();
        assert_eq!(std::fs::read(&cache)?, b"CCC");
        assert_eq!((pending, deleted, exists), (0, 0, true));
        let owner = db.get_by_path("/a")?.unwrap();
        let remote = backend.get_metadata_by_path("/a")?.unwrap();
        assert_eq!(owner.cloud_remote_id.as_ref(), Some(&remote.remote_id));
        assert_eq!(owner.metadata.etag, remote.etag);
        assert_eq!(owner.state, twodrive_core::FileState::Dirty);
        assert_eq!(owner.metadata.size, 3);
        assert_eq!(twodrive_fs::recover_dirty_uploads(&db, &backend)?, 1);
        let cloud = f.cloud.lock().unwrap();
        assert_eq!(cloud.files.len(), 1);
        assert_eq!(cloud.files["/a"].data, b"CCC");
        Ok(())
    }

    #[test]
    fn review_baidu_old_orphan_queue_rechecks_owner_without_rebasing_edits() -> anyhow::Result<()> {
        let f = Writes::new();
        let first = f.put("/a", b"A", None)?;
        let second = f.put("/a", b"BB", Some(&first))?;
        let backend = mount(&f);
        let db = Database::new(f.root.path().join("review.sqlite3"));
        db.init()?;
        let cache = f.root.path().join("local");
        std::fs::write(&cache, b"CCC")?;
        let id = "local-upload-old-cleanup";
        db.create_local_file(id, "/a", &cache)?;
        db.mark_dirty_with_size(id, 3)?;
        db.bind_cloud_identity(id, &first.remote_id, &first.etag)?;
        db.queue_remote_delete(&second.remote_id, "/a")?;
        let reopened = Database::new(db.path());
        reopened.init()?;
        assert_ne!(first.remote_id, second.remote_id);
        // The Baidu adapter follows fs_id even though size and digest changed.
        let live = backend.get_metadata(&first.remote_id)?.unwrap();
        assert_eq!(live.remote_id, second.remote_id);
        let other = f.put("/other", b"unrelated", None)?;
        let posts = f.posts.load(Ordering::Relaxed);
        // A decode error, unrelated object or absent result cannot fall
        // through to deletion. Remove the unrelated object for the last case.
        for bound in [
            "unreadable-old-snapshot",
            &other.remote_id,
            &other.remote_id,
        ] {
            reopened.bind_cloud_identity(id, bound, &first.etag)?;
            reopened.retry_pending_deletes()?;
            assert_eq!(
                twodrive_fs::recover_pending_deletes(&reopened, &backend)?,
                0
            );
            assert_eq!(reopened.pending_deletes()?.len(), 1);
            assert_eq!(f.cloud.lock().unwrap().files["/a"].data, b"BB");
            if bound == other.remote_id {
                f.cloud.lock().unwrap().files.remove("/other");
            }
        }
        reopened.bind_cloud_identity(id, &first.remote_id, &first.etag)?;
        reopened.retry_pending_deletes()?;
        assert_eq!(
            twodrive_fs::recover_pending_deletes(&reopened, &backend)?,
            1
        );
        assert!(reopened.pending_deletes()?.is_empty());
        assert_eq!(f.posts.load(Ordering::Relaxed), posts);
        assert_eq!(f.cloud.lock().unwrap().files["/a"].data, b"BB");
        let owner = reopened.get_by_path("/a")?.unwrap();
        assert_eq!(owner.cloud_remote_id.as_ref(), Some(&first.remote_id));
        assert_eq!(owner.metadata.etag, first.etag);
        assert_eq!(owner.state, twodrive_core::FileState::Dirty);
        assert_eq!(std::fs::read(&cache)?, b"CCC");
        // Cleanup of a genuinely detached create remains possible.
        let orphan = f.put("/orphan", b"temporary", None)?;
        reopened.queue_remote_delete(&orphan.remote_id, "/orphan")?;
        assert_eq!(
            twodrive_fs::recover_pending_deletes(&reopened, &backend)?,
            1
        );
        assert!(backend.get_metadata_by_path("/orphan")?.is_none());
        assert_eq!(f.cloud.lock().unwrap().files["/a"].data, b"BB");
        Ok(())
    }

    #[test]
    fn review_baidu_explicit_unlink_during_revision_deletes_only_the_new_snapshot()
    -> anyhow::Result<()> {
        let f = Writes::new();
        let first = f.put("/a", b"A", None)?;
        let backend = mount(&f);
        let db = Database::new(f.root.path().join("review.sqlite3"));
        db.init()?;
        db.upsert_metadata(&first)?;
        let cache = f.root.path().join("local");
        std::fs::write(&cache, b"BB")?;
        db.mark_cached(&first.remote_id, &cache)?;
        db.mark_dirty_with_size(&first.remote_id, 2)?;
        let second = db.get_by_path("/a")?.unwrap();
        let mut unlinked = false;
        twodrive_fs::recover_dirty_record(&db, &backend, second, &mut |_, _| {
            if !unlinked && f.cloud.lock().unwrap().files["/a"].data == b"BB" {
                db.queue_pending_delete(&db.get_by_path("/a")?.unwrap())?;
                unlinked = true;
            }
            Ok(())
        })?;
        assert!(unlinked);
        let pending = db.pending_deletes()?;
        assert_eq!(pending.len(), 1);
        let remote = backend.get_metadata_by_path("/a")?.unwrap();
        assert_ne!(first.remote_id, remote.remote_id);
        assert_eq!(pending[0].cloud_remote_id.as_ref(), Some(&remote.remote_id));
        assert_eq!(twodrive_fs::recover_pending_deletes(&db, &backend)?, 1);
        assert!(db.pending_deletes()?.is_empty());
        assert!(backend.get_metadata_by_path("/a")?.is_none());
        Ok(())
    }
}
