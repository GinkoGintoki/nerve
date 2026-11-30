//! Sign-up, login, invites, roles.

mod common;

use nerve_proto::{PROTOCOL_VERSION, Role, ServerInfo, User};
use nerve_server::store;
use serde_json::json;

#[tokio::test]
async fn health_info_and_unknown_endpoints() {
    let s = common::start().await;
    assert_eq!(s.get("/api/health", None).await.0, 200);

    let (status, body) = s.get("/api/info", None).await;
    assert_eq!(status, 200);
    let info: ServerInfo = serde_json::from_value(body).unwrap();
    assert_eq!(info.name, "Nerve");
    assert_eq!(info.protocol, PROTOCOL_VERSION);

    let (status, body) = s.get("/api/nope", None).await;
    assert_eq!((status, body["code"].as_str()), (404, Some("not_found")));
}

#[tokio::test]
async fn first_account_becomes_owner_and_bootstrap_invite_is_single_use() {
    let s = common::start().await;
    let (status, preview) = s
        .get(&format!("/api/invites/{}", s.owner_invite), None)
        .await;
    assert_eq!(
        (status, preview["server_name"].as_str()),
        (200, Some("Nerve"))
    );

    let owner = s.owner().await;
    assert_eq!(owner.user.role, Role::Owner);
    assert_eq!(owner.user.username, "owner");

    let (status, body) = s.register(&s.owner_invite, "sneaky").await;
    assert_eq!(
        (status, body["code"].as_str()),
        (400, Some("invalid_invite"))
    );
    assert_eq!(
        nerve_server::owner_invite_if_needed(&s.db).await.unwrap(),
        None
    );
}

#[tokio::test]
async fn registration_validates_input() {
    let s = common::start().await;
    let owner = s.owner().await;
    let code = s.invite(&owner.token).await;

    let cases = [
        (
            json!({"invite": code, "username": "a", "password": "password123"}),
            "invalid_username",
        ),
        (
            json!({"invite": code, "username": "has space", "password": "password123"}),
            "invalid_username",
        ),
        (
            json!({"invite": code, "username": "bob", "password": "short"}),
            "invalid_password",
        ),
        (
            json!({"invite": code, "username": "bob", "password": "password123", "display_name": " "}),
            "invalid_display_name",
        ),
        (
            json!({"invite": "nope", "username": "bob", "password": "password123"}),
            "invalid_invite",
        ),
        (json!({"username": "bob"}), "invalid_body"),
    ];
    for (body, expected) in cases {
        let (status, reply) = s.post("/api/auth/register", None, body.clone()).await;
        assert_eq!(
            reply["code"].as_str(),
            Some(expected),
            "{body} -> {status} {reply}"
        );
        assert!((400..500).contains(&status));
    }

    // Usernames are case-insensitive, and display names default to the username.
    let (status, reply) = s.register(&code, "Bob").await;
    assert_eq!(status, 201);
    assert_eq!(reply["user"]["username"], "bob");
    assert_eq!(reply["user"]["display_name"], "bob");
}

#[tokio::test]
async fn taken_username_does_not_use_up_the_invite() {
    let s = common::start().await;
    let owner = s.owner().await;
    let (_, invite) = s
        .post("/api/invites", Some(&owner.token), json!({ "max_uses": 1 }))
        .await;
    let code = invite["code"].as_str().unwrap();

    let (status, body) = s.register(code, "owner").await;
    assert_eq!(
        (status, body["code"].as_str()),
        (409, Some("username_taken"))
    );
    // The failed attempt rolled back, so the single use is still available.
    assert_eq!(s.register(code, "carol").await.0, 201);
    assert_eq!(s.register(code, "dave").await.1["code"], "invalid_invite");
}

#[tokio::test]
async fn expired_and_deleted_invites_are_rejected() {
    let s = common::start().await;
    let owner = s.owner().await;
    s.db.call(|c| {
        store::insert_invite(
            c,
            "expired123",
            None,
            Role::Member,
            None,
            Some(store::now_ms() - 1),
        )
    })
    .await
    .unwrap();
    assert_eq!(s.get("/api/invites/expired123", None).await.0, 404);
    assert_eq!(
        s.register("expired123", "late").await.1["code"],
        "invalid_invite"
    );

    let code = s.invite(&owner.token).await;
    assert_eq!(
        s.delete(&format!("/api/invites/{code}"), Some(&owner.token))
            .await
            .0,
        204
    );
    assert_eq!(s.register(&code, "gone").await.1["code"], "invalid_invite");
}

