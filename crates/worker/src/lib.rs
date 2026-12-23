//! Limits connection attempts and checks team keys, then passes the WebSocket to the hub.
//! Static files never reach this code.

mod hub;

use fuel_relay_core::access::Team;
use fuel_relay_core::protocol::{PUBLISH_PATH, SUBPROTOCOL, WATCH_PATH, decode_name};
use worker::{
    Context, Env, Headers, Method, Request, RequestInit, Response, Result, console_error, event,
};

use hub::{ROLE_HEADER, Role, TeamRef, Visitor};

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
    let is_websocket = req
        .headers()
        .get("Upgrade")?
        .is_some_and(|upgrade| upgrade.eq_ignore_ascii_case("websocket"));
    if !is_websocket {
        return Response::error("Expected a WebSocket", 426);
    }

    // Cloudflare sets this header itself, so a visitor can't fake it.
    let ip = req.headers().get("CF-Connecting-IP")?.unwrap_or_default();
    let limiter = env.rate_limiter("CONNECTIONS")?;
    if !limiter.limit(ip.clone()).await?.success {
        return Response::error("Too many connections, wait a minute", 429);
    }

    let offered = req
        .headers()
        .get("Sec-WebSocket-Protocol")?
        .unwrap_or_default();
    let mut keys = offered.split(',').map(str::trim);
    if keys.next() != Some(SUBPROTOCOL) {
        return Response::error("Unknown protocol", 400);
    }
    let keys: Vec<&str> = keys.collect();
    let teams: Vec<Team> = serde_json::from_str(&env.secret("TEAMS")?.to_string())?;

    let role = if path == PUBLISH_PATH {
        teams
            .iter()
            .find(|team| keys.iter().any(|key| team.can_publish(key)))
            .map(|team| Role::Publisher(TeamRef::from(team)))
    } else {
        let Some(name) = keys.iter().find_map(|text| decode_name(text)) else {
            return Response::error("Name missing", 400);
        };
        let teams: Vec<TeamRef> = teams
            .iter()
            .filter(|team| keys.iter().any(|key| team.can_watch(key)))
            .map(TeamRef::from)
            .collect();
        (!teams.is_empty()).then_some(Role::Viewer { name, teams })
    };
    let Some(role) = role else {
        return Response::error("Unknown key", 401);
    };

    // A new request, so nothing the caller sent can pose as a role.
    let headers = Headers::new();
    headers.set("Upgrade", "websocket")?;
    headers.set(ROLE_HEADER, &serde_json::to_string(&Visitor { ip, role })?)?;
    let mut init = RequestInit::new();
    init.with_method(Method::Get).with_headers(headers);
    env.durable_object("HUB")?
        .get_by_name("hub")?
        .fetch_with_request(Request::new_with_init("https://hub/", &init)?)
        .await
}
