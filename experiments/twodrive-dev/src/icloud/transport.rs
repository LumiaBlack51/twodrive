use super::*;
use reqwest::{
    blocking::{Client, RequestBuilder, Response},
    header,
};
use std::collections::BTreeMap;
use url::Url;

pub(super) const SETUP: &str = "https://setup.icloud.com/setup/ws/1";
pub(super) const SITE: &str = "https://www.icloud.com";
pub(super) const AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.3.1 Safari/605.1.15";

#[derive(Default, Serialize, Deserialize, Clone)]
pub(super) struct Session {
    pub binding: String,
    pub dsid: String,
    pub cookies: BTreeMap<String, String>,
    pub drive: String,
    pub docs: String,
    pub token: String,
    pub country: String,
    pub trust: String,
}
pub(super) fn cookie_header(jar: &BTreeMap<String, String>) -> String {
    jar.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}
pub(super) fn merge(
    jar: &mut BTreeMap<String, String>,
    headers: &header::HeaderMap,
) -> anyhow::Result<()> {
    for cookie in headers.get_all(header::SET_COOKIE) {
        let line = cookie.to_str().context("无效会话头")?;
        let Some((name, value)) = line.split(';').next().and_then(|c| c.split_once('=')) else {
            continue;
        };
        if value.is_empty() || line.to_ascii_lowercase().contains("max-age=0") {
            jar.remove(name);
        } else {
            jar.insert(name.to_owned(), value.to_owned());
        }
    }
    ensure!(
        jar.len() <= 128 && cookie_header(jar).len() <= 65536,
        "iCloud 会话超出限制"
    );
    Ok(())
}
impl Session {
    pub fn cookie(&self) -> String {
        cookie_header(&self.cookies)
    }
    pub fn apply(&mut self, account: &Value) -> anyhow::Result<()> {
        ensure!(
            account["hsaChallengeRequired"] != true,
            "请重新完成双重认证"
        );
        let id = match &account["dsInfo"]["dsid"] {
            Value::String(s) => s.clone(),
            Value::Number(n) if n.is_u64() => n.to_string(),
            _ => bail!("iCloud 未返回账号标识"),
        };
        ensure!(
            !id.is_empty()
                && id.len() <= 32
                && id.bytes().all(|b| b.is_ascii_digit())
                && (self.dsid.is_empty() || self.dsid == id),
            "iCloud 账号已改变，拒绝绑定旧缓存"
        );
        if self.cookies.contains_key("X-APPLE-WEBAUTH-USER") {
            ensure!(
                super::quota::account_id(&self.cookie())? == id,
                "iCloud 会话账号不一致"
            );
        }
        self.dsid = id;
        for (service, dest) in [("drivews", &mut self.drive), ("docws", &mut self.docs)] {
            let info = &account["webservices"][service];
            let url = field(info, "url")?;
            let parsed = trusted_url(url, false)?;
            ensure!(
                parsed.query().is_none() && parsed.path() == "/",
                "iCloud 服务地址无效"
            );
            ensure!(
                info["pcsRequired"] != true
                    || self.cookies.contains_key("X-APPLE-WEBAUTH-PCS-Documents"),
                "请先在 Apple 设备上允许 iCloud 网页访问"
            );
            *dest = url.trim_end_matches('/').to_owned();
        }
        Ok(())
    }
}
pub(super) fn trusted_url(raw: &str, transfer: bool) -> anyhow::Result<Url> {
    let uri = Url::parse(raw).context("无效的 iCloud 服务地址")?;
    let host = uri.host_str().unwrap_or_default();
    let allowed = host.ends_with(".icloud.com")
        || host.ends_with(".icloud.com.cn")
        || transfer
            && (host.ends_with(".icloud-content.com")
                || host.ends_with(".icloud-content.com.cn")
                || host.ends_with(".apple-cloudkit.com"));
    ensure!(
        allowed
            && uri.scheme() == "https"
            && uri.username().is_empty()
            && uri.password().is_none()
            && uri.port().is_none()
            && uri.fragment().is_none(),
        "拒绝非 iCloud 服务地址"
    );
    Ok(uri)
}
pub(super) struct Http {
    client: Client,
    #[cfg(test)]
    pub test_server: Option<String>,
}
impl Http {
    pub fn new(route: &str) -> anyhow::Result<Self> {
        ensure!(
            matches!(route, "direct" | "system"),
            "无效的 iCloud 网络路由"
        );
        let mut builder = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(30))
            .user_agent(AGENT);
        if route == "direct" {
            builder = builder.no_proxy()
        }
        Ok(Self {
            client: builder.build().context("无法初始化 iCloud 连接")?,
            #[cfg(test)]
            test_server: None,
        })
    }
    pub fn request(&self, method: reqwest::Method, uri: Url) -> RequestBuilder {
        #[cfg(test)]
        let uri = if let Some(server) = &self.test_server {
            Url::parse(&format!("{server}{}", &uri[url::Position::BeforePath..])).unwrap()
        } else {
            uri
        };
        self.client.request(method, uri)
    }
    pub fn cloud(
        &self,
        session: &Session,
        method: reqwest::Method,
        url: &str,
    ) -> anyhow::Result<RequestBuilder> {
        Ok(self
            .request(method, trusted_url(url, false)?)
            .header(header::COOKIE, session.cookie())
            .header(header::ORIGIN, SITE)
            .header(header::REFERER, format!("{SITE}/")))
    }
}
#[derive(thiserror::Error, Debug)]
#[error("iCloud 网络或服务暂不可用")]
pub(super) struct Temporary;

pub(super) fn send(request: RequestBuilder) -> anyhow::Result<Response> {
    request.send().map_err(|e| {
        if e.is_timeout() || e.is_connect() {
            Temporary.into()
        } else {
            anyhow::anyhow!("iCloud 网络请求失败，未自动重放")
        }
    })
}
pub(super) fn success(response: Response) -> anyhow::Result<Response> {
    let status = response.status();
    if matches!(status.as_u16(), 408 | 500 | 502 | 503 | 504) {
        bail!(Temporary)
    }
    if matches!(status.as_u16(), 401 | 421 | 450) {
        bail!("iCloud 会话已失效，请重新授权")
    }
    ensure!(
        status.is_success(),
        "iCloud 请求失败（HTTP {}）",
        status.as_u16()
    );
    Ok(response)
}
pub(super) fn parse(response: Response) -> anyhow::Result<Value> {
    let mut bytes = Vec::new();
    success(response)?
        .take(16 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| anyhow::anyhow!("iCloud 响应不完整"))?;
    ensure!(bytes.len() <= 16 * 1024 * 1024, "iCloud 响应超出限制");
    serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("iCloud 响应格式无效"))
}
