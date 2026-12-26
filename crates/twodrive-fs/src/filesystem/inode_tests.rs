use super::*;
use crate::filesystem::DirectoryEvent;

#[test]
fn cold_lookup_and_async_snapshot_share_one_inode_and_balance_references() {
    for snapshot_first in [true, false] {
        let mut test = TestFs::new(&format!("inode-cold-{snapshot_first}"));
        let fs = &mut test.fs;
        let path = "/cold.txt";
        let first = fs.inodes.reserve_lookup(ROOT_INO, path);
        let second = fs.inodes.reserve_lookup(ROOT_INO, path);
        let ino = first.ino;
        assert_eq!(second.ino, ino);
        fs.db
            .upsert_metadata(&MetadataEntry::new_file("cold", path, 12, 2, "one"))
            .unwrap();
        let first_lookup = DirectoryEvent::Lookup {
            slot: first.clone(),
            path: path.into(),
        };
        let snapshot = DirectoryEvent::Snapshot {
            ino: ROOT_INO,
            path: "/".into(),
            fh: 200,
            revision: fs.inodes.revision,
            records: fs.db.list_children("/").unwrap(),
        };
        if snapshot_first {
            fs.directory_sender.send(snapshot).unwrap();
            fs.import_directory_events();
            assert_eq!(fs.inodes.ino_for_path(path), Some(ino));
            assert!(first.claim("cold"));
            fs.directory_sender.send(first_lookup).unwrap();
        } else {
            assert!(first.claim("cold"));
            fs.directory_sender.send(first_lookup).unwrap();
            fs.import_directory_events();
            assert_eq!(fs.record_for_ino(ino).unwrap().metadata.remote_id, "cold");
            fs.directory_sender.send(snapshot).unwrap();
        }
        assert!(second.claim("cold"));
        fs.directory_sender
            .send(DirectoryEvent::Lookup {
                slot: second,
                path: path.into(),
            })
            .unwrap();
        fs.import_directory_events();
        assert_eq!(fs.inodes.ino_for_path(path), Some(ino));
        assert!(
            fs.directory_handles[&200]
                .iter()
                .any(|(id, _, _)| *id == ino)
        );
        fs.inodes.remove_ino(ino);
        fs.inodes.forget(ino, 1);
        if snapshot_first {
            fs.close_directory_handle(200);
            assert!(fs.inodes.record_for_ino(ino).is_some());
            fs.inodes.forget(ino, 1);
        } else {
            fs.inodes.forget(ino, 1);
            assert!(fs.inodes.record_for_ino(ino).is_some());
            fs.close_directory_handle(200);
        }
        assert!(fs.inodes.record_for_ino(ino).is_none());
    }
}

#[test]
fn cancelled_and_delayed_lookups_cannot_rebind_a_replaced_path() {
    let mut test = TestFs::new("inode-cold-retired");
    let fs = &mut test.fs;
    let path = "/cold.txt";
    let cancelled = fs.inodes.reserve_lookup(ROOT_INO, path).ino;
    let slot = fs.inodes.reserve_lookup(ROOT_INO, path);
    let old = slot.ino;
    assert_ne!(old, cancelled);
    assert!(slot.claim("old"));
    assert!(!slot.claim("new"));
    let snapshot = DirectoryEvent::Snapshot {
        ino: ROOT_INO,
        path: "/".into(),
        fh: 201,
        revision: fs.inodes.revision,
        records: fs.db.list_children("/").unwrap(),
    };
    fs.db
        .upsert_metadata(&MetadataEntry::new_file("new", path, 27, 2, "v2"))
        .unwrap();
    fs.refresh_child_records("/");
    let current = fs.inodes.ino_for_path(path).unwrap();
    assert_ne!(old, current);
    fs.directory_sender
        .send(DirectoryEvent::Lookup {
            slot,
            path: path.into(),
        })
        .unwrap();
    fs.directory_sender.send(snapshot).unwrap();
    fs.import_directory_events();
    fs.inodes.forget(old, 1);
    assert_eq!(fs.inodes.ino_for_path(path), Some(current));
    assert!(fs.inodes.record_for_ino(old).is_none());
    assert!(
        fs.directory_handles[&201]
            .iter()
            .any(|(id, _, _)| *id == current)
    );
    fs.close_directory_handle(201);
}

