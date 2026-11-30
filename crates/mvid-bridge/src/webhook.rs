//! HTTP server: LiveKit webhooks and health.
//!
//! * `POST /livekit/webhook` — LiveKit webhook (body signed via the JWT in the
//!   `Authorization` header). `participant_joined` is checked against the
//!   Mumble mirror and offending participants are removed.
//! * `GET /healthz` — `200` with a JSON [`Status`].

use std::sync::Arc;
use std::time::Instant;

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, post};
use livekit_api::access_token::TokenVerifier;
use livekit_api::webhooks::{WebhookError, WebhookReceiver};
use mvid_proto::identity::parse_room_name;
use tracing::{debug, info, warn};

use crate::enforce::{Attempt, Verdict, attempt_removal, check_participant, retry_removal};
use crate::rooms::{Removal, RoomControl};
use crate::shared::{Shared, Status};

/// Path of the webhook endpoint.
pub const WEBHOOK_PATH: &str = "/livekit/webhook";
/// Path of the health endpoint.
pub const HEALTH_PATH: &str = "/healthz";

/// Handler state.
pub struct WebhookState {
    receiver: WebhookReceiver,
    shared: Arc<Shared>,
    rooms: Arc<dyn RoomControl>,
}

impl WebhookState {
    /// Webhooks are verified with the LiveKit API key/secret.
    pub fn new(
        api_key: &str,
        api_secret: &str,
        shared: Arc<Shared>,
        rooms: Arc<dyn RoomControl>,
    ) -> Self {
        Self {
            receiver: WebhookReceiver::new(TokenVerifier::with_api_key(api_key, api_secret)),
            shared,
            rooms,
        }
    }
}

/// The axum router for the bridge's HTTP server.
pub fn router(state: Arc<WebhookState>) -> Router {
    Router::new()
        .route(WEBHOOK_PATH, post(webhook))
        .route(HEALTH_PATH, get(healthz))
        .with_state(state)
}

async fn healthz(State(st): State<Arc<WebhookState>>) -> Json<Status> {
    Json(st.shared.status())
}

async fn webhook(
    State(st): State<Arc<WebhookState>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        warn!("webhook without Authorization header");
        return (StatusCode::UNAUTHORIZED, "missing authorization").into_response();
    };
    let token = auth.strip_prefix("Bearer ").unwrap_or(auth).trim();
    let event = match st.receiver.receive(&body, token) {
        Ok(ev) => ev,
        Err(
            e @ (WebhookError::InvalidSignature
            | WebhookError::InvalidAuth(_)
            | WebhookError::InvalidBase64(_)),
        ) => {
            warn!(error = %e, "rejected webhook with invalid signature");
            return (StatusCode::UNAUTHORIZED, "invalid signature").into_response();
        }
        Err(e @ WebhookError::InvalidData(_)) => {
            warn!(error = %e, "rejected malformed webhook body");
            return (StatusCode::BAD_REQUEST, "invalid body").into_response();
        }
    };
    let room = event.room.as_ref().map(|r| r.name.as_str()).unwrap_or("");
    let identity = event
        .participant
        .as_ref()
        .map(|p| p.identity.as_str())
        .unwrap_or("");
    let removals = process_event(&st.shared, &event.event, room, identity, Instant::now());
    for r in removals {
        // The first attempt runs inline; transient failures are retried in
        // the background (LiveKit does not redeliver a webhook we answered
        // with 200, and nothing else would catch this participant soon).
        // Until the removal succeeds the pair stays tracked, so the room
        // sweep finds it again if every retry fails.
        if attempt_removal(&st.shared, st.rooms.as_ref(), &r).await == Attempt::Failed {
            let shared = st.shared.clone();
            let rooms = st.rooms.clone();
            tokio::spawn(async move {
                retry_removal(&shared, rooms.as_ref(), &r).await;
            });
        }
    }
    (StatusCode::OK, "ok").into_response()
}

/// Applies a verified webhook event to the tracker and returns participants
/// to remove. Participants to remove stay tracked until the removal succeeds
/// (see [`crate::enforce::attempt_removal`]).
pub fn process_event(
    shared: &Shared,
    event: &str,
    room: &str,
    identity: &str,
    now: Instant,
) -> Vec<Removal> {
    debug!(event, room, identity, "webhook");
    match event {
        "participant_joined" => {
            if room.is_empty() || identity.is_empty() || parse_room_name(room).is_none() {
                return Vec::new();
            }
            shared.tracker().joined(identity, room, now);
            let verdict = shared.with_state(|st| {
                check_participant(st, shared.server_key(), shared.policy(), room, identity)
            });
            match verdict {
                Verdict::Remove(reason) => {
                    info!(
                        room,
                        identity, reason, "participant does not match Mumble state; removing"
                    );
                    vec![Removal {
                        room: room.to_string(),
                        identity: identity.to_string(),
                        reason,
                    }]
                }
                Verdict::Defer => {
                    info!(
                        room,
                        identity, "Mumble not synced; participant will be checked after reconnect"
                    );
                    Vec::new()
                }
                Verdict::Allow | Verdict::Ignore => Vec::new(),
            }
        }
        "participant_left" | "participant_connection_aborted" => {
            if !room.is_empty() && !identity.is_empty() {
                shared.tracker().left(identity, room);
            }
            Vec::new()
        }
        "room_finished" => {
            if !room.is_empty() {
                shared.tracker().room_finished(room);
            }
            Vec::new()
        }
        _ => Vec::new(),
    }
}
