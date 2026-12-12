use axum::{
    Json, Router,
    body::Body,
    extract::RawQuery,
    http::{HeaderMap, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::get,
};
use rust_embed::RustEmbed;
use serde::Serialize;
use serde_json::Value;
use std::{
    borrow::Cow,
    collections::HashMap,
    net::{IpAddr, Ipv4Addr},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};
use tokio::{
    net::{TcpListener, lookup_host},
    time::timeout,
};

const DEFAULT_PORT: u16 = 27015;
const MAX_DOMAIN_LEN: usize = 253;
const DNS_TIMEOUT: Duration = Duration::from_secs(3);
const CACHE_TTL: Duration = Duration::from_secs(30);
const CACHE_CAP: usize = 256;
const FORWARDED_HEADER: &str = "x-forwarded-for";

type DnsCache = Mutex<HashMap<String, (Ipv4Addr, Instant)>>;

#[derive(Clone, Copy)]
enum ApiError {
    BadPort,
    BadDomain,
    NoIpv4,
    Dns,
    Timeout,
}

impl ApiError {
    const fn message(self) -> &'static str {
        match self {
            Self::BadPort => "Invalid port",
            Self::BadDomain => "Invalid domain",
            Self::NoIpv4 => "No IPv4 address found for domain",
            Self::Dns => "DNS lookup failed for domain",
            Self::Timeout => "DNS lookup timed out",
        }
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum Reply<'a> {
    Ok {
        domain: &'a str,
        ip: Ipv4Addr,
        port: u16,
        client_ip: Option<IpAddr>,
        url: String,
    },
    Err {
        error: &'static str,
        client_ip: Option<IpAddr>,
    },
}

struct Query<'a> {
    domain: &'a str,
    port: Option<&'a str>,
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let port = std::env::var("PORT").unwrap_or_else(|_| "3000".to_string());
    let listener = TcpListener::bind(format!("0.0.0.0:{port}")).await?;
    let app = Router::new()
        .route("/api/steam", get(handler))
        .fallback(static_file);
    axum::serve(listener, app).await
}

#[derive(RustEmbed)]
#[folder = "public/"]
struct Assets;

async fn static_file(uri: Uri) -> Response {
    let path = match uri.path().trim_start_matches('/') {
        "" => "index.html",
        p => p,
    };
    match Assets::get(path) {
        Some(file) => {
            let mime = file.metadata.mimetype();
            let cache = if path == "index.html" {
                "no-cache"
            } else {
                "public, max-age=86400"
            };
            let body = match file.data {
                Cow::Borrowed(b) => Body::from(b),
                Cow::Owned(v) => Body::from(v),
            };
            (
                [
                    (header::CONTENT_TYPE, mime),
                    (header::CACHE_CONTROL, cache),
                ],
                body,
            )
                .into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn handler(RawQuery(raw): RawQuery, headers: HeaderMap) -> Json<Value> {
    let client_ip = client_ip(&headers);
    let query = parse_query(raw.as_deref().unwrap_or(""));

    let reply = match resolve_target(&query).await {
        Ok((ip, port)) => Reply::Ok {
            domain: query.domain,
            ip,
            port,
            client_ip,
            url: format!("steam://connect/{ip}:{port}"),
        },
        Err(e) => Reply::Err {
            error: e.message(),
            client_ip,
        },
    };

    Json(serde_json::to_value(&reply).unwrap_or_default())
}

fn parse_query(q: &str) -> Query<'_> {
    let mut out = Query {
        domain: "",
        port: None,
    };
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            match k {
                "domain" => out.domain = v.trim(),
                "port" => out.port = Some(v.trim()),
                _ => {}
            }
        }
    }
    out
}

fn valid_domain(d: &str) -> bool {
    !d.is_empty()
        && d.len() <= MAX_DOMAIN_LEN
        && !d.starts_with(['.', '-'])
        && d.bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'.' || c == b'-')
}

async fn resolve_target(q: &Query<'_>) -> Result<(Ipv4Addr, u16), ApiError> {
    let port = match q.port {
        None => DEFAULT_PORT,
        Some(p) => match p.parse::<u16>() {
            Ok(p) if p > 0 => p,
            _ => return Err(ApiError::BadPort),
        },
    };

    if !valid_domain(q.domain) {
        return Err(ApiError::BadDomain);
    }

    if let Ok(ip) = q.domain.parse::<Ipv4Addr>() {
        return Ok((ip, port));
    }

    let key: Cow<str> = if q.domain.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Owned(q.domain.to_ascii_lowercase())
    } else {
        Cow::Borrowed(q.domain)
    };

    let cache = cache();
    if let Some(ip) = cache_get(cache, &key) {
        return Ok((ip, port));
    }

    let ip = {
        let mut addrs = timeout(DNS_TIMEOUT, lookup_host((key.as_ref(), 0)))
            .await
            .map_err(|_| ApiError::Timeout)?
            .map_err(|_| ApiError::Dns)?;
        addrs
            .find_map(|a| match a.ip() {
                IpAddr::V4(v4) => Some(v4),
                IpAddr::V6(_) => None,
            })
            .ok_or(ApiError::NoIpv4)?
    };

    cache_put(cache, key.into_owned(), ip);
    Ok((ip, port))
}

fn cache() -> &'static DnsCache {
    static CACHE: OnceLock<DnsCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::with_capacity(CACHE_CAP)))
}

fn cache_get(cache: &DnsCache, key: &str) -> Option<Ipv4Addr> {
    let map = cache.lock().unwrap_or_else(|e| e.into_inner());
    map.get(key)
        .filter(|(_, at)| at.elapsed() < CACHE_TTL)
        .map(|(ip, _)| *ip)
}

fn cache_put(cache: &DnsCache, key: String, ip: Ipv4Addr) {
    let mut map = cache.lock().unwrap_or_else(|e| e.into_inner());
    if map.len() >= CACHE_CAP {
        map.clear();
    }
    map.insert(key, (ip, Instant::now()));
}

fn client_ip(headers: &HeaderMap) -> Option<IpAddr> {
    headers
        .get(FORWARDED_HEADER)?
        .to_str()
        .ok()?
        .split(',')
        .next()?
        .trim()
        .parse()
        .ok()
}