#[test]
fn delayed_directory_events_cannot_graft_children_onto_a_replaced_parent() {
    let mut test = TestFs::new("inode-cold-parent-retired");
    let fs = &mut test.fs;
    let path = "/cold/leaf";
    fs.db
        .upsert_metadata(&MetadataEntry::new_dir("old-dir", "/cold", 1, "a"))
        .unwrap();
    fs.refresh_child_records("/");
    let old = fs.inodes.ino_for_path("/cold").unwrap();
    let slot = fs.inodes.reserve_lookup(old, path);
    assert!(slot.claim("leaf"));
    fs.db
        .upsert_metadata(&MetadataEntry::new_file("leaf", path, 27, 2, "b"))
        .unwrap();
    let snapshot = DirectoryEvent::Snapshot {
        ino: old,
        path: "/cold".into(),
        fh: 202,
        revision: fs.inodes.revision,
        records: fs.db.list_children("/cold").unwrap(),
    };
    let mut replacement = fs.inodes.record_for_ino(old).unwrap().clone();
    replacement.metadata.remote_id = "new-dir".into();
    let current = fs.inodes.insert_or_update(replacement);
    assert_ne!(current, old);
    fs.directory_sender
        .send(DirectoryEvent::Lookup {
            slot,
            path: path.into(),
        })
        .unwrap();
    fs.directory_sender.send(snapshot).unwrap();
    fs.import_directory_events();
    assert!(fs.inodes.ino_for_path(path).is_none());
    assert!(fs.inodes.children_for_ino(current).is_empty());
    assert!(fs.directory_handles[&202].is_empty());
    fs.close_directory_handle(202);
    assert!(fs.inodes.record_for_ino(old).is_none());
}

#[test]
fn inode_churn_reclaims_unreferenced_records() {
    let test = TestFs::new("inode-churn");
    let mut item = test
        .fs
        .db
        .get_by_path("/README-cloud.txt")
        .unwrap()
        .unwrap();
    for via_refresh in [true, false] {
        let mut table = InodeTable::new(std::slice::from_ref(&item));
        let original = table.ino_for_path(&item.metadata.path).unwrap();
        for _ in 0..4096 {
            table.refresh_children("/", vec![item.clone()]);
        }
        assert_eq!(table.ino_for_path(&item.metadata.path), Some(original));
        assert_eq!(table.record_by_ino.len(), 1);
        for index in 0..4096 {
            item.metadata.remote_id = format!("identity-{index}");
            if via_refresh {
                table.refresh_children("/", vec![item.clone()]);
            } else {
                table.insert_or_update(item.clone());
            }
        }
        assert_eq!(table.children_for_ino(ROOT_INO).len(), 1);
        assert_eq!(table.record_by_ino.len(), 1);
        assert_eq!(table.path_by_ino.len(), 2);
        assert_eq!(table.ino_by_path.len(), 2);
        assert!(table.ino_for_remote_id("identity-0").is_none());
        table.refresh_children("/", Vec::new());
        assert!(table.children_for_ino(ROOT_INO).is_empty());
        assert!(table.record_by_ino.is_empty());
        assert_eq!(table.path_by_ino.len(), 1);
        assert_eq!(table.ino_by_path.len(), 1);
    }
}

