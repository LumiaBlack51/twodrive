//! OneDrive sharing. Only explicit clipboard actions return a URL.
//! Never log raw requests, permissions, Graph errors, or continuation URLs.
use super::{GraphBackend, browse, paths};
use anyhow::{Result, anyhow, ensure};
use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::Read;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use twodrive_core::{Database, FileState, normalize_cloud_path};
use url::Url;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShareRequest {
    path: String,
    target: Option<String>,
    command: Command,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
enum Command {
    List,
    Create {
        scope: String,
        role: Role,
        password: Option<String>,
        expires: Option<String>,
    },
    Grant {
        email: String,
        role: Role,
    },
    Copy {
        key: String,
    },
    Change {
        key: String,
        role: Role,
    },
    Revoke {
        key: String,
    },
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Role {
    Read,
    Write,
}

impl Role {
    fn name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
        }
    }
    fn link(self) -> &'static str {
        match self {
            Self::Read => "view",
            Self::Write => "edit",
        }
    }
}

fn fingerprint(value: &Value) -> String {
    format!("{:x}", Sha256::digest(value.to_string()))
}

fn text<'a>(value: &'a Value, field: &str) -> Result<&'a str> {
    value[field]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("invalid_graph_metadata"))
}

fn web_url(value: &Value) -> Result<&str> {
    let raw = text(value, "webUrl")?;
    ensure!(
        !raw.chars().any(char::is_whitespace)
            && Url::parse(raw).is_ok_and(|url| url.scheme() == "https"
                && url.has_host()
                && url.username().is_empty()
                && url.password().is_none()),
        "invalid_graph_metadata"
    );
    Ok(raw)
}

fn timestamp(s: &str) -> Result<OffsetDateTime> {
    OffsetDateTime::parse(s, &Rfc3339).map_err(|_| anyhow!("invalid_expiration"))
}

fn expiration(p: &Value) -> Result<Option<&str>> {
    if p["expirationDateTime"].is_null() {
        return Ok(None);
    }
    let s = text(p, "expirationDateTime")?;
    let t = timestamp(s)?;
    Ok((t.year() != 1).then_some(s))
}

fn role(p: &Value) -> &str {
    match p["roles"].as_array().map(Vec::as_slice) {
        Some([v]) => v.as_str().unwrap_or("unknown"),
        _ => "unknown",
    }
}

fn recipient(p: &Value) -> Option<&str> {
    [
        "/invitation/email",
        "/grantedToV2/user/email",
        "/grantedToV2/siteUser/email",
        "/grantedTo/user/email",
        "/grantedToV2/user/displayName",
        "/grantedToV2/siteUser/displayName",
        "/grantedTo/user/displayName",
    ]
    .iter()
    .find_map(|path| p.pointer(path)?.as_str().filter(|s| !s.is_empty()))
}

