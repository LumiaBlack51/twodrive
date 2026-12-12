use crate::{CloudBackend, DeltaResult};
use http::{retry_optional_request, retry_request, retry_request_checked};
use model::{GraphDeltaResponse, GraphDriveItem};
use paths::{
    encode_graph_path, graph_parent_lookup_url, split_cloud_parent_name, validate_graph_file_path,
};
use reqwest::blocking::Client;
use reqwest::header::{IF_MATCH, RANGE};
use std::fs::{self};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use twodrive_core::{AppPaths, Config, MetadataEntry, TokenData, TokenStore, normalize_cloud_path};
use upload::{
    GraphUploadSession, PersistedUploadSession, UploadSessionStore, query_upload_offset,
    shared_upload_session_store, simple_upload_url, upload_request, upload_session_create_url,
    upload_session_file, uses_upload_session,
};
mod auth;
pub mod browse;
mod desktop;
mod http;
mod integrity;
pub use integrity::{FileIntegrity, IntegrityRequest, QuickXorHash};
mod model;
mod namespace;
mod paths;
pub mod readonly;
mod upload;

#[derive(Debug)]
pub struct GraphBackend {
    config: Config,
    token_store: TokenStore,
    token: Mutex<TokenData>,
    client: Client,
    browse_client: Client,
    browse_retry_until: Mutex<Option<Instant>>,
    #[cfg(test)]
    test_endpoint: Option<String>,
    upload_sessions_path: PathBuf,
    upload_sessions: Arc<Mutex<UploadSessionStore>>,
    control_permanent_delete_unavailable: std::sync::atomic::AtomicBool,
    control_folders: Mutex<std::collections::HashMap<String, (Instant, String)>>,
}

#[derive(Clone, Copy)]
struct DeltaLimits {
    pages: usize,
    items: usize,
    page_bytes: u64,
    total_bytes: u64,
}

// Match stage_delta's page count. Ordinary delta responses include additional
// Graph fields, so allow larger pages but bound the whole in-memory scan.
const DELTA_LIMITS: DeltaLimits = DeltaLimits {
    pages: 100_000,
    items: 2_000_000,
    page_bytes: 16 * 1024 * 1024,
    total_bytes: 2 * 1024 * 1024 * 1024,
};

