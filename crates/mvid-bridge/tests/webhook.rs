//! Webhook handler tests: signature verification and channel-follow removals,
//! with a mock RoomControl.

use std::sync::{Arc, RwLock};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use base64::Engine;
use http_body_util::BodyExt;
use livekit_api::access_token::AccessToken;
use mvid_bridge::request::ChannelPolicy;
use mvid_bridge::rooms::{RecordingRooms, RoomControlError};
use mvid_bridge::shared::Shared;
use mvid_bridge::webhook::{HEALTH_PATH, WEBHOOK_PATH, WebhookState, router};
use mvid_mumble::{State, User};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

const KEY: &str = "APIwebhook";
const SECRET: &str = "webhook-secret-webhook-secret";
const H: &str = "0123456789abcdef0123456789abcdef01234567";

fn mirror() -> State {
    let mut st = State {
        session: Some(1),
        synced: true,
        ..Default::default()
    };
    for (session, ch, hash) in [(1u32, 0u32, None), (5, 7, Some(H)), (6, 0, None)] {
        st.users.insert(
            session,
            User {
                session,
                name: format!("user{session}"),
                channel_id: ch,
                hash: hash.map(str::to_string),
                ..Default::default()
            },
        );
    }
    st
}

fn setup(connected: bool) -> (axum::Router, Arc<RecordingRooms>, Arc<Shared>) {
    setup_with(connected, RecordingRooms::default())
}

fn setup_with(
    connected: bool,
    rooms: RecordingRooms,
) -> (axum::Router, Arc<RecordingRooms>, Arc<Shared>) {
    let shared = Arc::new(Shared::new("srvkey", ChannelPolicy::default()));
    if connected {
        shared.set_mirror(Some(Arc::new(RwLock::new(mirror()))));
    }
    let rooms = Arc::new(rooms);
    let app = router(Arc::new(WebhookState::new(
        KEY,
        SECRET,
        shared.clone(),
        rooms.clone(),
    )));
    (app, rooms, shared)
}

fn body(event: &str, room: &str, identity: &str) -> String {
    serde_json::json!({
        "event": event,
        "room": { "sid": "RM_x", "name": room },
        "participant": { "sid": "PA_x", "identity": identity },
        "id": "EV_x",
        "createdAt": "1700000000",
    })
    .to_string()
}

fn sign(body: &str, secret: &str) -> String {
    let sha = base64::engine::general_purpose::STANDARD.encode(Sha256::digest(body.as_bytes()));
    AccessToken::with_api_key(KEY, secret)
        .with_sha256(&sha)
        .to_jwt()
        .unwrap()
}