fn people(p: &Value) -> String {
    let identities = p["grantedToIdentitiesV2"]
        .as_array()
        .or_else(|| p["grantedToIdentities"].as_array());
    identities
        .into_iter()
        .flatten()
        .filter_map(|v| {
            [
                "/user/email",
                "/siteUser/email",
                "/user/displayName",
                "/siteUser/displayName",
            ]
            .iter()
            .find_map(|key| v.pointer(key)?.as_str())
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn describe(p: &Value, personal: bool) -> Result<Value> {
    let id = text(p, "id")?;
    let link = &p["link"];
    let scope = if link.is_null() {
        "direct"
    } else {
        link["scope"].as_str().unwrap_or("unknown")
    };
    // Business and SharePoint omit inheritedFrom even for inherited grants.
    // Only Personal provides a usable negative signal on a missing field.
    let inherited = if !p["inheritedFrom"].is_null() {
        Some(true)
    } else {
        personal.then_some(false)
    };
    let expires = expiration(p)?;
    let expired =
        expires.is_some_and(|s| timestamp(s).is_ok_and(|t| t <= OffsetDateTime::now_utc()));
    let known = matches!(role(p), "read" | "write");
    let direct = link.is_null() && recipient(p).is_some();
    let shared_link = matches!(scope, "anonymous" | "organization" | "users")
        && matches!(link["type"].as_str(), Some("view" | "edit"));
    let manage = inherited == Some(false) && known && (direct || shared_link);
    // Revalidate the exact displayed permission on each click. A link or
    // recipient replaced under the same permission ID must not be changed.
    let key = fingerprint(&json!([
        id,
        inherited,
        link,
        p["roles"],
        p["inheritedFrom"],
        expires,
        p["hasPassword"],
        p["invitation"],
        p["grantedToV2"],
        p["grantedTo"],
        p["grantedToIdentitiesV2"],
        p["grantedToIdentities"]
    ]));
    Ok(json!({
        "key": key, "people": if scope=="users" {people(p)} else {String::new()},
        "scope":scope, "recipient":recipient(p), "role":role(p),"inherited":inherited,
        "expires":expires,"expired":expired,"password":p["hasPassword"]==true,
        "copy":inherited != Some(true) && !expired && shared_link && web_url(link).is_ok()
            && matches!((role(p),link["type"].as_str()), ("read",Some("view")) | ("write",Some("edit"))),
        "change":manage && !expired && (direct || scope=="anonymous"), "revoke":manage
    }))
}

fn synced_id(db: &Database, path: &str) -> Result<String> {
    ensure!(
        path == normalize_cloud_path(path)
            && path[1..].split('/').all(|n| !matches!(n, "" | "." | ".."))
            && paths::validate_graph_file_path(path).is_ok(),
        "invalid_selection"
    );
    let file = db.get_by_path(path)?.ok_or_else(|| anyhow!("not_synced"))?;
    let id = file
        .cloud_remote_id
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("not_synced"))?;
    ensure!(
        matches!(
            file.state,
            FileState::OnlineOnly | FileState::Cached | FileState::Pinned | FileState::Hydrating
        ) && !db.has_pending_metadata_at_or_above(path)?
            && !db.is_pending_delete(&id, path)?,
        "not_synced"
    );
    Ok(id)
}

impl GraphBackend {
    fn permissions(&self, base: &str) -> Result<Vec<Value>> {
        let mut next = base.to_owned();
        let mut result = Vec::new();
        for _ in 0..16 {
            let page = self.browse_json(&next, &mut || Ok(()))?;
            let rows = page["value"]
                .as_array()
                .ok_or_else(|| anyhow!("invalid_graph_metadata"))?;
            ensure!(result.len() + rows.len() <= 500, "too_many_permissions");
            result.extend_from_slice(rows);
            if page["@odata.nextLink"].is_null() {
                return Ok(result);
            }
            next = text(&page, "@odata.nextLink")?.to_owned();
            ensure!(
                browse::trusted_graph(&next)?.path() == browse::trusted_graph(base)?.path(),
                "untrusted_graph_target"
            );
        }
        anyhow::bail!("too_many_permissions")
    }

    // No automatic retry of a mutation after ambiguous completion.
    fn share_write(&self, method: Method, url: &str, body: Option<Value>) -> Result<(u16, Value)> {
        browse::trusted_graph(url)?;
        #[cfg(test)]
        let url = self
            .test_endpoint
            .as_ref()
            .map(|base| url.replacen("https://graph.microsoft.com", base, 1))
            .unwrap_or_else(|| url.to_string());
        let token = self
            .access_token()
            .map_err(|_| anyhow!("reauthentication_required"))?;
        let mut request = self
            .browse_client
            .request(method.clone(), url)
            .bearer_auth(token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().map_err(|_| anyhow!("check_permissions"))?;
        let status = response.status().as_u16();
        match status {
            204 if method == Method::DELETE => return Ok((status, Value::Null)),
            200 | 201 if method != Method::DELETE => (),
            401 => anyhow::bail!("reauthentication_required"),
            403 => anyhow::bail!("permission_denied"),
            400 | 405 => anyhow::bail!("unsupported_share"),
            404 | 409 | 412 => anyhow::bail!("selection_changed"),
            429 => anyhow::bail!("rate_limited_retry_later"),
            _ => anyhow::bail!("check_permissions"),
        }
        let mut bytes = Vec::new();
        response
            .take(262145)
            .read_to_end(&mut bytes)
            .map_err(|_| anyhow!("check_permissions"))?;
        ensure!(bytes.len() <= 262144, "check_permissions");
        Ok((
            status,
            serde_json::from_slice(&bytes).map_err(|_| anyhow!("check_permissions"))?,
        ))
    }

    pub fn share(&self, db: &Database, request: ShareRequest) -> Result<Value> {
        let ShareRequest {
            path,
            target,
            command,
        } = request;
        let id = synced_id(db, &path)?;
        let drive = self.browse_json(
            "https://graph.microsoft.com/v1.0/me/drive?$select=id,driveType",
            &mut || Ok(()),
        )?;
        let drive_id = text(&drive, "id")?;
        let personal = match text(&drive, "driveType")? {
            "personal" => true,
            "business" | "documentLibrary" => false,
            _ => anyhow::bail!("unsupported_share"),
        };
        let identity = fingerprint(&json!([drive_id, id, path]));
        ensure!(
            target.as_deref() == Some(&identity)
                || (target.is_none() && matches!(command, Command::List)),
            "selection_changed"
        );
        let base = browse::endpoint(&["drives", drive_id, "items", &id])?;
        let permissions = format!("{base}/permissions");
        let current = match &command {
            Command::Create { .. } | Command::Grant { .. } => Vec::new(),
            _ => self.permissions(&permissions)?,
        };
        // Resolve metadata only. Never read placeholder contents or fall back
        // to sharing a new item that has taken over the selected path.
        let root = browse::endpoint(&["drives", drive_id, "root"])?;
        let item = self.browse_json(
            &format!(
                "{root}:/{}?$select=id,webUrl",
                paths::encode_graph_path(&path)
            ),
            &mut || Ok(()),
        )?;
        ensure!(
            text(&item, "id")? == id && synced_id(db, &path)? == id,
            "selection_changed"
        );
        let selected = |key: &str, capability: &str| -> Result<&Value> {
            for p in &current {
                let row = describe(p, personal)?;
                if row["key"] == key {
                    ensure!(row[capability] == true, "unsupported_share");
                    return Ok(p);
                }
            }
            anyhow::bail!("selection_changed")
        };
        let permission_url = |p: &Value| {
            browse::endpoint(&[
                "drives",
                drive_id,
                "items",
                &id,
                "permissions",
                text(p, "id")?,
            ])
        };
        match command {
            Command::List => {
                let rows = current
                    .iter()
                    .map(|p| describe(p, personal))
                    .collect::<Result<Vec<_>>>()?;
                Ok(json!({"target":identity,"personal":personal,"permissions":rows}))
            }
            Command::Copy { key } => {
                let p = selected(&key, "copy")?;
                let url = web_url(&p["link"])?;
                if !personal {
                    // Unknown inheritance: do not copy a parent folder link.
                    // No Prefer: redeemSharingLink header or content request.
                    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
                    let encoded = format!("u!{}", URL_SAFE_NO_PAD.encode(url));
                    let endpoint = browse::endpoint(&["shares", &encoded, "driveItem"])?;
                    let resolved = self.browse_json(
                        &format!("{endpoint}?$select=id,parentReference"),
                        &mut || Ok(()),
                    )?;
                    ensure!(
                        resolved["id"] == id && resolved["parentReference"]["driveId"] == drive_id,
                        "link_mismatch"
                    );
                }
                Ok(json!({"url":url,"password":p["hasPassword"]==true}))
            }
            Command::Revoke { key } => {
                let p = selected(&key, "revoke")?;
                self.share_write(Method::DELETE, &permission_url(p)?, None)?;
                Ok(json!({"revoked":true}))
            }
            Command::Change { key, role: desired } => {
                let p = selected(&key, "change")?;
                let (_, result) = self.share_write(
                    Method::PATCH,
                    &permission_url(p)?,
                    Some(json!({"roles":[desired.name()]})),
                )?;
                ensure!(
                    result["id"] == p["id"] && role(&result) == desired.name(),
                    "check_permissions"
                );
                Ok(json!({"changed":true}))
            }
            Command::Grant {
                email,
                role: desired,
            } => {
                ensure!(
                    email.len() <= 254
                        && !email
                            .chars()
                            .any(|c| c.is_whitespace() || c.is_control() || ",;<>".contains(c))
                        && email.split_once('@').is_some_and(|(a, b)| !a.is_empty()
                            && !b.is_empty()
                            && !b.contains('@')),
                    "invalid_email"
                );
                let url = web_url(&item)?;
                let body = json!({"recipients":[{"email":email}],"roles":[desired.name()],
                    "requireSignIn":true,"sendInvitation":false,"retainInheritedPermissions":true});
                let (_, result) =
                    self.share_write(Method::POST, &format!("{base}/invite"), Some(body))?;
                let Some([p]) = result["value"].as_array().map(Vec::as_slice) else {
                    anyhow::bail!("check_permissions")
                };
                ensure!(
                    p["error"].is_null() && p["id"].is_string() && role(p) == desired.name(),
                    "check_permissions"
                );
                Ok(json!({"url":url,"granted":true}))
            }
            Command::Create {
                scope,
                role: desired,
                password,
                expires,
            } => {
                ensure!(
                    scope == "anonymous" || (scope == "organization" && !personal),
                    "unsupported_share"
                );
                let mut body =
                    json!({"scope":scope,"type":desired.link(),"retainInheritedPermissions":true});
                if let Some(secret) = &password {
                    ensure!(personal && !secret.trim().is_empty(), "unsupported_share");
                    body["password"] = json!(secret);
                }
                if let Some(s) = &expires {
                    ensure!(
                        timestamp(s)? > OffsetDateTime::now_utc(),
                        "invalid_expiration"
                    );
                    body["expirationDateTime"] = json!(s);
                }
                let (status, p) =
                    self.share_write(Method::POST, &format!("{base}/createLink"), Some(body))?;
                let link = &p["link"];
                // Graph can return an older link of the same type (HTTP 200).
                // The password itself cannot be verified on a reused link.
                ensure!(
                    link["scope"] == scope
                        && link["type"] == desired.link()
                        && role(&p) == desired.name()
                        && p["inheritedFrom"].is_null()
                        && (password.is_none() || (status == 201 && p["hasPassword"] == true)),
                    "link_mismatch"
                );
                let actual = expiration(&p)?.map(timestamp).transpose()?;
                ensure!(
                    actual.is_none_or(|t| t > OffsetDateTime::now_utc())
                        && (expires.is_none()
                            || actual == expires.as_deref().map(timestamp).transpose()?),
                    "link_mismatch"
                );
                Ok(
                    json!({"url":web_url(link)?,"reused":status==200,"password":p["hasPassword"]==true}),
                )
            }
        }
    }
}

#[cfg(test)]
mod tests;