impl GraphBackend {
    pub fn from_paths(paths: &AppPaths) -> anyhow::Result<Self> {
        let config = Config::load_or_create(paths)?;
        config.validate_graph_login()?;
        let token_store = TokenStore::new(paths.token_path.clone());
        let token = token_store
            .load()?
            .ok_or_else(|| anyhow::anyhow!("not logged in; run twodrive login first"))?;
        let upload_sessions_path = paths.data_dir.join("upload-sessions.json");
        let upload_sessions = shared_upload_session_store(&upload_sessions_path)?;

        Ok(Self {
            #[cfg(test)]
            test_endpoint: None,
            config,
            token_store,
            token: Mutex::new(token),
            browse_retry_until: Mutex::new(None),
            browse_client: Client::builder()
                .user_agent("twodrive/0.2.10")
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(20))
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            client: Client::builder()
                .user_agent("twodrive/0.1")
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(60))
                .redirect(reqwest::redirect::Policy::limited(10))
                .build()?,
            upload_sessions_path,
            upload_sessions,
            control_permanent_delete_unavailable: std::sync::atomic::AtomicBool::new(false),
            control_folders: Mutex::new(std::collections::HashMap::new()),
        })
    }

    fn list_delta_bounded(
        &self,
        delta_link: Option<&str>,
        mut limits: DeltaLimits,
        check: &mut dyn FnMut() -> anyhow::Result<()>,
    ) -> anyhow::Result<DeltaResult> {
        use sha2::{Digest, Sha256};
        let mut seen = std::collections::HashSet::new();
        let mut url = delta_link
            .map(str::to_string)
            .unwrap_or_else(|| "https://graph.microsoft.com/v1.0/me/drive/root/delta".to_string());
        let mut result = DeltaResult::default();
        let started = Instant::now();

        loop {
            check()?;
            anyhow::ensure!(seen.len() < limits.pages, "delta_page_limit");
            let target = browse::trusted_graph(&url)?;
            // Continuations contain private tokens. Keep only a fixed-size
            // fingerprint and never put a URL or response body in an error.
            anyhow::ensure!(
                seen.insert(Sha256::digest(target.as_str().as_bytes())),
                "delta_continuation_loop"
            );
            let page = seen.len();
            let page_started = Instant::now();
            eprintln!("twodrive: requesting OneDrive delta metadata page={page}");
            let max = limits.page_bytes.min(limits.total_bytes);
            anyhow::ensure!(max > 0, "delta_response_too_large");
            let mut bytes = Vec::new();
            self.get_checked(&url, check)?
                .take(max + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| anyhow::anyhow!("delta_read_failed"))?;
            check()?;
            anyhow::ensure!(bytes.len() as u64 <= max, "delta_response_too_large");
            limits.total_bytes -= bytes.len() as u64;
            let body: GraphDeltaResponse = serde_json::from_slice(&bytes)
                .map_err(|_| anyhow::anyhow!("invalid_delta_page"))?;
            let item_count = body.value.len();
            anyhow::ensure!(item_count <= limits.items, "delta_item_limit");
            limits.items -= item_count;
            for item in body.value {
                if item.deleted.is_some() {
                    result.deleted_remote_ids.push(item.id);
                    continue;
                }

                let Some(entry) = item.into_metadata() else {
                    continue;
                };
                result.entries.push(entry);
            }
            eprintln!(
                "twodrive: received OneDrive delta page={page} items={item_count} elapsed_ms={}",
                page_started.elapsed().as_millis()
            );

            if let Some(next) = body.next_link {
                url = next;
                continue;
            }
            let cursor = body
                .delta_link
                .ok_or_else(|| anyhow::anyhow!("delta_missing_cursor"))?;
            browse::trusted_graph(&cursor)?;
            check()?;
            result.delta_link = Some(cursor);
            break;
        }
        eprintln!(
            "twodrive: completed OneDrive delta pages={} entries={} deleted={} elapsed_ms={}",
            seen.len(),
            result.entries.len(),
            result.deleted_remote_ids.len(),
            started.elapsed().as_millis()
        );

        Ok(result)
    }

    fn matching_upload_session(
        &self,
        key: &str,
        source_size: u64,
        source_modified_unix: i64,
        remote_id: Option<&str>,
        if_match: Option<&str>,
        source_digest: &str,
    ) -> anyhow::Result<Option<PersistedUploadSession>> {
        let sessions = self
            .upload_sessions
            .lock()
            .map_err(|_| anyhow::anyhow!("upload session store lock is poisoned"))?;
        Ok(sessions
            .sessions
            .get(key)
            .filter(|session| {
                session.source_size == source_size
                    && session.source_modified_unix == source_modified_unix
                    && session.remote_id.as_deref() == remote_id
                    && session.if_match.as_deref() == if_match
                    && session.source_digest.as_deref() == Some(source_digest)
            })
            .cloned())
    }

    fn save_upload_session(
        &self,
        key: String,
        session: PersistedUploadSession,
    ) -> anyhow::Result<()> {
        let mut sessions = self
            .upload_sessions
            .lock()
            .map_err(|_| anyhow::anyhow!("upload session store lock is poisoned"))?;
        sessions.sessions.insert(key, session);
        sessions.save(&self.upload_sessions_path)
    }

    fn remove_upload_session(&self, key: &str) -> anyhow::Result<()> {
        let mut sessions = self
            .upload_sessions
            .lock()
            .map_err(|_| anyhow::anyhow!("upload session store lock is poisoned"))?;
        if sessions.sessions.remove(key).is_some() {
            sessions.save(&self.upload_sessions_path)?;
        }
        Ok(())
    }

    #[cfg(test)]
    fn test_get_url(&self, url: &str) -> String {
        match &self.test_endpoint {
            Some(base) => format!(
                "{base}{}",
                url.strip_prefix("https://graph.microsoft.com").unwrap()
            ),
            None => url.to_owned(),
        }
    }

    fn get_with_retry(&self, url: &str) -> anyhow::Result<reqwest::blocking::Response> {
        self.get_checked(url, &mut || Ok(()))
    }

    fn get_checked(
        &self,
        url: &str,
        check: &mut dyn FnMut() -> anyhow::Result<()>,
    ) -> anyhow::Result<reqwest::blocking::Response> {
        #[cfg(test)]
        let url = self.test_get_url(url);
        #[cfg(test)]
        let url = url.as_str();
        let access_token = self.access_token()?;
        retry_request_checked(|| self.client.get(url).bearer_auth(&access_token), check)
    }

    fn get_range_with_retry(
        &self,
        url: &str,
        start: u64,
        end: u64,
        check: &mut dyn FnMut() -> anyhow::Result<()>,
    ) -> anyhow::Result<reqwest::blocking::Response> {
        check()?;
        #[cfg(test)]
        let url = self.test_get_url(url);
        #[cfg(test)]
        let url = url.as_str();
        let access_token = self.access_token()?;
        let range = format!("bytes={start}-{end}");
        retry_request_checked(
            || {
                self.client
                    .get(url)
                    .bearer_auth(&access_token)
                    .header(RANGE, range.clone())
            },
            check,
        )
    }
}

