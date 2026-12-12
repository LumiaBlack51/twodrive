use super::*;
use super::{
    credentials::{self, PENDING},
    transport::{self, AGENT, SETUP, SITE, merge, parse, send, success},
};
use reqwest::{Method, blocking::Response, header};
use std::collections::BTreeMap;
use twodrive_core::private_file::{read_secret, write_secret};
use zeroize::Zeroizing;
const IDMS: &str = "https://idmsa.apple.com";
const CLIENT: &str = "d39ba9916b7251055b22c7f910e2ea796ee65e98b2ddecea8f5dde8d9d1a815d";

#[derive(Serialize, Deserialize, Default)]
struct Attempt {
    session: Session,
    frame: String,
    id: String,
    route: String,
    started: u64,
    sms: Option<u64>,
    cookies: BTreeMap<String, String>,
    scnt: String,
    sid: String,
    attributes: String,
}
impl Attempt {
    fn request(
        &mut self,
        http: &Http,
        method: Method,
        path: &str,
        body: Option<Value>,
        cancel: &AtomicBool,
    ) -> anyhow::Result<Response> {
        check_cancel(cancel)?;
        let mut url = url::Url::parse(&format!("{IDMS}/appleauth/auth{path}"))?;
        let start = path == "/authorize/signin";
        if start {
            url.query_pairs_mut().extend_pairs([
                ("frame_id", self.frame.as_str()),
                ("iframeId", &self.frame),
                ("language", "en_US"),
                ("skVersion", "7"),
                ("client_id", CLIENT),
                ("redirect_uri", SITE),
                ("response_type", "code"),
                ("response_mode", "web_message"),
                ("state", &self.frame),
                ("authVersion", "latest"),
            ]);
        }
        let mut req = http.request(method, url);
        if !start {
            let info = json!({"U":AGENT,"L":"en-US","Z":"GMT+00:00","V":"1.1","F":""}).to_string();
            for (key, value) in [
                ("Origin", IDMS),
                ("Referer", "https://idmsa.apple.com/"),
                ("Accept", "application/json"),
                ("X-Apple-OAuth-Client-Id", CLIENT),
                ("X-Apple-Widget-Key", CLIENT),
                ("X-Apple-OAuth-Client-Type", "firstPartyAuth"),
                ("X-Apple-OAuth-Redirect-URI", SITE),
                ("X-Apple-OAuth-Require-Grant-Code", "true"),
                ("X-Apple-OAuth-Response-Mode", "web_message"),
                ("X-Apple-OAuth-Response-Type", "code"),
                ("X-Apple-OAuth-State", &self.frame),
                ("X-Apple-Frame-Id", &self.frame),
                ("X-Requested-With", "XMLHttpRequest"),
                ("X-Apple-I-Require-UE", "true"),
                ("X-Apple-I-FD-Client-Info", &info),
                ("X-Apple-Auth-Attributes", &self.attributes),
                ("X-Apple-ID-Session-Id", &self.sid),
                ("scnt", &self.scnt),
            ] {
                if !value.is_empty() {
                    req = req.header(key, value);
                }
            }
            req = req.header(header::COOKIE, transport::cookie_header(&self.cookies));
        }
        if let Some(body) = body {
            req = req.json(&body)
        }
        let response = send(req)?;
        check_cancel(cancel)?;
        merge(&mut self.cookies, response.headers())?;
        for (key, target) in [
            ("scnt", &mut self.scnt),
            ("X-Apple-Auth-Attributes", &mut self.attributes),
            ("X-Apple-ID-Session-Id", &mut self.sid),
            ("X-Apple-ID-Account-Country", &mut self.session.country),
            ("X-Apple-Session-Token", &mut self.session.token),
            ("X-Apple-TwoSV-Trust-Token", &mut self.session.trust),
        ] {
            if let Some(text) = response
                .headers()
                .get(key)
                .and_then(|v| v.to_str().ok())
                .filter(|v| !v.is_empty())
            {
                *target = text.to_owned()
            }
        }
        Ok(response)
    }
    fn begin(
        &mut self,
        http: &Http,
        account: &str,
        password: &str,
        cancel: &AtomicBool,
    ) -> anyhow::Result<bool> {
        success(self.request(http, Method::GET, "/authorize/signin", None, cancel)?)?;
        success(self.request(
            http,
            Method::POST,
            "/federate?isRememberMeEnabled=true",
            Some(json!({"accountName":account,"rememberMe":true})),
            cancel,
        )?)?;
        let exchange = srp::Exchange::new();
        let challenge = parse(self.request(
            http,
            Method::POST,
            "/signin/init",
            Some(json!({"a":exchange.public(),"accountName":account,"protocols":["s2k","s2k_fo"]})),
            cancel,
        )?)?;
        let (m1, m2) = exchange.proofs(account, password, &challenge)?;
        let result=self.request(http,Method::POST,"/signin/complete?isRememberMeEnabled=true",Some(json!({
            "accountName":account,"m1":m1,"m2":m2,"c":field(&challenge,"c")?,"rememberMe":true,"trustTokens":[]
        })),cancel)?;
        match result.status().as_u16() {
            200 => Ok(false),
            409 => {
                ensure!(
                    !self.sid.is_empty() && !self.scnt.is_empty(),
                    "Apple 未提供双重认证会话"
                );
                // Some accounts only have a trusted phone. Leave the SMS
                // choice available when a push cannot be delivered.
                let _ = self.request(
                    http,
                    Method::PUT,
                    "/verify/trusteddevice/securitycode",
                    None,
                    cancel,
                );
                check_cancel(cancel)?;
                Ok(true)
            }
            401 | 403 => bail!("Apple 拒绝登录，请检查账号和密码（AUTH_DENIED）"),
            412 => bail!("请先在 Apple 官网完成账号安全提示（AUTH_SECURITY）"),
            status => bail!("iCloud 登录未完成（HTTP {status}）"),
        }
    }
    fn sms(&mut self, http: &Http, cancel: &AtomicBool) -> anyhow::Result<()> {
        let v = parse(self.request(http, Method::GET, "", None, cancel)?)?;
        let list = v
            .get("phoneNumberVerification")
            .filter(|v| v.is_object())
            .unwrap_or(&v);
        let id = list["trustedPhoneNumber"]["id"]
            .as_u64()
            .or_else(|| list["trustedPhoneNumbers"][0]["id"].as_u64())
            .context("此账号没有可用的可信号码")?;
        success(self.request(
            http,
            Method::PUT,
            "/verify/phone",
            Some(json!({"phoneNumber":{"id":id},"mode":"sms"})),
            cancel,
        )?)?;
        self.sms = Some(id);
        Ok(())
    }
    fn finish(&mut self, http: &Http, answer: &str, cancel: &AtomicBool) -> anyhow::Result<()> {
        ensure!(
            answer.len() == 6 && answer.bytes().all(|c| c.is_ascii_digit()),
            "请输入六位验证码"
        );
        let mut body = json!({"securityCode":{"code":answer}});
        let endpoint = if let Some(id) = self.sms {
            body["phoneNumber"] = json!({"id":id});
            body["mode"] = json!("sms");
            "/verify/phone/securitycode"
        } else {
            "/verify/trusteddevice/securitycode"
        };
        let response = self.request(http, Method::POST, endpoint, Some(body), cancel)?;
        let issued = response
            .headers()
            .get("X-Apple-Session-Token")
            .is_some_and(|h| !h.is_empty());
        ensure!(
            response.status().is_success() || (response.status().as_u16() == 409 && issued),
            "双重认证未通过，请重新登录"
        );
        success(self.request(http, Method::GET, "/2sv/trust", None, cancel)?)?;
        Ok(())
    }
    fn prompt(&mut self, state: &State) -> anyhow::Result<Value> {
        self.id = random_secret();
        let sealed = credentials::seal(state, self)?;
        write_secret(&state.dir.join(PENDING), sealed.as_bytes())?;
        let (help, alternatives) = if self.sms.is_some() {
            ("请输入短信中的六位验证码。", json!([]))
        } else {
            (
                "请输入 Apple 可信设备上的六位验证码。",
                json!([{"label":"改用短信验证码","value":"sms"}]),
            )
        };
        Ok(
            json!({"auth":{"attempt":self.id,"title":"登录 iCloud Drive","label":"双重认证验证码","help":help,"required":true,"secret":true,"alternatives":alternatives,
            "reply_action":"auth_reply","cancel_action":"auth_cancel","context":{"icloud_state":state.dir}},"options":{"icloud_state":state.dir}}),
        )
    }
}
pub(super) fn validate(http: &Http, session: &mut Session, login: bool) -> anyhow::Result<()> {
    let response = if login {
        ensure!(!session.token.is_empty(), "iCloud 授权已过期，请重新登录");
        http.cloud(session,Method::POST,&format!("{SETUP}/accountLogin"))?.json(&json!({
            "accountCountryCode":session.country,"dsWebAuthToken":session.token,"extended_login":true,"trustToken":session.trust
        }))
    } else {
        http.cloud(session, Method::POST, &format!("{SETUP}/validate"))?
            .body("")
    };
    let response = send(response)?;
    if !login && matches!(response.status().as_u16(), 401 | 421 | 450) && !session.token.is_empty()
    {
        return validate(http, session, true);
    }
    merge(&mut session.cookies, response.headers())?;
    let account = parse(response)?;
    session.apply(&account)
}
pub fn gui_auth(
    state: State,
    action: &str,
    args: &Value,
    cancel: &AtomicBool,
) -> anyhow::Result<Value> {
    run(&state, action, args, cancel, Http::new)
}
pub(super) fn run(
    state: &State,
    action: &str,
    args: &Value,
    cancel: &AtomicBool,
    client: impl FnOnce(&str) -> anyhow::Result<Http>,
) -> anyhow::Result<Value> {
    check_cancel(cancel)?;
    let lock = private_lock(state, "auth.lock")?;
    lock.try_lock_exclusive()
        .context("请先断开账号，再更新授权")?;
    if state.dir.join(MANIFEST).try_exists()? {
        ensure!(
            state.read::<Auth>(MANIFEST)?.kind == "icloud",
            "登录目录属于其他提供者"
        );
    }
    let (mut attempt, http) = if action == "configure" {
        let route = args["network_route"].as_str().unwrap_or("system");
        let account = field(args, "apple_id")?.trim().to_lowercase();
        let password = field(args, "password")?;
        ensure!(
            !account.is_empty() && account.len() <= 320 && password.len() <= 4096,
            "请填写 Apple 账号和密码"
        );
        let http = client(route)?;
        credentials::remove(state, PENDING)?;
        let mut attempt = Attempt {
            frame: format!("auth-{}", uuid::Uuid::new_v4()),
            started: crate::state::now(),
            route: route.into(),
            ..Default::default()
        };
        attempt.session.binding = format!(
            "icloud:{}:{}",
            credentials::identity(&account),
            random_secret()
        );
        if attempt.begin(&http, &account, password, cancel)? {
            return attempt.prompt(state);
        }
        (attempt, http)
    } else {
        let data = read_secret(&state.dir.join(PENDING)).context("验证已结束，请重新登录")?;
        let mut attempt: Attempt = credentials::open(state, std::str::from_utf8(&data)?)?;
        ensure!(
            args["attempt"].as_str() == Some(&attempt.id),
            "登录步骤已过期"
        );
        if action == "auth_cancel" {
            credentials::remove(state, PENDING)?;
            return Ok(
                json!({"message":"已取消登录，原账号配置保留。","options":{"icloud_state":state.dir}}),
            );
        }
        ensure!(
            action == "auth_reply" && crate::state::now().saturating_sub(attempt.started) < 900,
            "登录步骤已过期"
        );
        let http = client(&attempt.route)?;
        let answer = field(args, "answer")?.trim();
        credentials::remove(state, PENDING)?;
        if answer == "sms" && attempt.sms.is_none() {
            attempt.sms(&http, cancel)?;
            return attempt.prompt(state);
        }
        attempt.finish(&http, answer, cancel)?;
        (attempt, http)
    };
    check_cancel(cancel)?;
    validate(&http, &mut attempt.session, true)?;
    check_cancel(cancel)?;
    super::drive::list(&http, &attempt.session, "/", &mut || check_cancel(cancel))?;
    check_cancel(cancel)?;
    credentials::save(state, &attempt.session)?;
    Ok(
        json!({"authenticated":true,"message":"iCloud 登录成功。保存连接后即可浏览文件。","options":{"icloud_state":state.dir}}),
    )
}
pub fn configure(state: State) -> anyhow::Result<()> {
    use std::io::IsTerminal;
    ensure!(std::io::stdin().is_terminal(), "请在交互终端运行登录助手");
    let cancel = AtomicBool::new(false);
    let user = rpassword::prompt_password("Apple 账号（输入隐藏）：")?;
    let pass = Zeroizing::new(rpassword::prompt_password("Apple 密码：")?);
    let mut response = gui_auth(
        state.clone(),
        "configure",
        &json!({"apple_id":user,"password":pass.as_str()}),
        &cancel,
    )?;
    drop(pass);
    while let Some(question) = response.get("auth") {
        let code = Zeroizing::new(rpassword::prompt_password(
            "六位验证码（输入 sms 申请短信）：",
        )?);
        response = gui_auth(
            state.clone(),
            "auth_reply",
            &json!({"attempt":question["attempt"],"answer":code.as_str()}),
            &cancel,
        )?;
    }
    ensure!(response["authenticated"] == true, "iCloud 授权未完成");
    Ok(())
}
