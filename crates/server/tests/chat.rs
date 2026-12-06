//! Channels, messages and live events over the gateway.

mod common;

use std::time::Duration;

use nerve_proto::{ClientEvent, Message, ServerEvent, close_code};
use serde_json::json;

#[tokio::test]
async fn default_channels_exist() {
    let s = common::start().await;
    let owner = s.owner().await;
    let (status, channels) = s.get("/api/channels", Some(&owner.token)).await;
    assert_eq!(status, 200);
    assert_eq!(channels[0]["name"], "general");
    assert_eq!(channels[0]["kind"], "text");
    assert_eq!(channels[1]["name"], "General");
    assert_eq!(channels[1]["kind"], "voice");
    assert_eq!(s.get("/api/channels", None).await.0, 401);
}

#[tokio::test]
async fn messages_are_stored_and_paginated() {
    let s = common::start().await;
    let owner = s.owner().await;
    let general = s.general(&owner.token).await;

    let mut ids = Vec::new();
    for i in 0..5 {
        let (status, body) = s
            .send_message(&owner.token, general, &format!("msg {i}"))
            .await;
        assert_eq!(status, 201, "{body}");
        ids.push(body["id"].as_i64().unwrap());
    }
    assert!(ids.windows(2).all(|w| w[0] < w[1]), "ids increase: {ids:?}");

    let page = |query: String| {
        let s = &s;
        let token = owner.token.clone();
        async move {
            let (status, body) = s
                .get(
                    &format!("/api/channels/{general}/messages{query}"),
                    Some(&token),
                )
                .await;
            assert_eq!(status, 200, "{body}");
            serde_json::from_value::<Vec<Message>>(body)
                .unwrap()
                .into_iter()
                .map(|m| m.content)
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(
        page("".into()).await,
        ["msg 0", "msg 1", "msg 2", "msg 3", "msg 4"]
    );
    assert_eq!(page("?limit=2".into()).await, ["msg 3", "msg 4"]);
    assert_eq!(
        page(format!("?before={}&limit=2", ids[3])).await,
        ["msg 1", "msg 2"]
    );
    assert_eq!(page(format!("?after={}", ids[2])).await, ["msg 3", "msg 4"]);

    let (status, _) = s
        .get(
            &format!("/api/channels/{general}/messages?before=1&after=1"),
            Some(&owner.token),
        )
        .await;
    assert_eq!(status, 400);
}

#[tokio::test]
async fn message_input_is_validated() {
    let s = common::start().await;
    let owner = s.owner().await;
    let general = s.general(&owner.token).await;
    let (_, channels) = s.get("/api/channels", Some(&owner.token)).await;
    let voice = channels[1]["id"].as_i64().unwrap();

    assert_eq!(
        s.send_message(&owner.token, general, "   ").await.1["code"],
        "empty_message"
    );
    let long = "x".repeat(nerve_proto::MESSAGE_MAX + 1);
    assert_eq!(
        s.send_message(&owner.token, general, &long).await.1["code"],
        "message_too_long"
    );
    assert_eq!(
        s.send_message(&owner.token, voice, "hi").await.1["code"],
        "not_text_channel"
    );
    assert_eq!(s.send_message(&owner.token, 9999, "hi").await.0, 404);

    // Replies must point at a message in the same channel.
    let (_, other) = s
        .post(
            "/api/channels",
            Some(&owner.token),
            json!({"name": "other", "kind": "text"}),
        )
        .await;
    let other = other["id"].as_i64().unwrap();
    let (_, elsewhere) = s.send_message(&owner.token, other, "over here").await;
    let (status, body) = s
        .post(
            &format!("/api/channels/{general}/messages"),
            Some(&owner.token),
            json!({"content": "re", "reply_to": elsewhere["id"]}),
        )
        .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (400, Some("invalid_reply"))
    );

    let (_, original) = s.send_message(&owner.token, general, "original").await;
    let (status, reply) = s
        .post(
            &format!("/api/channels/{general}/messages"),
            Some(&owner.token),
            json!({"content": "re", "reply_to": original["id"]}),
        )
        .await;
    assert_eq!(status, 201);
    assert_eq!(reply["reply_to"], original["id"]);
}

#[tokio::test]
async fn only_authors_edit_and_authors_or_admins_delete() {
    let s = common::start().await;
    let owner = s.owner().await;
    let alice = s.member(&owner.token, "alice").await;
    let bob = s.member(&owner.token, "bob").await;
    let general = s.general(&owner.token).await;

    let (_, msg) = s.send_message(&alice.token, general, "hello").await;
    let path = format!("/api/messages/{}", msg["id"]);
    assert!(msg["edited_at"].is_null());

    assert_eq!(
        s.patch(&path, Some(&bob.token), json!({"content": "hacked"}))
            .await
            .0,
        403
    );
    assert_eq!(
        s.patch(&path, Some(&owner.token), json!({"content": "hacked"}))
            .await
            .0,
        403
    );
    let (status, edited) = s
        .patch(&path, Some(&alice.token), json!({"content": "hello!"}))
        .await;
    assert_eq!(status, 200);
    assert_eq!(edited["content"], "hello!");
    assert!(edited["edited_at"].is_i64());

    assert_eq!(s.delete(&path, Some(&bob.token)).await.0, 403);
    assert_eq!(s.delete(&path, Some(&owner.token)).await.0, 204); // admin moderation
    assert_eq!(s.delete(&path, Some(&alice.token)).await.0, 404);
}

#[tokio::test]
async fn gateway_ready_snapshot_and_presence() {
    let s = common::start().await;
    let owner = s.owner().await;
    let alice = s.member(&owner.token, "alice").await;

    let (mut owner_gw, ready) = s.gateway(&owner.token).await;
    let ServerEvent::Ready {
        user,
        users,
        channels,
        online,
        voice,
    } = ready
    else {
        unreachable!()
    };
    assert_eq!(user.id, owner.user.id);
    assert_eq!(users.len(), 2);
    assert_eq!(channels.len(), 2);
    assert_eq!(online, vec![owner.user.id]);
    assert_eq!(voice, []);

    let (alice_gw, ready) = s.gateway(&alice.token).await;
    let ServerEvent::Ready { online, .. } = ready else {
        unreachable!()
    };
    assert_eq!(online, vec![owner.user.id, alice.user.id]);
    owner_gw
        .expect(|e| {
            *e == ServerEvent::Presence {
                user_id: alice.user.id,
                online: true,
            }
        })
        .await;

    alice_gw.close().await;
    owner_gw
        .expect(|e| {
            *e == ServerEvent::Presence {
                user_id: alice.user.id,
                online: false,
            }
        })
        .await;
}

#[tokio::test]
async fn gateway_delivers_live_chat_events() {
    let s = common::start().await;
    let owner = s.owner().await;
    let alice = s.member(&owner.token, "alice").await;
    let general = s.general(&owner.token).await;
    let (mut gw, _) = s.gateway(&owner.token).await;

    // New message, with the sender's nonce echoed back.
    let (_, sent) = s
        .post(
            &format!("/api/channels/{general}/messages"),
            Some(&alice.token),
            json!({"content": "hi all", "nonce": "local-1"}),
        )
        .await;
    let event = gw
        .expect(|e| matches!(e, ServerEvent::MessageCreated { .. }))
        .await;
    let ServerEvent::MessageCreated { message, nonce } = event else {
        unreachable!()
    };
    assert_eq!(message.content, "hi all");
    assert_eq!(message.author_id, alice.user.id);
    assert_eq!(nonce.as_deref(), Some("local-1"));

    // Edit and delete.
    let path = format!("/api/messages/{}", sent["id"]);
    s.patch(&path, Some(&alice.token), json!({"content": "hi everyone"}))
        .await;
    let event = gw
        .expect(|e| matches!(e, ServerEvent::MessageUpdated { .. }))
        .await;
    let ServerEvent::MessageUpdated { message } = event else {
        unreachable!()
    };
    assert_eq!(message.content, "hi everyone");
    s.delete(&path, Some(&alice.token)).await;
    gw.expect(|e| {
        *e == ServerEvent::MessageDeleted {
            channel_id: general,
            message_id: message.id,
        }
    })
    .await;

    // Channel lifecycle; deleting a channel deletes its messages.
    let (_, channel) = s
        .post(
            "/api/channels",
            Some(&owner.token),
            json!({"name": "Game Night", "kind": "text"}),
        )
        .await;
    assert_eq!(channel["name"], "game-night");
    let id = channel["id"].as_i64().unwrap();
    gw.expect(|e| matches!(e, ServerEvent::ChannelCreated { channel } if channel.id == id))
        .await;
    let (_, renamed) = s
        .patch(
            &format!("/api/channels/{id}"),
            Some(&owner.token),
            json!({"name": "games"}),
        )
        .await;
    assert_eq!(renamed["name"], "games");
    gw.expect(|e| matches!(e, ServerEvent::ChannelUpdated { channel } if channel.name == "games"))
        .await;
    s.send_message(&owner.token, id, "doomed").await;
    assert_eq!(
        s.delete(&format!("/api/channels/{id}"), Some(&owner.token))
            .await
            .0,
        204
    );
    gw.expect(|e| *e == ServerEvent::ChannelDeleted { channel_id: id })
        .await;
    let messages_left: i64 =
        s.db.call(move |c| {
            c.query_row(
                "SELECT count(*) FROM messages WHERE channel_id = ?1",
                [id],
                |r| r.get(0),
            )
        })
        .await
        .unwrap();
    assert_eq!(messages_left, 0);

    // Someone joins.
    let carol = s.member(&owner.token, "carol").await;
    gw.expect(|e| matches!(e, ServerEvent::UserJoined { user } if user.id == carol.user.id))
        .await;
}

#[tokio::test]
async fn typing_reaches_others_but_not_yourself() {
    let s = common::start().await;
    let owner = s.owner().await;
    let alice = s.member(&owner.token, "alice").await;
    let general = s.general(&owner.token).await;
    let (mut owner_gw, _) = s.gateway(&owner.token).await;
    let (mut alice_gw, _) = s.gateway(&alice.token).await;

    alice_gw
        .send(&ClientEvent::Typing {
            channel_id: general,
        })
        .await;
    owner_gw
        .expect(|e| {
            *e == ServerEvent::Typing {
                channel_id: general,
                user_id: alice.user.id,
            }
        })
        .await;
    alice_gw
        .expect_none(Duration::from_millis(300), |e| {
            matches!(e, ServerEvent::Typing { .. })
        })
        .await;

    // A burst of typing events is throttled to one.
    for _ in 0..5 {
        alice_gw
            .send(&ClientEvent::Typing {
                channel_id: general,
            })
            .await;
    }
    owner_gw
        .expect_none(Duration::from_millis(300), |e| {
            matches!(e, ServerEvent::Typing { .. })
        })
        .await;
}

#[tokio::test]
async fn gateway_rejects_bad_clients() {
    let s = common::start().await;
    let owner = s.owner().await;

    let mut gw = s.gateway_raw().await;
    gw.send(&ClientEvent::Identify {
        token: "wrong".into(),
    })
    .await;
    assert_eq!(gw.close_code().await, Some(close_code::UNAUTHORIZED));

    let mut gw = s.gateway_raw().await;
    gw.send_raw("not json").await;
    assert_eq!(gw.close_code().await, Some(close_code::UNAUTHORIZED));

    let (mut gw, _) = s.gateway(&owner.token).await;
    gw.send_raw(r#"{"op":"launch_missiles"}"#).await;
    assert_eq!(gw.close_code().await, Some(close_code::BAD_EVENT));
}
