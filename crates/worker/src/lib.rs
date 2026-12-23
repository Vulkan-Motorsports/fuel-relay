//! Limits connections per address, then passes them to the hub, which knows the teams.
//! Static files never reach this code.

mod hub;

use fuel_relay_core::access::{address, is_key};
use fuel_relay_core::protocol::{Join, PUBLISH_PATH, SUBPROTOCOL, WATCH_PATH, decode_name};
use worker::{
    Context, Env, Headers, Method, Request, RequestInit, Response, Result, console_error, event,
};

use hub::{Ask, VISITOR_HEADER, Visitor};

/// Each key costs the hub a lookup.
const MAX_KEYS: usize = 16;

/// Without this, a panic shows up in the logs only as "unreachable".
#[event(start)]
fn start() {
    std::panic::set_hook(Box::new(|panic| console_error!("{panic}")));
}

#[event(fetch)]
async fn fetch(req: Request, env: Env, _ctx: Context) -> Result<Response> {
    let path = req.path();
    if path != PUBLISH_PATH && path != WATCH_PATH {
        return Response::error("Not found", 404);
    }
    if !header(&req, "Upgrade")?.eq_ignore_ascii_case("websocket") {
        return Response::error("Expected a WebSocket", 426);
    }

    // Browsers always send this and the app never does. Without the check, any website could make
    // its visitors' browsers join as drivers.
    if path == PUBLISH_PATH && !header(&req, "Origin")?.is_empty() {
        return Response::error("Only for the app", 403);
    }

    // Cloudflare sets this header itself, so a visitor can't fake it.
    let ip = address(&header(&req, "CF-Connecting-IP")?);
    let limiter = env.rate_limiter("CONNECTIONS")?;
    if !limiter.limit(ip.clone()).await?.success {
        return Response::error("Too many connections, wait a minute", 429);
    }

    let offered = header(&req, "Sec-WebSocket-Protocol")?;
    let mut offered = offered.split(',').map(str::trim);
    if offered.next() != Some(SUBPROTOCOL) {
        return Response::error("Unknown protocol", 400);
    }
    let ask = if path == PUBLISH_PATH {
        offered.next().and_then(Join::decode).map(Ask::Join)
    } else {
        let offered: Vec<&str> = offered.collect();
        let keys = offered.iter().filter(|text| is_key(text));
        let keys = keys.take(MAX_KEYS).map(|key| (*key).to_owned()).collect();
        let name = offered.iter().find_map(|text| decode_name(text));
        name.map(|name| Ask::Watch { name, keys })
    };
    let Some(ask) = ask else {
        return Response::error("Name missing", 400);
    };

    // A new request, so nothing the caller sent can pose as a visitor we checked.
    let headers = Headers::new();
    headers.set("Upgrade", "websocket")?;
    headers.set(VISITOR_HEADER, &ascii_json(&Visitor { ip, ask })?)?;
    let mut init = RequestInit::new();
    init.with_method(Method::Get).with_headers(headers);
    env.durable_object("HUB")?
        .get_by_name("hub")?
        .fetch_with_request(Request::new_with_init("https://hub/", &init)?)
        .await
}

fn header(req: &Request, name: &str) -> Result<String> {
    Ok(req.headers().get(name)?.unwrap_or_default())
}

/// Headers can't hold most non-English letters, so names need escaping.
fn ascii_json(value: &impl serde::Serialize) -> Result<String> {
    let mut text = String::new();
    for c in serde_json::to_string(value)?.chars() {
        if c.is_ascii() {
            text.push(c);
        } else {
            for unit in c.encode_utf16(&mut [0; 2]) {
                text.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    Ok(text)
}
