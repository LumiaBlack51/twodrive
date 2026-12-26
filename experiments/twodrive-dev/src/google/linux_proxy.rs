//! Linux reqwest reads proxy environment variables but not desktop settings.
//! Resolve only the two fixed Google origins, once per blocking client. Never
//! send an API path, file ID, upload URL or OAuth parameter to the portal.
use hyper_util::client::proxy::matcher::Matcher;
use reqwest::{Proxy, blocking::ClientBuilder};
use std::{env, time::Duration};
use url::Url;

const DRIVE: &str = "https://www.googleapis.com/";
const OAUTH: &str = "https://oauth2.googleapis.com/";

pub(super) fn configure(builder: ClientBuilder) -> ClientBuilder {
    // Preserve reqwest's own precedence, authentication and exclusion rules
    // for explicit HTTPS proxies, including an intentionally empty setting.
    if ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
        .iter()
        .any(|name| env::var_os(name).is_some())
    {
        return builder;
    }
    let no_proxy = env::var("NO_PROXY")
        .or_else(|_| env::var("no_proxy"))
        .unwrap_or_default();
    let Some((drive, oauth)) = resolve(&no_proxy) else {
        return builder;
    };
    if drive.is_none() && oauth.is_none() {
        return builder;
    }
    builder.proxy(Proxy::custom(move |url| match url.as_str() {
        DRIVE => drive.clone(),
        OAUTH => oauth.clone(),
        _ => None,
    }))
}

fn resolve(no_proxy: &str) -> Option<(Option<Url>, Option<Url>)> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(2), async {
            let bus = zbus::Connection::session().await.ok()?;
            Some(tokio::join!(
                lookup(&bus, DRIVE, no_proxy),
                lookup(&bus, OAUTH, no_proxy)
            ))
        })
        .await
        .ok()?
    })
}

async fn lookup(bus: &zbus::Connection, origin: &str, no_proxy: &str) -> Option<Url> {
    let reply = bus
        .call_method(
            Some("org.freedesktop.portal.Desktop"),
            "/org/freedesktop/portal/desktop",
            Some("org.freedesktop.portal.ProxyResolver"),
            "Lookup",
            &(origin,),
        )
        .await
        .ok()?;
    let routes: Vec<String> = reply.body().deserialize().ok()?;
    select(origin, no_proxy, routes.iter().map(String::as_str))
}

fn select<'a>(origin: &str, no_proxy: &str, routes: impl Iterator<Item = &'a str>) -> Option<Url> {
    for route in routes {
        if route == "direct://" {
            return None;
        }
        let Ok(proxy) = Url::parse(route) else {
            continue;
        };
        if !matches!(proxy.scheme(), "http" | "https")
            || proxy.host_str().is_none()
            || proxy.port_or_known_default() == Some(0)
            || proxy.path() != "/"
            || proxy.query().is_some()
            || proxy.fragment().is_some()
        {
            continue;
        }
        // reqwest 0.12 custom proxy callbacks do not apply NoProxy themselves.
        Matcher::builder()
            .https(proxy.as_str())
            .no(no_proxy)
            .build()
            .intercept(&origin.parse().ok()?)?;
        return Some(proxy);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const HTTP: &str = "http://127.0.0.1:18900";

    #[test]
    fn no_proxy_is_applied_per_origin() {
        let lookup = |origin, bypass| select(origin, bypass, [HTTP].into_iter());
        assert_eq!(
            lookup(DRIVE, "localhost,oauth2.googleapis.com"),
            Url::parse(HTTP).ok()
        );
        assert!(lookup(OAUTH, "localhost,oauth2.googleapis.com").is_none());
        assert!(lookup(DRIVE, ".googleapis.com").is_none());
        assert!(lookup(OAUTH, "*").is_none());
    }

    #[test]
    fn respects_desktop_proxy_order_and_explicit_direct() {
        let routes = [
            "socks://localhost:1080",
            "https://[::1]:1234",
            HTTP,
            "direct://",
        ];
        assert_eq!(
            select(OAUTH, "", routes.into_iter()).unwrap().port(),
            Some(1234)
        );
        assert!(select(DRIVE, "", ["direct://", HTTP].into_iter()).is_none());
        assert!(select(DRIVE, "", std::iter::empty()).is_none());
    }

    #[test]
    fn unsupported_and_malformed_proxies_are_not_used() {
        for route in [
            "file:///tmp/test",
            "socks5://localhost:1080",
            "http://localhost:0",
            "http://localhost/path",
            "http://localhost?foo",
            "http://localhost#foo",
            "not a URL",
        ] {
            assert!(select(DRIVE, "", [route].into_iter()).is_none());
        }
    }
}
