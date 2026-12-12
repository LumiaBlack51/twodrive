//! DriveWS listings identify objects. DocWS transfers use their object ID
//! and zone, never a path or a caller supplied download address.
use super::transport::{parse, send, success, trusted_url};
use super::*;
use reqwest::Method;
pub(super) const ROOT: &str = "FOLDER::com.apple.CloudDocs::root";
pub(super) fn parts(id: &str) -> anyhow::Result<(&str, &str)> {
    let mut parts = id.split("::");
    let _kind = parts.next();
    let zone = parts.next().context("缺少 iCloud 区域")?;
    let document = parts.next().context("缺少 iCloud 文件标识")?;
    ensure!(
        parts.next().is_none()
            && !document.is_empty()
            && zone.len() <= 255
            && !matches!(zone, "" | "." | "..")
            && zone
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-_~".contains(&b)),
        "无效的 iCloud 标识"
    );
    Ok((zone, document))
}
pub(super) fn parent(path: &str) -> &str {
    path.rsplit_once('/')
        .map(|p| p.0)
        .filter(|p| !p.is_empty())
        .unwrap_or("/")
}
fn stamp(row: &Value, key: &str) -> Option<i64> {
    time::OffsetDateTime::parse(
        row[key].as_str()?,
        &time::format_description::well_known::Rfc3339,
    )
    .ok()
    .map(|t| t.unix_timestamp())
}
fn entries(
    session: &Session,
    path: &str,
    folder: &str,
    result: &Value,
) -> anyhow::Result<Vec<MetadataEntry>> {
    let response = one(result)?;
    ensure!(
        field(response, "drivewsid")? == folder
            && response.get("status").is_none_or(|s| s == "OK")
            && response["partialData"] != true
            && response["hasMore"] != true,
        "iCloud 目录不可用或不完整"
    );
    let rows = match response.get("items") {
        Some(Value::Array(rows)) => rows.as_slice(),
        None | Some(Value::Null) if response["numberOfItems"] == 0 => &[],
        _ => bail!("iCloud 未返回完整目录"),
    };
    ensure!(
        rows.len() <= 100000
            && response
                .get("numberOfItems")
                .is_none_or(|v| v.as_u64() == Some(rows.len() as u64)),
        "iCloud 返回了部分目录"
    );
    let mut names = HashSet::new();
    let mut ids = HashSet::new();
    rows.iter()
        .map(|row| {
            let id = field(row, "drivewsid")?;
            parts(id)?;
            ensure!(
                id != folder && ids.insert(id) && row.get("parentId").is_none_or(|p| p == folder),
                "iCloud 目录身份不匹配"
            );
            let mut name = field(row, "name")?.to_owned();
            if let Some(extension) = row["extension"].as_str().filter(|s| !s.is_empty()) {
                name.push('.');
                name.push_str(extension);
            }
            ensure!(
                !name.contains('/') && names.insert(name.to_lowercase()),
                "iCloud 文件名重复或越界"
            );
            let path = format!("{}/{}", path.trim_end_matches('/'), name);
            valid_path(&path)?;
            let directory = match field(row, "type")? {
                "FOLDER" | "APP_CONTAINER" | "APP_LIBRARY" => true,
                "FILE" => false,
                _ => bail!("暂不支持此 iCloud 对象类型，未发布部分目录"),
            };
            let size = if directory {
                0
            } else {
                row["size"].as_u64().context("无效的 iCloud 文件大小")?
            };
            let version = field(row, "etag")?.to_owned();
            let snapshot = Snapshot {
                binding: session.binding.clone(),
                id: id.to_owned(),
                path: path.clone(),
                size,
                version: version.clone(),
                directory,
            };
            let modified = stamp(row, "dateModified")
                .or_else(|| stamp(row, "dateChanged"))
                .unwrap_or_default();
            let mut m = if directory {
                MetadataEntry::new_dir(snapshot.encode()?, path, modified, version)
            } else {
                MetadataEntry::new_file(snapshot.encode()?, path, size, modified, version)
            };
            m.created_unix = stamp(row, "dateCreated");
            Ok(m)
        })
        .collect()
}
pub(super) fn one(v: &Value) -> anyhow::Result<&Value> {
    match v.as_array().map(Vec::as_slice) {
        Some([value]) => Ok(value),
        _ => bail!("iCloud 响应缺失或不唯一"),
    }
}
pub(super) fn listing(
    http: &Http,
    session: &Session,
    path: &str,
    check: &mut dyn FnMut() -> anyhow::Result<()>,
) -> anyhow::Result<(String, Vec<MetadataEntry>)> {
    valid_path(path)?;
    ensure!(path.matches('/').count() <= 128, "iCloud 目录层级过深");
    let mut id = ROOT.to_string();
    let mut canonical = String::from("/");
    let mut parts = path.split('/').filter(|s| !s.is_empty());
    loop {
        check()?;
        let request = http
            .cloud(
                session,
                Method::POST,
                &format!("{}/retrieveItemDetailsInFolders", session.drive),
            )?
            .json(&json!([{"drivewsid":id,"partialData":false,"includeHierarchy":false}]));
        let response = parse(send(request)?)?;
        check()?;
        let children = entries(session, &canonical, &id, &response)?;
        let Some(name) = parts.next() else {
            return Ok((id, children));
        };
        let child = children
            .iter()
            .find(|m| m.is_dir && m.name.eq_ignore_ascii_case(name))
            .context("iCloud 目录不存在")?;
        id = Snapshot::decode(&child.remote_id, &session.binding)?.id;
        canonical = child.path.clone();
    }
}
pub(super) fn list(
    http: &Http,
    session: &Session,
    path: &str,
    check: &mut dyn FnMut() -> anyhow::Result<()>,
) -> anyhow::Result<Vec<MetadataEntry>> {
    Ok(listing(http, session, path, check)?.1)
}
impl ICloudDrive {
    pub(super) fn metadata(&self, path: &str) -> anyhow::Result<Option<MetadataEntry>> {
        valid_path(path)?;
        if path == "/" {
            return Ok(Some(MetadataEntry::new_dir(ROOT, "/", 0, "root")));
        }
        Ok(self
            .list_directory(parent(path))?
            .into_iter()
            .find(|m| m.path.eq_ignore_ascii_case(path)))
    }
    pub(super) fn download_snapshot_bytes(
        &self,
        snapshot: &Snapshot,
        writer: &mut dyn Write,
        progress: &mut dyn FnMut(u64) -> anyhow::Result<()>,
    ) -> anyhow::Result<u64> {
        progress(0)?;
        let (zone, id) = parts(&snapshot.id)?;
        let request = self
            .http
            .cloud(
                &self.session,
                Method::GET,
                &format!("{}/ws/{zone}/download/by_id", self.session.docs),
            )?
            .query(&[("document_id", id)]);
        let token = parse(send(request)?)?;
        ensure!(
            token.get("document_id").is_none_or(|d| d == id),
            "iCloud 下载对象不符"
        );
        let url = trusted_url(field(&token["data_token"], "url")?, true)?;
        // A signed file URL does not need the user's account cookies.
        progress(0)?;
        let mut response = success(send(
            self.http
                .request(Method::GET, url)
                .timeout(Duration::from_secs(300)),
        )?)?;
        ensure!(
            response.content_length().is_none_or(|n| n == snapshot.size),
            "iCloud 下载大小不符"
        );
        let mut buf = [0u8; 65536];
        let mut count = 0u64;
        loop {
            let n = response
                .read(&mut buf)
                .map_err(|_| anyhow::anyhow!("iCloud 下载中断"))?;
            if n == 0 {
                break;
            }
            count = count
                .checked_add(n as u64)
                .filter(|n| *n <= snapshot.size)
                .context("iCloud 下载超出限制")?;
            writer.write_all(&buf[..n])?;
            progress(count)?;
        }
        ensure!(count == snapshot.size, "iCloud 下载不完整");
        Ok(count)
    }
}
