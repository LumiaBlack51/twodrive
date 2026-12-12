//! Native session envelopes and a read-only importer for TwoDrive's old
//! encrypted Drive configuration. Never decode or retain the old password.
use super::*;
use crypto_secretbox::{KeyInit, Nonce, XSalsa20Poly1305, aead::Aead};
use rand::RngCore;
use twodrive_core::private_file::{read_secret, write_secret};
use zeroize::Zeroizing;

const KEY: &str = "icloud-session-key.secret";
pub(super) const PENDING: &str = "icloud-challenge.secret";
#[derive(Serialize, Deserialize)]
pub struct Auth {
    pub kind: String,
    pub binding: String,
    pub ready: bool,
    #[serde(default)]
    session: Option<String>,
}
fn key(state: &State, create: bool) -> anyhow::Result<XSalsa20Poly1305> {
    let path = state.dir.join(KEY);
    if create && !path.try_exists()? {
        let mut bytes = Zeroizing::new([0u8; 32]);
        rand::rngs::OsRng.fill_bytes(bytes.as_mut());
        write_secret(&path, bytes.as_ref())?;
    }
    let secret = Zeroizing::new(read_secret(&path)?);
    XSalsa20Poly1305::new_from_slice(&secret).map_err(|_| anyhow::anyhow!("iCloud 密钥无效"))
}
pub(super) fn seal(state: &State, data: &impl Serialize) -> anyhow::Result<String> {
    let mut nonce = [0u8; 24];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    let plain = Zeroizing::new(serde_json::to_vec(data)?);
    ensure!(plain.len() <= 256 * 1024, "iCloud 登录数据过大");
    let ciphertext = key(state, true)?
        .encrypt(Nonce::from_slice(&nonce), plain.as_slice())
        .map_err(|_| anyhow::anyhow!("无法保护 iCloud 登录数据"))?;
    Ok(URL_SAFE_NO_PAD.encode([nonce.as_slice(), &ciphertext].concat()))
}
fn decrypt(cipher: XSalsa20Poly1305, bytes: &[u8]) -> anyhow::Result<Zeroizing<Vec<u8>>> {
    ensure!((40..=1024 * 1024).contains(&bytes.len()), "iCloud 会话无效");
    cipher
        .decrypt(Nonce::from_slice(&bytes[..24]), &bytes[24..])
        .map(Zeroizing::new)
        .map_err(|_| anyhow::anyhow!("iCloud 会话验证失败，请重新授权"))
}
pub(super) fn open<T: serde::de::DeserializeOwned>(
    state: &State,
    value: &str,
) -> anyhow::Result<T> {
    let bytes = URL_SAFE_NO_PAD.decode(value).context("iCloud 会话无效")?;
    serde_json::from_slice(&decrypt(key(state, false)?, &bytes)?)
        .map_err(|_| anyhow::anyhow!("iCloud 会话无效"))
}
pub(super) fn save(state: &State, session: &Session) -> anyhow::Result<()> {
    state.save(
        MANIFEST,
        &Auth {
            kind: "icloud".into(),
            binding: session.binding.clone(),
            ready: true,
            session: Some(seal(state, session)?),
        },
    )
}
pub(super) fn load(state: &State) -> anyhow::Result<Session> {
    let auth: Auth = state.read(MANIFEST).context("请先登录 iCloud")?;
    ensure!(
        auth.kind == "icloud" && auth.ready && !auth.binding.is_empty(),
        "请先登录 iCloud"
    );
    let session: Session = match auth.session {
        Some(data) => open(state, &data)?,
        None => legacy(state, &auth.binding)?,
    };
    ensure!(session.binding == auth.binding, "iCloud 登录代次已改变");
    Ok(session)
}
pub(super) fn identity(account: &str) -> String {
    format!(
        "{:x}",
        Sha256::digest(account.trim().to_lowercase().as_bytes())
    )
}
fn legacy(state: &State, binding: &str) -> anyhow::Result<Session> {
    use base64::engine::general_purpose::STANDARD;
    let path = state.dir.join("rclone.conf");
    let meta = fs::symlink_metadata(&path)?;
    ensure!(
        meta.is_file() && meta.len() <= 1024 * 1024,
        "旧登录配置无效"
    );
    let text = fs::read_to_string(path)?;
    let (_, data) = text
        .split_once("RCLONE_ENCRYPT_V0:")
        .context("拒绝未加密的旧配置")?;
    let bytes = STANDARD.decode(data.split_whitespace().collect::<String>())?;
    let pass = Zeroizing::new(read_secret(&state.dir.join("config-key.secret"))?);
    ensure!(pass.is_ascii() && !pass.is_empty(), "旧配置密钥无效");
    let digest = Sha256::new()
        .chain_update(b"[")
        .chain_update(pass.as_slice())
        .chain_update(b"][rclone-config]")
        .finalize();
    let plain = decrypt(XSalsa20Poly1305::new(&digest), &bytes)?;
    let text = std::str::from_utf8(&plain).context("旧配置格式无效")?;
    let mut fields = std::collections::BTreeMap::new();
    let mut active = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            active = line == "[twodrive]";
            continue;
        }
        if active && let Some((k, v)) = line.split_once('=') {
            ensure!(
                fields.insert(k.trim(), v.trim()).is_none(),
                "旧配置字段重复"
            );
        }
    }
    let get = |k: &str| fields.get(k).copied().unwrap_or_default();
    ensure!(
        get("type") == "iclouddrive"
            && matches!(get("service"), "" | "drive")
            && ["auth_url", "token_url", "url", "endpoint"]
                .iter()
                .all(|k| get(k).is_empty()),
        "非标准 iCloud Drive 配置"
    );
    ensure!(
        !get("apple_id").is_empty()
            && binding.starts_with(&format!("icloud:{}:", identity(get("apple_id")))),
        "旧配置账号与连接不符"
    );
    let mut session = Session {
        binding: binding.into(),
        ..Default::default()
    };
    for item in get("cookies").split(';') {
        if let Some((name, value)) = item.trim().split_once('=')
            && name.starts_with("X-APPLE-")
        {
            session.cookies.insert(name.to_owned(), value.to_owned());
        }
    }
    session.dsid = super::quota::account_id(&session.cookie())?;
    Ok(session)
}
pub(super) fn remove(state: &State, name: &str) -> anyhow::Result<()> {
    match fs::remove_file(state.dir.join(name)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => Ok(other?),
    }
}
pub fn sign_out(state: State) -> anyhow::Result<()> {
    let lock = private_lock(&state, "auth.lock")?;
    lock.try_lock_exclusive().context("请先断开账号")?;
    for name in [
        MANIFEST,
        PENDING,
        KEY,
        "gui-auth.secret",
        "config-key.secret",
        "rclone.conf",
    ] {
        remove(&state, name)?;
    }
    Ok(())
}