// A same-length file assembled from two copies of the first chunk would
// pass the metadata and final length checks. Validate each response before
// appending it. Only the first request may fall back to a complete HTTP 200.
fn response_limit(
    response: &reqwest::blocking::Response,
    start: u64,
    end: u64,
    size: u64,
) -> Option<u64> {
    let field = response.headers().get_all(reqwest::header::CONTENT_RANGE);
    let mut headers = field.iter();
    if response.status() == reqwest::StatusCode::OK && start == 0 && headers.next().is_none() {
        return Some(size);
    }
    if response.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        return None;
    }
    let (unit, spec) = headers.next()?.to_str().ok()?.split_once(' ')?;
    if headers.next().is_some() || !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (range, total) = spec.split_once('/')?;
    let (first, last) = range.split_once('-')?;
    let last = last.parse::<u64>().ok()?;
    (first.parse::<u64>().ok()? == start
        && (start..=end).contains(&last)
        && (total == "*" || total.parse::<u64>().ok()? == size))
        .then(|| last + 1)
}

impl CloudBackend for GraphBackend {
    fn list_all(&self) -> anyhow::Result<Vec<MetadataEntry>> {
        Ok(self.list_delta(None)?.entries)
    }

    fn get_metadata(&self, remote_id: &str) -> anyhow::Result<Option<MetadataEntry>> {
        let url = format!("https://graph.microsoft.com/v1.0/me/drive/items/{remote_id}");
        let Some(response) = retry_optional_request(|| {
            let access_token = self.access_token()?;
            Ok(self.client.get(&url).bearer_auth(access_token))
        })?
        else {
            return Ok(None);
        };
        let item: GraphDriveItem = response.json()?;
        Ok(item.into_metadata())
    }

    fn get_metadata_by_path(&self, path: &str) -> anyhow::Result<Option<MetadataEntry>> {
        let path = normalize_cloud_path(path);
        let url = graph_parent_lookup_url(&path);
        #[cfg(test)]
        let url = self
            .test_endpoint
            .as_ref()
            .map(|base| format!("{base}{}", &url["https://graph.microsoft.com".len()..]))
            .unwrap_or(url);
        let Some(response) = retry_optional_request(|| {
            let access_token = self.access_token()?;
            Ok(self.client.get(url.as_str()).bearer_auth(access_token))
        })?
        else {
            return Ok(None);
        };
        let item: GraphDriveItem = response.json()?;
        Ok(item.into_metadata_at_path(&path))
    }

    fn list_delta(&self, delta_link: Option<&str>) -> anyhow::Result<DeltaResult> {
        self.list_delta_checked(delta_link, &mut || Ok(()))
    }

    fn list_delta_checked(
        &self,
        delta_link: Option<&str>,
        check: &mut dyn FnMut() -> anyhow::Result<()>,
    ) -> anyhow::Result<DeltaResult> {
        self.list_delta_bounded(delta_link, DELTA_LIMITS, check)
    }

    fn download(&self, remote_id: &str) -> anyhow::Result<Vec<u8>> {
        let url = format!("https://graph.microsoft.com/v1.0/me/drive/items/{remote_id}/content");
        let bytes = self.get_with_retry(&url)?.bytes()?;
        Ok(bytes.to_vec())
    }

    fn download_to(
        &self,
        remote_id: &str,
        writer: &mut dyn Write,
        on_progress: &mut dyn FnMut(u64) -> anyhow::Result<()>,
    ) -> anyhow::Result<u64> {
        let url = format!("https://graph.microsoft.com/v1.0/me/drive/items/{remote_id}/content");
        let mut response = self.get_with_retry(&url)?;
        let mut buffer = [0_u8; 128 * 1024];
        let mut bytes_done = 0_u64;

        loop {
            let read = response.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            writer.write_all(&buffer[..read])?;
            bytes_done += read as u64;
            on_progress(bytes_done)?;
        }

        Ok(bytes_done)
    }

