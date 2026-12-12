use super::*;
use super::{
    drive::{one, parent, parts},
    transport::{parse, send, trusted_url},
};
use crate::write_recovery::{self, Recovery};
use reqwest::{Method, blocking::Body};

struct Upload {
    file: File,
    done: u64,
    size: u64,
    progress: Progress,
}
impl Read for Upload {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.file.read(buf)?;
        self.done += n as u64;
        (self.progress)(self.done, self.size)
            .map_err(|_| std::io::Error::other("upload cancelled"))?;
        Ok(n)
    }
}
fn leaf(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or_default()
}
impl ICloudDrive {
    pub fn with_writable(mut self, yes: bool) -> Self {
        self.writable = yes;
        self
    }
    fn mutation_lock(&self) -> anyhow::Result<(State, File)> {
        ensure!(self.writable, "iCloud 写入已锁定");
        let root = State::new(self.state.dir.join("recovery"))?;
        let lock = write_recovery::operation_lock(&root, &mut || Ok(()))?;
        ensure!(
            self.state.read::<Auth>(MANIFEST)?.binding == self.binding,
            "登录已改变"
        );
        Ok((root, lock))
    }
    fn change(&self, operation: &str, body: Value, field_name: &str) -> anyhow::Result<Value> {
        let request = self
            .http
            .cloud(
                &self.session,
                Method::POST,
                &format!("{}/{operation}", self.session.drive),
            )?
            .json(&body);
        let result = parse(send(request)?)?;
        let row = one(&result[field_name])?;
        ensure!(
            row["status"] == "OK",
            "iCloud 拒绝修改，版本可能已改变，请刷新"
        );
        Ok(row.clone())
    }
    fn checked_target(&self, path: &str) -> anyhow::Result<String> {
        valid_path(path)?;
        ensure!(path != "/", "不能修改挂载根目录");
        let (id, children) =
            drive::listing(&self.http, &self.session, parent(path), &mut || Ok(()))?;
        ensure!(
            !children
                .iter()
                .any(|m| m.name.to_lowercase() == leaf(path).to_lowercase()),
            "目标已存在，拒绝覆盖"
        );
        Ok(id)
    }
    pub(super) fn mkdir_manual(&self, path: &str) -> anyhow::Result<MetadataEntry> {
        let (_root, _lock) = self.mutation_lock()?;
        let destination = self.checked_target(path)?;
        let result=self.change("createFolders",json!({"destinationDrivewsId":destination,"folders":[{"name":leaf(path),"clientId":format!("FOLDER::UNKNOWN_ZONE::TempId-{}",uuid::Uuid::new_v4())}]}),"folders")?;
        let entry = self.confirm(path, field(&result, "drivewsid")?)?;
        ensure!(entry.is_dir, "iCloud 未返回新目录");
        self.remember_created(entry, crate::state::now() as i64)
    }
    fn confirm(&self, path: &str, id: &str) -> anyhow::Result<MetadataEntry> {
        let entry = self
            .metadata(path)?
            .context("iCloud 尚未确认目标，请刷新")?;
        ensure!(
            entry.path == path && Snapshot::decode(&entry.remote_id, &self.binding)?.id == id,
            "iCloud 返回了不同的文件，请刷新"
        );
        Ok(entry)
    }
    fn relocate(&self, entry: &MetadataEntry, to: &str) -> anyhow::Result<MetadataEntry> {
        let source = Snapshot::decode(&entry.remote_id, &self.binding)?;
        let dest = self.checked_target(to)?;
        let moving = parent(&entry.path) != parent(to);
        let (operation, body) = if moving {
            ensure!(leaf(&entry.path) == leaf(to), "移动时请保留文件名");
            (
                "moveItems",
                json!({"destinationDrivewsId":dest,"items":[{"drivewsid":source.id,"etag":source.version,"clientId":source.id}]}),
            )
        } else {
            (
                "renameItems",
                json!({"items":[{"drivewsid":source.id,"etag":source.version,"name":leaf(to)}]}),
            )
        };
        let row = self.change(operation, body, "items")?;
        ensure!(
            row.get("drivewsid").is_none_or(|v| v == &source.id),
            "iCloud 移动目标不符"
        );
        let next = self.confirm(to, &source.id)?;
        ensure!(
            self.metadata(&entry.path)?.is_none(),
            "iCloud 未确认源名称消失"
        );
        Ok(next)
    }
    pub(super) fn rename_manual(&self, id: &str, to: &str) -> anyhow::Result<MetadataEntry> {
        let (_root, _lock) = self.mutation_lock()?;
        valid_path(to)?;
        let source = self.get_metadata(id)?.context("iCloud 源文件不存在")?;
        ensure!(
            source.path != "/"
                && to != "/"
                && !to
                    .to_lowercase()
                    .starts_with(&format!("{}/", source.path.to_lowercase())),
            "无效的移动目标"
        );
        if parent(&source.path) != parent(to) && source.name != leaf(to) {
            self.checked_target(to)?;
            let intermediate = format!("{}/{}", parent(to).trim_end_matches('/'), source.name);
            let moved = self.relocate(&source, &intermediate)?;
            return self
                .relocate(&moved, to)
                .context("已移动但重命名未确认，请刷新");
        }
        self.relocate(&source, to)
    }
    fn trash(&self, entry: &MetadataEntry) -> anyhow::Result<()> {
        let snap = Snapshot::decode(&entry.remote_id, &self.binding)?;
        ensure!(
            snap.path != "/" && self.get_metadata(&entry.remote_id)?.is_some(),
            "文件版本已改变"
        );
        self.change(
            "moveItemsToTrash",
            json!({"items":[{"drivewsid":snap.id,"etag":snap.version,"clientId":snap.id}]}),
            "items",
        )?;
        ensure!(
            self.metadata(&snap.path)?.is_none(),
            "iCloud 未确认移到废纸篓"
        );
        Ok(())
    }
    pub(super) fn delete_manual(&self, id: &str) -> anyhow::Result<()> {
        let (root, _lock) = self.mutation_lock()?;
        let entry = self.get_metadata(id)?.context("iCloud 文件不存在")?;
        let recovery = if entry.is_dir {
            ensure!(
                self.list_directory(&entry.path)?.is_empty(),
                "只能移除空目录"
            );
            None
        } else {
            Some(Recovery::prepare(
                self,
                &root.dir,
                &entry.path,
                None,
                Some(&entry),
                &mut || Ok(()),
            )?)
        };
        self.trash(&entry)?;
        if let Some(r) = recovery {
            r.complete(&entry.path)?
        }
        Ok(())
    }
    fn create_file(
        &self,
        path: &str,
        source: &Path,
        progress: Progress,
    ) -> anyhow::Result<MetadataEntry> {
        let destination = self.checked_target(path)?;
        let (zone, folder) = parts(&destination)?;
        let file = File::open(source)?;
        let size = file.metadata()?.len();
        let name = leaf(path);
        let endpoint = format!("{}/ws/{zone}", self.session.docs);
        let mime = "application/octet-stream";
        progress(0, size)?;
        let request = self
            .http
            .cloud(
                &self.session,
                Method::POST,
                &format!("{endpoint}/upload/web"),
            )?
            .json(
                &json!({"filename":name,"type":"FILE","size":size.to_string(),"content_type":mime}),
            );
        let reply = parse(send(request)?)?;
        let ticket = one(&reply)?;
        let document = field(ticket, "document_id")?;
        let url = trusted_url(field(ticket, "url")?, true)?;
        let upload = Upload {
            file,
            size,
            done: 0,
            progress: progress.clone(),
        };
        let request = self
            .http
            .request(Method::POST, url)
            .header("Content-Type", mime)
            .body(Body::sized(upload, size))
            .timeout(Duration::from_secs(300));
        let result = parse(send(request)?)?;
        let receipt = &result["singleFile"];
        ensure!(
            receipt["size"].as_u64() == Some(size),
            "iCloud 上传大小未确认"
        );
        let data = json!({"receipt":field(receipt,"receipt")?,"signature":field(receipt,"fileChecksum")?,
            "reference_signature":field(receipt,"referenceChecksum")?,"wrapping_key":field(receipt,"wrappingKey")?,"size":size});
        let time = crate::state::now() * 1000;
        let update = json!({"command":"add_file","create_short_guid":true,"allow_conflict":false,
            "document_id":document,"path":{"path":name,"starting_document_id":folder},"data":data,
            "file_flags":{"is_executable":false,"is_hidden":false,"is_writable":true},"mtime":time,"btime":time});
        ensure!(
            self.checked_target(path)? == destination,
            "上传期间父目录改变"
        );
        progress(size, size)?;
        let request = self
            .http
            .cloud(
                &self.session,
                Method::POST,
                &format!("{endpoint}/update/documents"),
            )?
            .json(&update);
        let result = parse(send(request)?)?;
        let row = one(&result["results"])?;
        for item in [&result, row, &row["document"]] {
            ensure!(
                item.get("status").is_none_or(|s| s["status_code"] == 0),
                "iCloud 文件提交未确认"
            );
        }
        ensure!(
            field(&row["document"], "document_id")? == document,
            "iCloud 文件身份未确认"
        );
        self.confirm(path, &format!("FILE::{zone}::{document}"))
    }
    pub(super) fn put_manual(
        &self,
        path: &str,
        source: &Path,
        id: Option<&str>,
        version: Option<&str>,
        progress: Progress,
    ) -> anyhow::Result<MetadataEntry> {
        let (root, _lock) = self.mutation_lock()?;
        valid_path(path)?;
        ensure!(path != "/", "不能写入根目录");
        let size = fs::metadata(source)?.len();
        let mut check = || progress(0, size);
        let expected = write_recovery::snapshot(self, path, id, version)?;
        let recovery = Recovery::prepare(
            self,
            &root.dir,
            path,
            Some(source),
            expected.as_ref(),
            &mut check,
        )?;
        let edited = recovery.edited.as_ref().context("iCloud 编辑副本不存在")?;
        let mut verify = || progress(size, size);
        let entry = if let Some(old) = expected {
            // Upload and verify the replacement before touching the original.
            // Preserve both names on ambiguous results. Never retry a mutation.
            let prefix = parent(path).trim_end_matches('/');
            let new_path = format!("{prefix}/TwoDrive-{}.upload", random_secret());
            let before = format!("{prefix}/TwoDrive-{}.original", random_secret());
            recovery.state.save(
                "replacement.json",
                &json!({"target":path,"staged":new_path,"original":before}),
            )?;
            let staged = self.create_file(&new_path, edited, progress.clone())?;
            recovery.verify(self, &staged, &mut verify)?;
            write_recovery::snapshot(self, path, id, version)?;
            verify()?;
            let backup = self.relocate(&old, &before)?;
            let saved = self
                .relocate(&staged, path)
                .context("替换未确认，原件与上传件均已保留，请查看恢复目录")?;
            recovery.verify(self, &saved, &mut verify)?;
            self.trash(&backup)?;
            saved
        } else {
            let saved = self.create_file(path, edited, progress.clone())?;
            recovery.verify(self, &saved, &mut verify)?;
            saved
        };
        recovery.complete(path)?;
        Ok(entry)
    }
}