async fn post(app: &axum::Router, body: String, auth: Option<String>) -> StatusCode {
    let mut req =
        Request::post(WEBHOOK_PATH).header(header::CONTENT_TYPE, "application/webhook+json");
    if let Some(a) = auth {
        req = req.header(header::AUTHORIZATION, a);
    }
    app.clone()
        .oneshot(req.body(Body::from(body)).unwrap())
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn rejects_missing_and_bad_signatures() {
    let (app, rooms, _) = setup(true);
    let b = body("participant_joined", "mvid-srvkey-ch0", "s5-nocert");
    assert_eq!(post(&app, b.clone(), None).await, StatusCode::UNAUTHORIZED);
    assert_eq!(
        post(&app, b.clone(), Some(sign(&b, "wrong-secret"))).await,
        StatusCode::UNAUTHORIZED
    );
    // Valid token for a different body (tampered body).
    let other = body("participant_joined", "mvid-srvkey-ch7", "s5-nocert");
    assert_eq!(
        post(&app, b.clone(), Some(sign(&other, SECRET))).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post(&app, b, Some("garbage".into())).await,
        StatusCode::UNAUTHORIZED
    );
    assert!(rooms.calls().is_empty());
}

#[tokio::test]
async fn mismatched_channel_is_removed() {
    let (app, rooms, shared) = setup(true);
    // Session 5 is in channel 7 but joined channel 0's room.
    let id = format!("s5-{H}");
    let b = body("participant_joined", "mvid-srvkey-ch0", &id);
    assert_eq!(
        post(&app, b.clone(), Some(sign(&b, SECRET))).await,
        StatusCode::OK
    );
    assert_eq!(
        rooms.calls(),
        vec![("mvid-srvkey-ch0".to_string(), id.clone())]
    );
    assert!(!shared.tracker().contains(&id, "mvid-srvkey-ch0"));
}

#[tokio::test]
async fn mismatched_hash_unknown_session_and_certless_are_removed() {
    let (app, rooms, _) = setup(true);
    let cases = [
        (
            "mvid-srvkey-ch7",
            "s5-ffffffffffffffffffffffffffffffffffffffff".to_string(),
        ),
        ("mvid-srvkey-ch0", "s42-nocert".to_string()),
        // Session 6 exists and is in channel 0, but has no certificate.
        ("mvid-srvkey-ch0", "s6-nocert".to_string()),
    ];
    for (room, id) in &cases {
        let b = body("participant_joined", room, id);
        // "Bearer " prefix is accepted too.
        assert_eq!(
            post(
                &app,
                b.clone(),
                Some(format!("Bearer {}", sign(&b, SECRET)))
            )
            .await,
            StatusCode::OK
        );
    }
    let calls = rooms.calls();
    assert_eq!(calls.len(), 3);
    for ((room, id), (croom, cid)) in cases.iter().zip(calls.iter()) {
        assert_eq!((*room, id.as_str()), (croom.as_str(), cid.as_str()));
    }
}

#[tokio::test]
async fn matching_participant_is_kept_and_tracked() {
    let (app, rooms, shared) = setup(true);
    let id = format!("s5-{}", H.to_uppercase());
    let b = body("participant_joined", "mvid-srvkey-ch7", &id);
    assert_eq!(
        post(&app, b.clone(), Some(sign(&b, SECRET))).await,
        StatusCode::OK
    );
    assert!(rooms.calls().is_empty());
    assert!(shared.tracker().contains(&id, "mvid-srvkey-ch7"));

    // participant_left untracks.
    let b3 = body("participant_left", "mvid-srvkey-ch7", &id);
    assert_eq!(
        post(&app, b3.clone(), Some(sign(&b3, SECRET))).await,
        StatusCode::OK
    );
    assert!(!shared.tracker().contains(&id, "mvid-srvkey-ch7"));
    assert!(rooms.calls().is_empty());
}

#[tokio::test]
async fn foreign_rooms_are_ignored_and_disconnected_defers() {
    let (app, rooms, shared) = setup(false);
    let id = format!("s99-{H}");
    let b = body("participant_joined", "mvid-srvkey-ch7", &id);
    assert_eq!(
        post(&app, b.clone(), Some(sign(&b, SECRET))).await,
        StatusCode::OK
    );
    // Not connected to Mumble: deferred (tracked for reconciliation), not removed.
    assert!(rooms.calls().is_empty());
    assert!(shared.tracker().contains(&id, "mvid-srvkey-ch7"));

    let b = body("participant_joined", "some-other-room", "whoever");
    assert_eq!(
        post(&app, b.clone(), Some(sign(&b, SECRET))).await,
        StatusCode::OK
    );
    assert!(rooms.calls().is_empty());
    assert!(!shared.tracker().contains("whoever", "some-other-room"));
}

/// Regression: bridges of different Murmur servers may share one LiveKit
/// server (which sends every webhook to every URL); they must not kick each
/// other's participants.
#[tokio::test]
async fn other_server_keys_rooms_are_left_alone() {
    let (app, rooms, _) = setup(true);
    for id in [format!("s5-{H}"), "s77-nocert".to_string()] {
        let b = body("participant_joined", "mvid-otherkey-ch7", &id);
        assert_eq!(
            post(&app, b.clone(), Some(sign(&b, SECRET))).await,
            StatusCode::OK
        );
    }
    assert!(rooms.calls().is_empty());
}

/// Regression: a webhook-ordered removal that fails is retried in the
/// background, and the participant stays tracked until it succeeds.
#[tokio::test(start_paused = true)]
async fn failed_webhook_removal_is_retried_and_stays_tracked() {
    let (app, rooms, shared) = setup_with(
        true,
        RecordingRooms::failing(RoomControlError::Other("503".into()), Some(2)),
    );
    let id = format!("s5-{H}");
    let b = body("participant_joined", "mvid-srvkey-ch0", &id);
    assert_eq!(
        post(&app, b.clone(), Some(sign(&b, SECRET))).await,
        StatusCode::OK
    );
    assert_eq!(rooms.calls().len(), 1);
    assert!(shared.tracker().contains(&id, "mvid-srvkey-ch0"));
    // 1 s retry fails, 5 s retry succeeds.
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    assert_eq!(rooms.calls().len(), 2);
    assert!(shared.tracker().contains(&id, "mvid-srvkey-ch0"));
    tokio::time::sleep(std::time::Duration::from_secs(6)).await;
    assert_eq!(rooms.calls().len(), 3);
    assert!(!shared.tracker().contains(&id, "mvid-srvkey-ch0"));
}

#[tokio::test]
async fn malformed_body_is_bad_request() {
    let (app, _, _) = setup(true);
    let b = "{not json".to_string();
    assert_eq!(
        post(&app, b.clone(), Some(sign(&b, SECRET))).await,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn healthz_reports_status() {
    let (app, _, shared) = setup(true);
    shared
        .tracker()
        .joined("s5-x", "mvid-srvkey-ch7", std::time::Instant::now());
    let resp = app
        .clone()
        .oneshot(Request::get(HEALTH_PATH).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["status"], "ok");
    assert_eq!(v["mumble_connected"], true);
    assert_eq!(v["users"], 2);
    assert_eq!(v["rooms"], 1);

    let (app, _, _) = setup(false);
    let resp = app
        .oneshot(Request::get(HEALTH_PATH).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["mumble_connected"], false);
}