#[tokio::test]
async fn login_logout_and_sessions() {
    let s = common::start().await;
    s.owner().await;

    let (status, body) = s
        .post(
            "/api/auth/login",
            None,
            json!({"username": " OWNER ", "password": "password123"}),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let token = body["token"].as_str().unwrap().to_owned();

    let (status, me) = s.get("/api/users/me", Some(&token)).await;
    assert_eq!((status, me["username"].as_str()), (200, Some("owner")));

    let (status, body) = s
        .post(
            "/api/auth/login",
            None,
            json!({"username": "owner", "password": "wrong-password"}),
        )
        .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (401, Some("invalid_credentials"))
    );
    let (status, body) = s
        .post(
            "/api/auth/login",
            None,
            json!({"username": "nobody", "password": "password123"}),
        )
        .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (401, Some("invalid_credentials"))
    );

    assert_eq!(
        s.post("/api/auth/logout", Some(&token), json!({})).await.0,
        204
    );
    assert_eq!(s.get("/api/users/me", Some(&token)).await.0, 401);
    assert_eq!(s.get("/api/users/me", None).await.0, 401);
    assert_eq!(s.get("/api/users/me", Some("garbage")).await.0, 401);
}

#[tokio::test]
async fn repeated_wrong_passwords_lock_the_username() {
    let s = common::start().await;
    s.owner().await;
    for _ in 0..nerve_server::auth::LoginThrottle::MAX_FAILURES {
        let (status, _) = s
            .post(
                "/api/auth/login",
                None,
                json!({"username": "owner", "password": "wrong-password"}),
            )
            .await;
        assert_eq!(status, 401);
    }
    // Even the right password is refused while locked.
    let (status, body) = s
        .post(
            "/api/auth/login",
            None,
            json!({"username": "owner", "password": "password123"}),
        )
        .await;
    assert_eq!((status, body["code"].as_str()), (429, Some("rate_limited")));
}

#[tokio::test]
async fn roles_gate_admin_actions() {
    let s = common::start().await;
    let owner = s.owner().await;
    let alice = s.member(&owner.token, "alice").await;
    let bob = s.member(&owner.token, "bob").await;
    assert_eq!(alice.user.role, Role::Member);

    // Members can't manage invites, channels or roles.
    assert_eq!(
        s.post("/api/invites", Some(&alice.token), json!({}))
            .await
            .0,
        403
    );
    assert_eq!(s.get("/api/invites", Some(&alice.token)).await.0, 403);
    let new_channel = json!({"name": "games", "kind": "text"});
    assert_eq!(
        s.post("/api/channels", Some(&alice.token), new_channel.clone())
            .await
            .0,
        403
    );
    let promote = json!({"role": "admin"});
    let bob_path = format!("/api/users/{}", bob.user.id);
    assert_eq!(
        s.patch(&bob_path, Some(&alice.token), promote.clone())
            .await
            .0,
        403
    );

    // The owner promotes alice; now she can.
    let alice_path = format!("/api/users/{}", alice.user.id);
    let (status, body) = s
        .patch(&alice_path, Some(&owner.token), promote.clone())
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        serde_json::from_value::<User>(body).unwrap().role,
        Role::Admin
    );
    assert_eq!(
        s.post("/api/channels", Some(&alice.token), new_channel)
            .await
            .0,
        201
    );
    assert_eq!(
        s.post("/api/invites", Some(&alice.token), json!({}))
            .await
            .0,
        201
    );

    // Only the owner changes roles; nobody becomes a second owner.
    assert_eq!(s.patch(&bob_path, Some(&alice.token), promote).await.0, 403);
    let (status, body) = s
        .patch(&bob_path, Some(&owner.token), json!({"role": "owner"}))
        .await;
    assert_eq!((status, body["code"].as_str()), (400, Some("invalid_role")));
    let own_path = format!("/api/users/{}", owner.user.id);
    let (status, _) = s
        .patch(&own_path, Some(&owner.token), json!({"role": "member"}))
        .await;
    assert_eq!(status, 400);
}

#[tokio::test]
async fn display_name_can_be_changed() {
    let s = common::start().await;
    let owner = s.owner().await;
    let (status, body) = s
        .patch(
            "/api/users/me",
            Some(&owner.token),
            json!({"display_name": " Гинко "}),
        )
        .await;
    assert_eq!(
        (status, body["display_name"].as_str()),
        (200, Some("Гинко"))
    );
    let (_, users) = s.get("/api/users", Some(&owner.token)).await;
    assert_eq!(users[0]["display_name"], "Гинко");
}
