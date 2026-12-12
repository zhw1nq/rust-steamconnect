use std::net::Ipv4Addr;
use tokio::net::lookup_host;
use url::form_urlencoded;
use vercel_runtime::{run, Body, Error, Request, Response};

#[tokio::main]
async fn main() -> Result<(), Error> {
    run(handler).await
}

async fn handler(req: Request) -> Result<Response<Body>, Error> {
    let client_ip = client_ip(&req);

    let mut domain = String::new();
    let mut port_s = String::from("27015");
    if let Some(q) = req.uri().query() {
        for (k, v) in form_urlencoded::parse(q.as_bytes()) {
            match k.as_ref() {
                "domain" => domain = v.trim().to_owned(),
                "port" => port_s = v.trim().to_owned(),
                _ => {}
            }
        }
    }

    let fail = |status: u16, msg: &str| {
        json(status, format!(r#"{{"error":"{msg}","client_ip":"{client_ip}"}}"#))
    };

    let port = match port_s.parse::<u16>() {
        Ok(p) if p > 0 => p,
        _ => return fail(400, "Port không hợp lệ"),
    };

    if domain.is_empty()
        || domain.len() > 253
        || !domain.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'.' || c == b'-')
    {
        return fail(400, "Domain không hợp lệ");
    }

    let ip = match domain.parse::<Ipv4Addr>() {
        Ok(ip) => ip,
        Err(_) => match lookup_host((domain.as_str(), port)).await {
            Ok(mut addrs) => match addrs.find_map(|a| match a.ip() {
                std::net::IpAddr::V4(v4) => Some(v4),
                _ => None,
            }) {
                Some(v4) => v4,
                None => return fail(502, "Không tìm thấy IPv4 cho domain"),
            },
            Err(_) => return fail(502, "DNS không phân giải được domain"),
        },
    };

    json(
        200,
        format!(
            r#"{{"domain":"{domain}","ip":"{ip}","port":{port},"client_ip":"{client_ip}","url":"steam://connect/{ip}:{port}"}}"#
        ),
    )
}

fn client_ip(req: &Request) -> String {
    req.headers()
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty() && v.bytes().all(|c| c.is_ascii_hexdigit() || c == b'.' || c == b':'))
        .unwrap_or_else(|| "unknown".to_owned())
}

fn json(status: u16, body: String) -> Result<Response<Body>, Error> {
    Ok(Response::builder()
        .status(status)
        .header("Content-Type", "application/json")
        .header("Access-Control-Allow-Origin", "*")
        .header("Cache-Control", "no-store")
        .body(body.into())?)
}