    fn download_sized_to(
        &self,
        remote_id: &str,
        size: u64,
        writer: &mut dyn Write,
        on_progress: &mut dyn FnMut(u64) -> anyhow::Result<()>,
    ) -> anyhow::Result<u64> {
        if size == 0 {
            return Ok(0);
        }

        const RANGE_CHUNK: u64 = 4 * 1024 * 1024;
        let url = format!("https://graph.microsoft.com/v1.0/me/drive/items/{remote_id}/content");
        let mut buffer = [0_u8; 128 * 1024];
        let mut bytes_done = 0_u64;

        while bytes_done < size {
            let start = bytes_done;
            let end = start.saturating_add(RANGE_CHUNK - 1).min(size - 1);
            let mut response =
                self.get_range_with_retry(&url, start, end, &mut || on_progress(bytes_done))?;

            let limit = response_limit(&response, start, end, size);
            loop {
                on_progress(bytes_done)?;
                let read = response.read(&mut buffer)?;
                if read == 0 {
                    break;
                }
                let stop = limit.ok_or_else(|| anyhow::anyhow!("invalid_content_range"))?;
                anyhow::ensure!(read as u64 <= stop - bytes_done, "invalid_content_length");
                writer.write_all(&buffer[..read])?;
                bytes_done += read as u64;
                on_progress(bytes_done)?;
            }
            // A short, nonempty response resumes at the next byte. A 2xx
            // followed by immediate EOF cannot advance this range.
            anyhow::ensure!(bytes_done > start, "download_range_no_progress");
            anyhow::ensure!(Some(bytes_done) == limit, "invalid_content_length");
        }

        Ok(bytes_done)
    }

    fn upload(&self, path: &str, content: Vec<u8>) -> anyhow::Result<MetadataEntry> {
        validate_graph_file_path(path)?;
        let access_token = self.access_token()?;
        let url = format!(
            "https://graph.microsoft.com/v1.0/me/drive/root:/{}:/content",
            encode_graph_path(path)
        );
        let item: GraphDriveItem =
            retry_request(|| upload_request(&self.client, &url, &access_token, None, &content))?
                .json()?;
        item.into_metadata_at_path(path)
            .ok_or_else(|| anyhow::anyhow!("Graph upload response did not include file metadata"))
    }

    fn upload_file_with_version(
        &self,
        path: &str,
        source_path: &Path,
        remote_id: Option<&str>,
        if_match: Option<&str>,
        on_progress: &mut dyn FnMut(u64, u64) -> anyhow::Result<()>,
    ) -> anyhow::Result<MetadataEntry> {
        self.upload_file_with_policy(path, source_path, remote_id, if_match, on_progress, false)
    }

    fn upload_with_etag(
        &self,
        path: &str,
        content: Vec<u8>,
        if_match: Option<&str>,
    ) -> anyhow::Result<MetadataEntry> {
        validate_graph_file_path(path)?;
        let access_token = self.access_token()?;
        let url = format!(
            "https://graph.microsoft.com/v1.0/me/drive/root:/{}:/content",
            encode_graph_path(path)
        );
        let item: GraphDriveItem = retry_request(|| {
            upload_request(&self.client, &url, &access_token, if_match, &content)
        })?
        .json()?;
        item.into_metadata_at_path(path)
            .ok_or_else(|| anyhow::anyhow!("Graph upload response did not include file metadata"))
    }

    fn create_folder(&self, path: &str) -> anyhow::Result<MetadataEntry> {
        validate_graph_file_path(path)?;
        let access_token = self.access_token()?;
        let (parent_path, name) = split_cloud_parent_name(path)?;
        let url = if parent_path == "/" {
            "https://graph.microsoft.com/v1.0/me/drive/root/children".to_string()
        } else {
            format!(
                "https://graph.microsoft.com/v1.0/me/drive/root:/{}:/children",
                encode_graph_path(&parent_path)
            )
        };
        let body = serde_json::json!({
            "name": name,
            "folder": {},
            "@microsoft.graph.conflictBehavior": "fail"
        });
        let item: GraphDriveItem = retry_request(|| {
            self.client
                .post(&url)
                .bearer_auth(&access_token)
                .json(&body)
        })?
        .json()?;
        item.into_metadata_at_path(path)
            .ok_or_else(|| anyhow::anyhow!("Graph create folder response did not include metadata"))
    }

