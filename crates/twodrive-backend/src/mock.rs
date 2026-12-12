use crate::CloudBackend;
use std::{
    collections::HashMap,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
};
use twodrive_core::{MetadataEntry, normalize_cloud_path, now_unix};
#[derive(Debug)]
pub struct MockBackend {
    next_revision: AtomicU64,
    entries: Mutex<Vec<MetadataEntry>>,
    files: Mutex<HashMap<String, Vec<u8>>>,
}

impl MockBackend {
    fn write_file(
        &self,
        path: &str,
        content: Vec<u8>,
        if_match: Option<&str>,
        create_only: bool,
    ) -> anyhow::Result<MetadataEntry> {
        let path = normalize_cloud_path(path);
        // Keep the precondition, identity and both representations in one
        // critical section. Match delete's entries → files lock order.
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| anyhow::anyhow!("mock entries lock is poisoned"))?;
        let old = entries.iter().find(|entry| entry.path == path);
        if create_only && old.is_some() {
            let mut failure = crate::diagnostics::RequestFailure::new(
                409,
                crate::diagnostics::RequestOperation::Graph,
            );
            failure.code = "nameAlreadyExists";
            return Err(failure.into());
        }
        if let Some(expected) = if_match
            && old.is_none_or(|entry| entry.etag != expected)
        {
            anyhow::bail!("Graph request failed with HTTP 412 Precondition Failed");
        }
        anyhow::ensure!(!old.is_some_and(|e| e.is_dir), "target is a directory");
        let revision = self.next_revision.fetch_add(1, Ordering::Relaxed);
        let id = old
            .map(|e| e.remote_id.clone())
            .unwrap_or_else(|| format!("mock-upload-{revision}"));
        let entry = MetadataEntry::new_file(
            id.clone(),
            path.clone(),
            content.len() as u64,
            now_unix(),
            format!("mock-etag-{revision}"),
        );
        let mut files = self
            .files
            .lock()
            .map_err(|_| anyhow::anyhow!("mock files lock is poisoned"))?;
        files.insert(id, content);
        entries.retain(|existing| existing.path != path);
        entries.push(entry.clone());
        Ok(entry)
    }

    pub fn new() -> Self {
        let now = 1_719_000_000;
        let samples = vec![
            (
                "file-readme",
                "/README-cloud.txt",
                b"Welcome to the mock OneDrive tree.\nThis file is downloaded only when opened through FUSE.\n".to_vec(),
            ),
            (
                "file-lecture-01",
                "/Courses/Econometrics/Lecture_01.txt",
                b"Econometrics Lecture 01\n\n1. What is an estimator?\n2. Bias and variance\n3. Ordinary least squares\n".to_vec(),
            ),
            (
                "file-syllabus",
                "/Courses/Econometrics/Syllabus.md",
                b"# Econometrics Syllabus\n\n- Week 1: Linear models\n- Week 2: Inference\n- Week 3: Panel data\n".to_vec(),
            ),
            (
                "file-notes",
                "/Documents/twodrive-notes.txt",
                b"twodrive read-only MVP notes:\n- metadata first\n- hydrate on open\n- cache second reads\n".to_vec(),
            ),
        ];

        let mut files = HashMap::new();
        let mut entries = vec![
            MetadataEntry::new_dir("dir-courses", "/Courses", now, "etag-dir-courses"),
            MetadataEntry::new_dir(
                "dir-econometrics",
                "/Courses/Econometrics",
                now,
                "etag-dir-econometrics",
            ),
            MetadataEntry::new_dir("dir-documents", "/Documents", now, "etag-dir-documents"),
        ];

        for (remote_id, path, content) in samples {
            entries.push(MetadataEntry::new_file(
                remote_id,
                path,
                content.len() as u64,
                now,
                format!("etag-{remote_id}"),
            ));
            files.insert(remote_id.to_string(), content);
        }

        Self {
            next_revision: AtomicU64::new(1),
            entries: Mutex::new(entries),
            files: Mutex::new(files),
        }
    }
}

impl Default for MockBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl CloudBackend for MockBackend {
    fn list_all(&self) -> anyhow::Result<Vec<MetadataEntry>> {
        Ok(self
            .entries
            .lock()
            .map_err(|_| anyhow::anyhow!("mock entries lock is poisoned"))?
            .clone())
    }

    fn download(&self, remote_id: &str) -> anyhow::Result<Vec<u8>> {
        self.files
            .lock()
            .map_err(|_| anyhow::anyhow!("mock files lock is poisoned"))?
            .get(remote_id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("mock backend has no file with remote id {remote_id}"))
    }

    fn upload(&self, path: &str, content: Vec<u8>) -> anyhow::Result<MetadataEntry> {
        self.upload_with_etag(path, content, None)
    }

    fn upload_with_etag(
        &self,
        path: &str,
        content: Vec<u8>,
        if_match: Option<&str>,
    ) -> anyhow::Result<MetadataEntry> {
        self.write_file(path, content, if_match, false)
    }

