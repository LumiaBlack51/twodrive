//! Private Nautilus IPC. Request (including any password) and reply are piped.
//! Neither arguments nor stderr should contain filenames or share details.
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::io::{self, Read};
use twodrive_backend::GraphBackend;
use twodrive_core::{AppPaths, Database};

fn mounted(table: &str, root: &str) -> bool {
    let escaped = root
        .replace('\\', "\\134")
        .replace(' ', "\\040")
        .replace('\t', "\\011")
        .replace('\n', "\\012");
    table.lines().any(|line| {
        let Some((pre, post)) = line.split_once(" - ") else {
            return false;
        };
        let mut tail = post.split_ascii_whitespace();
        pre.split_ascii_whitespace().nth(4) == Some(&escaped)
            && matches!(tail.next(), Some("fuse" | "fuse.twodrive"))
            && tail.next() == Some("twodrive")
    })
}

fn execute(paths: &AppPaths) -> Result<Value> {
    let mut input = Vec::new();
    io::stdin().lock().take(16385).read_to_end(&mut input)?;
    ensure!(input.len() <= 16384, "invalid_selection");
    let message: Value = serde_json::from_slice(&input)?;
    let root = message["mount"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("invalid_selection"))?;
    ensure!(
        !crate::commands::use_mock_backend()
            && Some(root) == paths.mount_dir.to_str()
            && mounted(&std::fs::read_to_string("/proc/self/mountinfo")?, root),
        "not_mounted"
    );
    let request = serde_json::from_value(message["request"].clone())?;
    let backend = GraphBackend::from_paths(paths)
        .map_err(|_| anyhow::anyhow!("reauthentication_required"))?;
    backend.share(&Database::new(&paths.db_path), request)
}

pub(crate) fn run(paths: &AppPaths) -> Result<()> {
    let reply = execute(paths).unwrap_or_else(|error| {
        let message = error.to_string();
        let code = match message.as_str() {
            "not_synced"
            | "not_mounted"
            | "selection_changed"
            | "reauthentication_required"
            | "invalid_email"
            | "invalid_expiration"
            | "unsupported_share"
            | "permission_denied"
            | "item_not_found"
            | "rate_limited_retry_later"
            | "too_many_permissions"
            | "network_unavailable"
            | "browse_timeout"
            | "link_mismatch"
            | "check_permissions" => message.as_str(),
            _ => "share_failed",
        };
        json!({"error":code})
    });
    println!("{reply}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sharing_requires_the_matching_twodrive_mount() {
        let table = r"21 12 0:33 / /home/my\040name/OneDrive rw - fuse twodrive rw";
        assert!(mounted(table, "/home/my name/OneDrive"));
        assert!(!mounted(table, "/home/my name/OneDrive/other"));
        assert!(!mounted(
            &table.replace("twodrive", "other"),
            "/home/my name/OneDrive"
        ));
    }
}
