//! Limits requests per address, then passes them to the hub, which knows the teams.
//! Static files never reach this code.

mod hub;

use fuel_relay_core::access::hash_key;
use fuel_relay_core::protocol::{
    CREATE_PATH, MAX_TEAM_NAME_CHARS, NewTeam, PUBLISH_PATH, REPLACE_PATH, ReplaceKeys,
    SUBPROTOCOL, WATCH_PATH, clean_name, decode_name,
};
use worker::{
    Context, Env, Headers, Method, Request, RequestInit, Response, Result, console_error, event,
};

use hub::{Ask, VISITOR_HEADER, Visitor};

/// Each key costs the hub a lookup.
const MAX_KEYS: usize = 16;
const MAX_BODY_BYTES: usize = 1024;

/// Without this, a panic shows up in the logs only as "unreachable".
#[event(start)]
fn start() {
    std::panic::set_hook(Box::new(|panic| console_error!("{panic}")));
}

#[event(fetch)]
async fn fetch(mut req: Request, env: Env, _ctx: Context) -> Result<Response> {
    let path = req.path();
    let is_websocket = match path.as_str() {
        PUBLISH_PATH | WATCH_PATH => true,
        CREATE_PATH | REPLACE_PATH => false,
        _ => return Response::error("Not found", 404),
    };
    if is_websocket && !header(&req, "Upgrade")?.eq_ignore_ascii_case("websocket") {
        return Response::error("Expected a WebSocket", 426);
    }
    if !is_websocket {
        if req.method() != Method::Post {
            return Response::error("Expected a POST", 405);
        }
        // Browsers won't let another site send this type here, so it can't make teams through
        // our visitors.
        if header(&req, "Content-Type")? != "application/json" {
            return Response::error("Expected JSON", 415);
        }
        let length = header(&req, "Content-Length")?.parse::<usize>();
        if !length.is_ok_and(|length| length <= MAX_BODY_BYTES) {
            return Response::error("Too long", 413);
        }
    }

    // Cloudflare sets this header itself, so a visitor can't fake it.
    let ip = header(&req, "CF-Connecting-IP")?;
    let limiter = env.rate_limiter("CONNECTIONS")?;
    if !limiter.limit(ip.clone()).await?.success {
        return Response::error("Too many tries, wait a minute", 429);
    }

    let ask = if is_websocket {
        let offered = header(&req, "Sec-WebSocket-Protocol")?;
        let mut offered = offered.split(',').map(str::trim);
        if offered.next() != Some(SUBPROTOCOL) {
            return Response::error("Unknown protocol", 400);
        }
        let offered: Vec<&str> = offered.collect();
        let name = offered.iter().find_map(|text| decode_name(text));
        let keys = offered
            .iter()
            .filter(|text| decode_name(text).is_none())
            .take(MAX_KEYS)
            .map(|key| hash_key(key))
            .collect();
        match (path == PUBLISH_PATH, name) {
            (true, _) => Ask::Publish { keys },
            (false, Some(name)) => Ask::Watch { name, keys },
            (false, None) => return Response::error("Name missing", 400),
        }
    } else {
        let body = req.text().await?;
        let ask = if path == CREATE_PATH {
            serde_json::from_str::<NewTeam>(&body)
                .ok()
                .and_then(|team| clean_name(&team.name, MAX_TEAM_NAME_CHARS))
                .map(|name| Ask::Create { name })
        } else {
            serde_json::from_str::<ReplaceKeys>(&body)
                .ok()
                .map(|replace| Ask::ReplaceKeys {
                    key: hash_key(&replace.key),
                })
        };
        match ask {
            Some(ask) => ask,
            None => return Response::error("That isn't valid", 400),
        }
    };

    // A new request, so nothing the caller sent can pose as a visitor we checked.
    let headers = Headers::new();
    if is_websocket {
        headers.set("Upgrade", "websocket")?;
    }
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