    fn rename(&self, remote_id: &str, new_path: &str) -> anyhow::Result<MetadataEntry> {
        validate_graph_file_path(new_path)?;
        let access_token = self.access_token()?;
        let (parent_path, name) = split_cloud_parent_name(new_path)?;
        let parent_url = graph_parent_lookup_url(&parent_path);
        let parent: GraphDriveItem = self.get_with_retry(&parent_url)?.json()?;
        let body = serde_json::json!({
            "name": name,
            "parentReference": {
                "id": parent.id
            }
        });
        let url = format!("https://graph.microsoft.com/v1.0/me/drive/items/{remote_id}");
        let item: GraphDriveItem = retry_request(|| {
            self.client
                .patch(&url)
                .bearer_auth(&access_token)
                .json(&body)
        })?
        .json()?;
        item.into_metadata_at_path(new_path)
            .ok_or_else(|| anyhow::anyhow!("Graph rename response did not include metadata"))
    }

    fn delete(&self, remote_id: &str) -> anyhow::Result<()> {
        let url = format!("https://graph.microsoft.com/v1.0/me/drive/items/{remote_id}");
        http::retry_optional_request_named(
            crate::diagnostics::RequestOperation::DriveItemDelete,
            || {
                let access_token = self.access_token()?;
                Ok(self.client.delete(&url).bearer_auth(access_token))
            },
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod progress_tests;
#[cfg(test)]
mod tests;

// Interpret structured Graph conflicts and retain legacy 412 message support.
pub(crate) fn is_conflict_error(err: &anyhow::Error) -> bool {
    if let Some(failure) = err.downcast_ref::<crate::diagnostics::RequestFailure>() {
        return failure.operation == crate::diagnostics::RequestOperation::Graph
            && (failure.status == 412
                || (failure.status == 409
                    && [failure.code, failure.inner_code].contains(&"nameAlreadyExists")));
    }
    let text = err.to_string();
    text.contains("HTTP 412") || text.contains("Precondition Failed")
}

mod control;

impl GraphBackend {
    /// Provider contract: new objects fail on a name race; existing objects require a version.
    pub fn upload_desktop_file(
        &self,
        path: &str,
        source: &Path,
        remote_id: Option<&str>,
        version: Option<&str>,
        progress: &mut dyn FnMut(u64, u64) -> anyhow::Result<()>,
    ) -> anyhow::Result<MetadataEntry> {
        self.upload_file_with_policy(path, source, remote_id, version, progress, true)
    }

    /// Resume only a previously persisted create-only session. The caller must
    /// first match the immutable source to its durable upload-intent digest.
    /// Never adopt an existing nonempty item or create a replacement session.
    pub fn resume_desktop_create_upload(
        &self,
        path: &str,
        source: &Path,
        progress: &mut dyn FnMut(u64, u64) -> anyhow::Result<()>,
    ) -> anyhow::Result<Option<MetadataEntry>> {
        validate_graph_file_path(path)?;
        let key = normalize_cloud_path(path);
        let size = fs::metadata(source)?.len();
        let saved = self
            .upload_sessions
            .lock()
            .map_err(|_| anyhow::anyhow!("upload session store lock is poisoned"))?
            .sessions
            .get(&key)
            .cloned();
        let Some(saved) = saved.filter(|s| {
            s.create_only
                && s.remote_id.is_none()
                && s.if_match.is_none()
                && s.source_size == size
                && size > 0
        }) else {
            return Ok(None);
        };
        let mut contents = upload::UploadContents::inspect(source, size)?;
        if saved.source_digest.as_deref() != Some(contents.digest.as_str()) {
            return Ok(None);
        }
        let Some(item) = self.get_metadata_by_path(path)? else {
            return Ok(None);
        };
        if item.is_dir || item.size != 0 {
            return Ok(None);
        }
        let Some(offset) = query_upload_offset(&self.client, &saved.upload_url)
            .map_err(|_| anyhow::anyhow!("无法检查原上传会话，请稍后重试"))?
            .filter(|offset| *offset < size)
        else {
            return Ok(None);
        };
        let uploaded = upload_session_file(
            &self.client,
            &saved.upload_url,
            path,
            &mut contents,
            offset,
            progress,
        )
        .map_err(|_| anyhow::anyhow!("原上传会话续传失败，请检查网络和备份状态"))?;
        self.remove_upload_session(&key)?;
        Ok(Some(uploaded))
    }

    fn upload_file_with_policy(
        &self,
        path: &str,
        source_path: &Path,
        remote_id: Option<&str>,
        if_match: Option<&str>,
        on_progress: &mut dyn FnMut(u64, u64) -> anyhow::Result<()>,
        strict: bool,
    ) -> anyhow::Result<MetadataEntry> {
        validate_graph_file_path(path)?;
        let source_metadata = fs::metadata(source_path)?;
        let size = source_metadata.len();
        let create_only = remote_id.is_none();
        if strict || create_only {
            anyhow::ensure!(
                if_match.is_none_or(|v| !v.trim().is_empty() && v != "*"),
                "conditional upload requires a concrete version"
            );
            anyhow::ensure!(
                remote_id.is_some() == if_match.is_some(),
                "conditional upload identity/version mismatch"
            );
        }
        if !uses_upload_session(size) {
            let access_token = self.access_token()?;
            let url = simple_upload_url(path, remote_id);
            #[cfg(test)]
            let url = self
                .test_endpoint
                .as_ref()
                .map(|base| format!("{base}{}", &url["https://graph.microsoft.com".len()..]))
                .unwrap_or(url);
            let content = fs::read(source_path)?;
            let item: GraphDriveItem = http::retry_file_put(remote_id.is_none(), || {
                let request = upload_request(&self.client, &url, &access_token, if_match, &content);
                if create_only {
                    request
                        .query(&[("@microsoft.graph.conflictBehavior", "fail")])
                        .header("If-None-Match", "*")
                } else {
                    request
                }
            })?
            .json()?;
            let uploaded = item.into_metadata_at_path(path).ok_or_else(|| {
                anyhow::anyhow!("Graph upload response did not include file metadata")
            })?;
            on_progress(size, size)?;
            return Ok(uploaded);
        }

        let source_modified_unix = source_metadata
            .modified()
            .ok()
            .and_then(|value| value.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|value| value.as_secs() as i64)
            .unwrap_or_default();
        let session_key = normalize_cloud_path(path);
        let mut contents = upload::UploadContents::inspect(source_path, size)?;
        let persisted = self
            .matching_upload_session(
                &session_key,
                size,
                source_modified_unix,
                remote_id,
                if_match,
                &contents.digest,
            )?
            .filter(|session| session.create_only == create_only);
        let resumed = match persisted {
            Some(session) => query_upload_offset(&self.client, &session.upload_url)?
                .filter(|offset| *offset < size)
                .map(|offset| (session.upload_url, offset)),
            None => None,
        };
        let (upload_url, initial_offset) = if let Some(resumed) = resumed {
            resumed
        } else {
            let _ = self.remove_upload_session(&session_key);
            let access_token = self.access_token()?;
            let (parent_path, name) = split_cloud_parent_name(path)?;
            let parent_id = if remote_id.is_none() {
                let parent_url = graph_parent_lookup_url(&parent_path);
                let parent: GraphDriveItem = self.get_with_retry(&parent_url)?.json()?;
                Some(parent.id)
            } else {
                None
            };
            let create_url = upload_session_create_url(remote_id, parent_id.as_deref(), &name)?;
            let body = upload::upload_session_request_body_for(create_only);
            let session: GraphUploadSession = retry_request(|| {
                let builder = self
                    .client
                    .post(&create_url)
                    .bearer_auth(&access_token)
                    .json(&body);
                if let Some(etag) = if_match.filter(|etag| !etag.trim().is_empty()) {
                    builder.header(IF_MATCH, etag.to_string())
                } else if create_only {
                    builder.header("If-None-Match", "*")
                } else {
                    builder
                }
            })?
            .json()?;
            self.save_upload_session(
                session_key.clone(),
                PersistedUploadSession {
                    upload_url: session.upload_url.clone(),
                    source_size: size,
                    source_modified_unix,
                    remote_id: remote_id.map(str::to_string),
                    if_match: if_match.map(str::to_string),
                    create_only,
                    source_digest: Some(contents.digest.clone()),
                },
            )?;
            (session.upload_url, 0)
        };

        let result = upload_session_file(
            &self.client,
            &upload_url,
            path,
            &mut contents,
            initial_offset,
            on_progress,
        );
        if result.is_ok() {
            let _ = self.remove_upload_session(&session_key);
        }
        result
    }
}

#[cfg(test)]
mod diagnostic_tests;