    fn upload_file_with_version(
        &self,
        path: &str,
        source: &std::path::Path,
        remote_id: Option<&str>,
        if_match: Option<&str>,
        on_progress: &mut dyn FnMut(u64, u64) -> anyhow::Result<()>,
    ) -> anyhow::Result<MetadataEntry> {
        let entry = self.write_file(path, std::fs::read(source)?, if_match, remote_id.is_none())?;
        on_progress(entry.size, entry.size)?;
        Ok(entry)
    }

    fn create_folder(&self, path: &str) -> anyhow::Result<MetadataEntry> {
        let path = normalize_cloud_path(path);
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| anyhow::anyhow!("mock entries lock is poisoned"))?;
        if let Some(existing) = entries.iter().find(|entry| entry.path == path) {
            anyhow::ensure!(existing.is_dir, "target is a file");
            return Ok(existing.clone());
        }
        let revision = self.next_revision.fetch_add(1, Ordering::Relaxed);
        let entry = MetadataEntry::new_dir(
            format!("mock-folder-{revision}"),
            path,
            now_unix(),
            format!("mock-etag-{revision}"),
        );
        entries.push(entry.clone());
        Ok(entry)
    }

    fn rename(&self, remote_id: &str, new_path: &str) -> anyhow::Result<MetadataEntry> {
        let new_path = normalize_cloud_path(new_path);
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| anyhow::anyhow!("mock entries lock is poisoned"))?;
        let Some(entry) = entries
            .iter_mut()
            .find(|entry| entry.remote_id == remote_id)
        else {
            anyhow::bail!("mock backend has no item with remote id {remote_id}");
        };
        let updated = if entry.is_dir {
            MetadataEntry::new_dir(
                entry.remote_id.clone(),
                new_path,
                now_unix(),
                entry.etag.clone(),
            )
        } else {
            MetadataEntry::new_file(
                entry.remote_id.clone(),
                new_path,
                entry.size,
                now_unix(),
                entry.etag.clone(),
            )
        };
        *entry = updated.clone();
        Ok(updated)
    }

    fn delete(&self, remote_id: &str) -> anyhow::Result<()> {
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| anyhow::anyhow!("mock entries lock is poisoned"))?;
        entries.retain(|entry| entry.remote_id != remote_id);
        self.files
            .lock()
            .map_err(|_| anyhow::anyhow!("mock files lock is poisoned"))?
            .remove(remote_id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mock_identities_survive_rename_and_distinguish_lossy_names() {
        let b = MockBackend::new();
        for (first, second) in [
            ("/甲.txt", "/乙.txt"),
            ("/a+.md", "/a!.md"),
            ("/é.txt", "/e\u{301}.txt"),
        ] {
            let a = b.upload(first, vec![1]).unwrap();
            let c = b.upload(second, vec![2]).unwrap();
            assert_ne!(a.remote_id, c.remote_id);
            assert_eq!(b.download(&a.remote_id).unwrap(), vec![1]);
            let moved = b.rename(&a.remote_id, "/renamed").unwrap();
            let modified = b
                .upload_with_etag("/renamed", vec![3], Some(&moved.etag))
                .unwrap();
            assert_eq!(modified.remote_id, a.remote_id);
            b.delete(&a.remote_id).unwrap();
            assert_eq!(b.download(&c.remote_id).unwrap(), vec![2]);
            assert_ne!(b.upload(first, vec![4]).unwrap().remote_id, a.remote_id);
        }
        assert_ne!(
            b.create_folder("/甲").unwrap().remote_id,
            b.create_folder("/乙").unwrap().remote_id
        );
    }

    #[test]
    fn mock_optimistic_update_accepts_exactly_one_writer_at_an_etag() {
        let b = MockBackend::new();
        let file = b.upload("/same", vec![0]).unwrap();
        let mut accepted = std::thread::scope(|scope| {
            (1..=8)
                .map(|n| {
                    let backend = &b;
                    let etag = &file.etag;
                    scope.spawn(move || {
                        backend
                            .upload_with_etag("/same", vec![n], Some(etag))
                            .map(|m| (n, m))
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .filter_map(|t| t.join().unwrap().ok())
                .collect::<Vec<_>>()
        });
        assert_eq!(accepted.len(), 1);
        let (winner, updated) = accepted.pop().unwrap();
        assert_eq!(file.remote_id, updated.remote_id);
        assert_ne!(file.etag, updated.etag);
        assert_eq!(b.download(&file.remote_id).unwrap(), vec![winner]);
        assert!(
            b.upload_with_etag("/same", vec![9], Some(&file.etag))
                .is_err()
        );
        let sample = b.upload("/README-cloud.txt", vec![1]).unwrap();
        assert_eq!(sample.remote_id, "file-readme");
    }
}