#[test]
fn inode_forget_reclaims_only_unlinked_identities_after_the_last_lookup() {
    let mut test = TestFs::new("inode-forget");
    let table = &mut test.fs.inodes;
    let path = "/README-cloud.txt";
    let old = table.ino_for_path(path).unwrap();
    table.remember_lookup(old);
    table.forget(old, 1);
    assert!(table.record_for_ino(old).is_some());
    for _ in 0..3 {
        table.remember_lookup(old);
    }
    let item = table.record_for_ino(old).unwrap().clone();
    let mut replacement = item.clone();
    replacement.metadata.remote_id = "replacement".into();
    let new_ino = table.insert_or_update(replacement);
    assert_ne!(old, new_ino);
    table.forget(old, 2);
    assert!(table.record_for_ino(old).is_some());
    assert!(table.path_for_ino(old).is_none());
    assert!(table.ino_for_remote_id(&item.metadata.remote_id).is_none());
    table.replace_ino_record(old, item);
    assert_eq!(table.ino_for_path(path), Some(new_ino));
    table.forget(old, 1);
    assert!(table.record_for_ino(old).is_none());
    assert!(!table.path_by_ino.contains_key(&old));
    table.forget(old, 1);
    assert_eq!(table.ino_for_path(path), Some(new_ino));
}

#[test]
fn inode_retirement_preserves_readers_and_directory_snapshots_in_either_close_order() {
    for close_reader_first in [true, false] {
        let mut test = TestFs::new(&format!("inode-read-{close_reader_first}"));
        let fs = &mut test.fs;
        let path = "/README-cloud.txt";
        let original = fs.db.get_by_path(path).unwrap().unwrap();
        let ino = fs.inodes.ino_for_path(path).unwrap();
        let cache = fs.ensure_cached(&original).unwrap();
        let bytes = fs::read(&cache).unwrap();
        let reader = fs.open_read_handle(ino, cache).unwrap();
        let dir = fs.open_directory_handle(ROOT_INO).unwrap();
        let before = fs.directory_handles[&dir].clone();
        assert!(before.iter().any(|(id, _, _)| *id == ino));
        fs.inodes.remember_lookup(ino);
        fs.db
            .remove_by_remote_id(&original.metadata.remote_id)
            .unwrap();
        fs.db
            .upsert_metadata(&MetadataEntry::new_file("other", path, 123, 2, "new"))
            .unwrap();
        let current_dir = fs.open_directory_handle(ROOT_INO).unwrap();
        let current = fs.inodes.ino_for_path(path).unwrap();
        assert_ne!(current, ino);
        fs.inodes.forget(ino, 1);
        assert!(
            fs.directory_handles[&current_dir]
                .iter()
                .any(|(id, _, _)| *id == current)
        );
        fs.close_directory_handle(current_dir);
        if close_reader_first {
            fs.release_read_handle(reader).unwrap();
            assert_eq!(fs.directory_handles[&dir], before);
            assert!(fs.inodes.record_for_ino(ino).is_some());
            fs.close_directory_handle(dir);
        } else {
            fs.close_directory_handle(dir);
            assert!(fs.inodes.record_for_ino(ino).is_some());
            assert_eq!(fs.attr_for_ino(ino).unwrap().nlink, 0);
            assert_eq!(fs.read_open_handle(reader, 0, 4096).unwrap(), bytes);
            fs.release_read_handle(reader).unwrap();
        }
        assert!(fs.inodes.record_for_ino(ino).is_none());
        assert!(!fs.inodes.path_by_ino.contains_key(&ino));
        assert_eq!(fs.attr_for_ino(current).unwrap().size, 123);
    }
}

#[test]
fn inode_retirement_reclaims_a_replaced_directory_and_its_descendants() {
    let test = TestFs::new("inode-nested");
    let mut dir = test
        .fs
        .db
        .get_by_path("/README-cloud.txt")
        .unwrap()
        .unwrap();
    let mut child = dir.clone();
    dir.metadata = MetadataEntry::new_dir("folder", "/docs", 0, "first");
    child.metadata = MetadataEntry::new_file("child", "/docs/file", 0, 0, "a");
    let mut table = InodeTable::new(&[child, dir.clone()]);
    let parent = table.ino_for_path("/docs").unwrap();
    let child = table.ino_for_path("/docs/file").unwrap();
    table.remember_lookup(parent);
    dir.metadata.remote_id = "new-folder".into();
    table.refresh_children("/", vec![dir]);
    assert!(table.path_for_ino(parent).is_none());
    assert!(table.ino_for_path("/docs/file").is_none());
    assert!(table.record_for_ino(child).is_none());
    assert!(table.record_for_ino(parent).is_some());
    assert!(table.children_for_ino(parent).is_empty());
    table.forget(parent, 1);
    assert_eq!(table.record_by_ino.len(), 1);
    assert_eq!(table.path_by_ino.len(), 2);
    assert_ne!(table.ino_for_path("/docs").unwrap(), parent);
}

