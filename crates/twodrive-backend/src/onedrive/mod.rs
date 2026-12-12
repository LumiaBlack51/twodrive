use crate::{CloudBackend, DeltaResult};
use http::{retry_optional_request, retry_request, retry_request_checked};
use model::{GraphDeltaResponse, GraphDriveItem};
use paths::{
    encode_graph_path, graph_parent_lookup_url, split_cloud_parent_name, validate_graph_file_path,
};
use reqwest::blocking::Client;
use reqwest::header::RANGE;
use std::fs::{self};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use twodrive_core::{AppPaths, Config, MetadataEntry, TokenData, TokenStore, normalize_cloud_path};
use upload::{
    GraphUploadSession, PersistedUploadSession, UploadContents, UploadSessionStore,
    query_upload_offset, shared_upload_session_store, simple_upload_url, upload_request,
    upload_session_create_url, upload_session_file, upload_session_request_body,
    uses_upload_session, versioned_request,
};
mod auth;
pub mod browse;
mod http;
mod model;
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
        content_id: &str,
        remote_id: Option<&str>,
        if_match: Option<&str>,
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
                    && session.create_only == remote_id.is_none()
                    && session.content_id.as_deref() == Some(content_id)
                    && session.remote_id.as_deref() == remote_id
                    && session.if_match.as_deref() == if_match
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
        let url = format!(
            "https://graph.microsoft.com/v1.0/me/drive/root:/{}",
            encode_graph_path(&path)
        );
        let Some(response) = retry_optional_request(|| {
            let access_token = self.access_token()?;
            Ok(self.client.get(&url).bearer_auth(access_token))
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
        validate_graph_file_path(path)?;
        let mut file = fs::File::open(source_path)?;
        let before = file.metadata()?;
        if uses_upload_session(before.len()) {
            let contents = UploadContents::inspect(&mut file)?;
            verify_upload_source(&before, &file.metadata()?)?;
            self.upload_fragments(path, &mut file, contents, remote_id, if_match, on_progress)
        } else {
            let mut content = vec![0; before.len() as usize];
            file.read_exact(&mut content)?;
            verify_upload_source(&before, &file.metadata()?)?;
            self.upload_small(path, content, remote_id, if_match, on_progress)
        }
    }

    fn upload_snapshot_with_version(
        &self,
        path: &str,
        source: &mut dyn crate::UploadReader,
        remote_id: Option<&str>,
        if_match: Option<&str>,
        on_progress: &mut dyn FnMut(u64, u64) -> anyhow::Result<()>,
    ) -> anyhow::Result<MetadataEntry> {
        validate_graph_file_path(path)?;
        let size = source.seek(std::io::SeekFrom::End(0))?;
        source.rewind()?;
        if !uses_upload_session(size) {
            let mut content = vec![0; size as usize];
            source.read_exact(&mut content)?;
            return self.upload_small(path, content, remote_id, if_match, on_progress);
        }

        let contents = UploadContents::inspect(source)?;
        self.upload_fragments(path, source, contents, remote_id, if_match, on_progress)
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

#[cfg(test)]
mod diagnostic_tests;

impl GraphBackend {
    fn upload_small(
        &self,
        path: &str,
        content: Vec<u8>,
        remote_id: Option<&str>,
        if_match: Option<&str>,
        on_progress: &mut dyn FnMut(u64, u64) -> anyhow::Result<()>,
    ) -> anyhow::Result<MetadataEntry> {
        let size = content.len() as u64;
        let access_token = self.access_token()?;
        let url = simple_upload_url(path, remote_id);
        let item: GraphDriveItem = http::retry_file_put(remote_id.is_none(), || {
            versioned_request(
                upload_request(&self.client, &url, &access_token, None, &content),
                remote_id.is_none(),
                if_match,
                false,
            )
        })?
        .json()?;
        let uploaded = item.into_metadata_at_path(path).ok_or_else(|| {
            anyhow::anyhow!("Graph upload response did not include file metadata")
        })?;
        on_progress(size, size)?;
        Ok(uploaded)
    }

    fn upload_fragments(
        &self,
        path: &str,
        source: &mut dyn crate::UploadReader,
        contents: UploadContents,
        remote_id: Option<&str>,
        if_match: Option<&str>,
        on_progress: &mut dyn FnMut(u64, u64) -> anyhow::Result<()>,
    ) -> anyhow::Result<MetadataEntry> {
        validate_graph_file_path(path)?;
        let size = contents.size;
        let session_key = normalize_cloud_path(path);
        let persisted =
            self.matching_upload_session(&session_key, size, &contents.id, remote_id, if_match)?;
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
            let body = upload_session_request_body(remote_id.is_none());
            let session: GraphUploadSession = retry_request(|| {
                let builder = self
                    .client
                    .post(&create_url)
                    .bearer_auth(&access_token)
                    .json(&body);
                versioned_request(builder, remote_id.is_none(), if_match, true)
            })?
            .json()?;
            self.save_upload_session(
                session_key.clone(),
                PersistedUploadSession {
                    upload_url: session.upload_url.clone(),
                    source_size: size,
                    create_only: remote_id.is_none(),
                    content_id: Some(contents.id.clone()),
                    remote_id: remote_id.map(str::to_string),
                    if_match: if_match.map(str::to_string),
                },
            )?;
            (session.upload_url, 0)
        };

        let result = upload_session_file(
            &self.client,
            &upload_url,
            path,
            source,
            &contents,
            initial_offset,
            on_progress,
        );
        if result.is_ok() {
            let _ = self.remove_upload_session(&session_key);
        }
        result
    }
}

fn verify_upload_source(before: &fs::Metadata, after: &fs::Metadata) -> anyhow::Result<()> {
    anyhow::ensure!(
        before.len() == after.len() && before.modified()? == after.modified()?,
        "local file changed while identifying upload"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        anyhow::ensure!(
            (before.ctime(), before.ctime_nsec()) == (after.ctime(), after.ctime_nsec()),
            "local file changed while identifying upload"
        );
    }
    Ok(())
}