#[test]
fn inode_writer_opens_new_identity_before_a_directory_refresh() {
    let mut test = TestFs::new("inode-writer");
    let fs = &mut test.fs;
    let path = "/README-cloud.txt";
    let old = fs.inodes.ino_for_path(path).unwrap();
    let record = fs.db.get_by_path(path).unwrap().unwrap();
    let (_, reader, _) = fs.create_overwrite_upload(record.clone(), false).unwrap();
    let bytes = fs.read_open_handle(reader, 0, 4096).unwrap();
    fs.db
        .remove_by_remote_id(&record.metadata.remote_id)
        .unwrap();
    fs.db
        .upsert_metadata(&MetadataEntry::new_file("other", path, 123, 2, "new"))
        .unwrap();
    let (new, writer, _) = fs
        .create_upload(ROOT_INO, OsStr::new("README-cloud.txt"), libc::O_TRUNC)
        .unwrap();
    assert_ne!(old, new);
    assert_eq!(fs.read_open_handle(reader, 0, 4096).unwrap(), bytes);
    assert!(fs.inodes.record_for_ino(old).is_some());
    assert!(fs.record_for_ino(old).is_none());
    fs.close_write_handle(reader);
    assert!(fs.inodes.record_for_ino(old).is_none());
    assert_eq!(fs.inodes.ino_for_path(path), Some(new));
    fs.close_write_handle(writer);
}

#[test]
fn inode_subtree_rename_rebinds_children_before_refreshing_either_parent() {
    let test = TestFs::new("inode-rename-subtree");
    let mut dir = test
        .fs
        .db
        .get_by_path("/README-cloud.txt")
        .unwrap()
        .unwrap();
    let mut sub = dir.clone();
    let mut child = dir.clone();
    dir.metadata = MetadataEntry::new_dir("folder", "/docs", 0, "first");
    sub.metadata = MetadataEntry::new_dir("sub", "/docs/drafts", 0, "second");
    child.metadata = MetadataEntry::new_file("child", "/docs/drafts/file", 0, 0, "a");
    let mut table = InodeTable::new(&[child.clone(), sub.clone(), dir.clone()]);
    let parent = table.ino_for_path("/docs").unwrap();
    let nested = table.ino_for_path("/docs/drafts").unwrap();
    let file = table.ino_for_path("/docs/drafts/file").unwrap();
    table.remember_lookup(file);
    sub.metadata = MetadataEntry::new_dir("sub", "/new", 0, "second");
    child.metadata = MetadataEntry::new_file("child", "/new/file", 0, 0, "a");
    table.replace_ino_record(nested, sub.clone());
    table.replace_ino_record(file, child.clone());
    assert_eq!(table.ino_for_path("/docs/drafts/file"), None);
    assert_eq!(table.ino_for_path("/new/file"), Some(file));
    assert!(table.children_for_ino(parent).is_empty());
    assert_eq!(table.children_for_ino(nested)[0].0, file);
    table.refresh_children("/docs", vec![]);
    table.refresh_children("/", vec![dir, sub]);
    table.refresh_children("/new", vec![child]);
    table.forget(file, 1);
    assert_eq!(table.ino_for_path("/new/file"), Some(file));
    assert_eq!(table.ino_for_path("/new"), Some(nested));
    assert_eq!(table.record_by_ino.len(), 3);
    table.refresh_children("/", vec![]);
    assert!(table.record_by_ino.is_empty());
}
