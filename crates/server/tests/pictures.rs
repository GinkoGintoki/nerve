//! Pictures in messages.

mod common;

use std::io::Cursor;
use std::path::Path;
use std::time::{Duration, Instant};

use image::{DynamicImage, ImageFormat, Rgb, RgbImage};
use nerve_proto::{
    ClientEvent, Message, PICTURE_MAX_BYTES, PICTURES_PER_MESSAGE, Picture, PictureFormat,
    ServerEvent, StreamInfo,
};
use nerve_server::db::Db;
use nerve_server::pictures::{self, Pictures};
use nerve_server::{AppState, store};
use serde_json::{Value, json};

const GB: u64 = 1_000_000_000;

fn picture(width: u32, height: u32, format: ImageFormat, shade: u8) -> Vec<u8> {
    let image = RgbImage::from_fn(width, height, |x, y| Rgb([x as u8, y as u8, shade]));
    let mut bytes = Cursor::new(Vec::new());
    DynamicImage::from(image)
        .write_to(&mut bytes, format)
        .unwrap();
    bytes.into_inner()
}

fn png(shade: u8) -> Vec<u8> {
    picture(40, 30, ImageFormat::Png, shade)
}

async fn start(folder: &Path, room: u64) -> common::Server {
    let pictures = Pictures::of(folder.to_owned(), room, 8);
    common::start_with(|state| state.with_pictures(pictures)).await
}

async fn upload(
    s: &common::Server,
    token: Option<&str>,
    name: &str,
    body: Vec<u8>,
) -> common::Reply {
    let mut request = reqwest::Client::new()
        .post(format!("{}/api/pictures?name={name}", s.base))
        .body(body);
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    let reply = request.send().await.unwrap();
    let status = reply.status().as_u16();
    (status, reply.json().await.unwrap_or(Value::Null))
}

async fn upload_small(s: &common::Server, token: &str, id: &str, body: Vec<u8>) -> u16 {
    let request = reqwest::Client::new()
        .put(format!("{}/api/pictures/{id}/small", s.base))
        .bearer_auth(token)
        .body(body);
    request.send().await.unwrap().status().as_u16()
}

/// One that's on the server now.
async fn uploaded(s: &common::Server, token: &str, body: Vec<u8>) -> Picture {
    let (status, reply) = upload(s, Some(token), "cat.png", body).await;
    assert_eq!(status, 201, "{reply}");
    serde_json::from_value(reply).unwrap()
}

async fn send(
    s: &common::Server,
    token: &str,
    channel: i64,
    text: &str,
    pictures: &[&str],
) -> common::Reply {
    let path = format!("/api/channels/{channel}/messages");
    let body = json!({ "content": text, "pictures": pictures, "nonce": "n" });
    s.post(&path, Some(token), body).await
}

async fn sent(
    s: &common::Server,
    token: &str,
    channel: i64,
    text: &str,
    pictures: &[&str],
) -> Message {
    let (status, reply) = send(s, token, channel, text, pictures).await;
    assert_eq!(status, 201, "{reply}");
    serde_json::from_value(reply).unwrap()
}

fn files(folder: &Path) -> usize {
    std::fs::read_dir(folder).map_or(0, |entries| entries.count())
}

#[tokio::test]
async fn everyone_gets_the_pictures_of_a_message() {
    let folder = tempfile::tempdir().unwrap();
    let s = start(folder.path(), GB).await;
    let owner = s.owner().await;
    let lera = s.member(&owner.token, "lera").await;
    let general = s.general(&owner.token).await;
    let (mut watching, _) = s.gateway(&owner.token).await;

    let kinds = [
        (ImageFormat::Png, PictureFormat::Png, "image/png"),
        (ImageFormat::Jpeg, PictureFormat::Jpeg, "image/jpeg"),
        (ImageFormat::WebP, PictureFormat::Webp, "image/webp"),
        (ImageFormat::Gif, PictureFormat::Gif, "image/gif"),
    ];
    let mut whole = Vec::new();
    let mut pictures = Vec::new();
    for (format, known, _) in kinds {
        let content = picture(900, 600, format, 7);
        let picture = uploaded(&s, &lera.token, content.clone()).await;
        assert_eq!((picture.width, picture.height), (900, 600));
        assert_eq!(picture.format, known);
        assert_eq!(picture.moves, known == PictureFormat::Gif);
        assert_eq!(picture.size, content.len() as u64);
        whole.push(content);
        pictures.push(picture);
    }
    let small = picture(600, 400, ImageFormat::Jpeg, 7);
    assert_eq!(
        upload_small(&s, &lera.token, &pictures[0].id, small.clone()).await,
        204
    );

    // In the order that the message says.
    pictures.reverse();
    whole.reverse();
    let ids: Vec<_> = pictures.iter().map(|p| p.id.as_str()).collect();
    let message = sent(&s, &lera.token, general, "look!", &ids).await;
    assert_eq!(message.content, "look!");
    assert_eq!(message.pictures, pictures);
    let news = watching
        .expect(|e| matches!(e, ServerEvent::MessageCreated { .. }))
        .await;
    let nonce = Some("n".to_owned());
    let expected = ServerEvent::MessageCreated {
        message: message.clone(),
        nonce,
    };
    assert_eq!(news, expected);

    // Whoever comes later gets them with the messages, each with its own.
    let other = uploaded(&s, &owner.token, png(3)).await;
    let second = sent(&s, &owner.token, general, "", &[&other.id]).await;
    let (_, page) = s
        .get(
            &format!("/api/channels/{general}/messages"),
            Some(&owner.token),
        )
        .await;
    // Apps up to 0.2.4 only know `content`.
    let name = "cat.png";
    let old = format!("look!\n[{name}, {name}, {name}, {name}: update Nerve to see it]");
    assert_eq!(page[0]["content"], old);
    assert_eq!(page[1]["content"], "[cat.png: update Nerve to see it]");
    let page: Vec<Message> = serde_json::from_value(page).unwrap();
    assert_eq!(page, [message, second]);

    for (n, picture) in pictures.iter().enumerate() {
        let path = format!("/api/pictures/{}", picture.id);
        assert_eq!(
            s.download(&path, &owner.token).await,
            (200, whole[n].clone())
        );
        let reply = reqwest::Client::new()
            .get(format!("{}{path}", s.base))
            .bearer_auth(&owner.token)
            .send()
            .await
            .unwrap();
        let (_, _, kind) = kinds[kinds.len() - 1 - n];
        assert_eq!(reply.headers()["content-type"], kind);
        assert_eq!(reply.headers()["x-content-type-options"], "nosniff");
        // The whole one if nobody made a smaller copy.
        let expected = if n == 3 { &small } else { &whole[n] };
        let small = s.download(&format!("{path}/small"), &owner.token).await;
        assert_eq!(small, (200, expected.clone()));
        // Not for strangers.
        assert_eq!(s.get(&path, None).await.0, 401);
        assert_eq!(s.get(&format!("{path}/small"), None).await.0, 401);
    }
}

#[tokio::test]
async fn a_picture_belongs_to_whoever_uploaded_it_until_its_sent() {
    let folder = tempfile::tempdir().unwrap();
    let s = start(folder.path(), GB).await;
    let owner = s.owner().await;
    let lera = s.member(&owner.token, "lera").await;
    let general = s.general(&owner.token).await;
    let mine = uploaded(&s, &lera.token, png(1)).await;
    let path = format!("/api/pictures/{}", mine.id);

    assert_eq!(s.download(&path, &lera.token).await.0, 200);
    assert_eq!(s.download(&path, &owner.token).await.0, 404);
    let (status, reply) = send(&s, &owner.token, general, "mine!", &[&mine.id]).await;
    assert_eq!((status, &reply["code"]), (400, &json!("unknown_picture")));
    assert_eq!(s.delete(&path, Some(&owner.token)).await.0, 404);
    assert_eq!(upload_small(&s, &owner.token, &mine.id, png(2)).await, 404);

    // Taken out again.
    let other = uploaded(&s, &lera.token, png(2)).await;
    assert_eq!(files(folder.path()), 2);
    let removed = s
        .delete(&format!("/api/pictures/{}", other.id), Some(&lera.token))
        .await;
    assert_eq!(removed.0, 204);
    assert_eq!(files(folder.path()), 1);
    let both = send(&s, &lera.token, general, "", &[&mine.id, &other.id]).await;
    assert_eq!(both.0, 400, "{}", both.1);
    // Nothing is left of the message that couldn't be sent.
    let messages = format!("/api/channels/{general}/messages");
    assert_eq!(s.get(&messages, Some(&lera.token)).await.1, json!([]));

    sent(&s, &lera.token, general, "", &[&mine.id]).await;
    let (status, reply) = send(&s, &lera.token, general, "", &[&mine.id]).await;
    assert_eq!((status, &reply["code"]), (409, &json!("already_sent")));
    // From now on it goes with its message only, and stays as it is.
    assert_eq!(s.delete(&path, Some(&lera.token)).await.0, 404);
    assert_eq!(upload_small(&s, &lera.token, &mine.id, png(2)).await, 404);
    assert_eq!(s.download(&path, &owner.token).await.0, 200);
}

#[tokio::test]
async fn only_real_pictures_of_a_bearable_size_are_taken() {
    let folder = tempfile::tempdir().unwrap();
    let s = start(folder.path(), GB).await;
    let owner = s.owner().await;
    let fine = png(1);
    let wide = |width: u32, height: u32| {
        let mut bomb = fine.clone();
        bomb[16..20].copy_from_slice(&width.to_be_bytes());
        bomb[20..24].copy_from_slice(&height.to_be_bytes());
        bomb
    };
    // The checksum behind the size is wrong now, too, but a GIF has none.
    let mut gif = picture(40, 30, ImageFormat::Gif, 1);
    gif[6..10].copy_from_slice(&[0xff; 4]);
    let mut huge = fine.clone();
    huge.resize(PICTURE_MAX_BYTES + 1, 0);
    let mut most = fine.clone();
    most.resize(PICTURE_MAX_BYTES, 0);
    for (what, body, status) in [
        ("empty", vec![], 400),
        ("text", b"<svg onload=alert(1)>".to_vec(), 400),
        ("program", b"MZ\x90\0\x03\0\0\0".to_vec(), 400),
        ("only a beginning", fine[..12].to_vec(), 400),
        ("too wide", wide(60_000, 1), 400),
        ("too many pixels", wide(16_000, 16_000), 400),
        ("gif bomb", gif, 400),
        ("huge", huge, 413),
        ("just not huge", most, 201),
        ("fine", fine.clone(), 201),
    ] {
        // Whatever the name says.
        let (got, body) = upload(&s, Some(&owner.token), "cat.png", body).await;
        assert_eq!(got, status, "{what}: {body}");
        let told = body["message"].is_string() || status == 201;
        assert!(told, "{what}: {body}");
    }
    assert_eq!(upload(&s, None, "cat.png", fine).await.0, 401);
    assert_eq!(files(folder.path()), 2);

    let mine = uploaded(&s, &owner.token, png(2)).await;
    for (what, body, status) in [
        ("text", b"hello".to_vec(), 400),
        ("gif", picture(40, 30, ImageFormat::Gif, 1), 400),
        ("large", picture(801, 10, ImageFormat::Png, 1), 400),
        ("fine", picture(800, 10, ImageFormat::Png, 1), 204),
        ("a second one", picture(800, 10, ImageFormat::Png, 1), 404),
    ] {
        let got = upload_small(&s, &owner.token, &mine.id, body).await;
        assert_eq!(got, status, "{what}");
    }
}

#[tokio::test]
async fn messages_with_pictures_need_no_text() {
    let folder = tempfile::tempdir().unwrap();
    let s = start(folder.path(), GB).await;
    let owner = s.owner().await;
    let general = s.general(&owner.token).await;
    assert_eq!(send(&s, &owner.token, general, " ", &[]).await.0, 400);

    let mine = uploaded(&s, &owner.token, png(1)).await;
    let many = vec![mine.id.as_str(); PICTURES_PER_MESSAGE + 1];
    let (status, reply) = send(&s, &owner.token, general, "", &many).await;
    assert_eq!((status, &reply["code"]), (400, &json!("too_many_pictures")));
    let twice = [mine.id.as_str(); 2];
    assert_eq!(send(&s, &owner.token, general, "", &twice).await.0, 409);

    let message = sent(&s, &owner.token, general, "old", &[&mine.id]).await;
    let path = format!("/api/messages/{}", message.id);
    let (status, reply) = s
        .patch(&path, Some(&owner.token), json!({ "content": "" }))
        .await;
    assert_eq!(status, 200, "{reply}");
    let edited: Message = serde_json::from_value(reply).unwrap();
    assert_eq!((edited.content.as_str(), edited.pictures.len()), ("", 1));
}

#[tokio::test]
async fn pictures_go_with_their_message_or_channel_and_survive_a_restart() {
    let data = tempfile::tempdir().unwrap();
    let folder = data.path().join("pictures");
    let open = || async {
        let db = Db::open(&data.path().join("nerve.db")).unwrap();
        let invite = nerve_server::owner_invite_if_needed(&db).await.unwrap();
        let pictures = Pictures::of(folder.clone(), GB, 8);
        let s = common::start_with(|_| AppState::new(db).with_pictures(pictures)).await;
        (s, invite)
    };
    let (s, invite) = open().await;
    let (_, owner) = s.register(&invite.unwrap(), "owner").await;
    let token = owner["token"].as_str().unwrap();
    let general = s.general(token).await;
    let (_, other) = s
        .post(
            "/api/channels",
            Some(token),
            json!({ "name": "other", "kind": "text" }),
        )
        .await;
    let other = other["id"].as_i64().unwrap();

    let mut messages = Vec::new();
    for channel in [general, general, other] {
        let picture = uploaded(&s, token, png(channel as u8)).await;
        let small = upload_small(&s, token, &picture.id, png(9)).await;
        assert_eq!(small, 204);
        messages.push(sent(&s, token, channel, "", &[&picture.id]).await);
    }
    assert_eq!(files(&folder), 6);

    drop(s);
    let (s, _) = open().await;
    for message in &messages {
        let path = format!("/api/pictures/{}", message.pictures[0].id);
        let (status, content) = s.download(&path, token).await;
        assert_eq!(status, 200);
        assert_eq!(content, png(message.channel_id as u8));
    }

    let first = format!("/api/messages/{}", messages[0].id);
    assert_eq!(s.delete(&first, Some(token)).await.0, 204);
    assert_eq!(files(&folder), 4);
    let path = format!("/api/pictures/{}", messages[0].pictures[0].id);
    assert_eq!(s.download(&path, token).await.0, 404);
    let channel = format!("/api/channels/{other}");
    assert_eq!(s.delete(&channel, Some(token)).await.0, 204);
    assert_eq!(files(&folder), 2);

    // The folder wasn't in the backup: that's no reason to fail.
    std::fs::remove_dir_all(&folder).unwrap();
    let path = format!("/api/pictures/{}", messages[1].pictures[0].id);
    assert_eq!(s.download(&path, token).await.0, 404);
    uploaded(&s, token, png(1)).await;
}

#[tokio::test]
async fn there_is_an_end_to_the_room() {
    let folder = tempfile::tempdir().unwrap();
    let size = png(1).len() as u64;
    let s = start(folder.path(), 3 * size).await;
    let owner = s.owner().await;
    let general = s.general(&owner.token).await;
    let first = uploaded(&s, &owner.token, png(1)).await;
    let message = sent(&s, &owner.token, general, "", &[&first.id]).await;
    uploaded(&s, &owner.token, png(1)).await;
    let last = uploaded(&s, &owner.token, png(1)).await;
    let (status, reply) = upload(&s, Some(&owner.token), "a", png(1)).await;
    assert_eq!((status, &reply["code"]), (507, &json!("storage_full")));
    // Copies count, too.
    let small = upload_small(&s, &owner.token, &last.id, png(1)).await;
    assert_eq!(small, 507);
    // Without a message, there's room again.
    let path = format!("/api/messages/{}", message.id);
    s.delete(&path, Some(&owner.token)).await;
    uploaded(&s, &owner.token, png(1)).await;
}

#[tokio::test]
async fn what_nobody_sends_goes_after_a_while() {
    let folder = tempfile::tempdir().unwrap();
    let s = start(folder.path(), GB).await;
    let owner = s.owner().await;
    let lera = s.member(&owner.token, "lera").await;
    let general = s.general(&owner.token).await;
    for n in 0..2 * PICTURES_PER_MESSAGE {
        uploaded(&s, &lera.token, png(n as u8)).await;
    }
    let (status, reply) = upload(&s, Some(&lera.token), "a", png(1)).await;
    assert_eq!((status, &reply["code"]), (429, &json!("too_many_pictures")));
    // That's only about this person.
    let kept = uploaded(&s, &owner.token, png(1)).await;
    sent(&s, &owner.token, general, "", &[&kept.id]).await;

    pictures::tidy(&s.state).await.unwrap();
    assert_eq!(files(folder.path()), 2 * PICTURES_PER_MESSAGE + 1);
    let long_ago = store::now_ms() - 2 * 3600 * 1000;
    s.db.call(move |c| c.execute("UPDATE pictures SET created_at = ?1", [long_ago]))
        .await
        .unwrap();
    pictures::tidy(&s.state).await.unwrap();
    assert_eq!(files(folder.path()), 1);
    uploaded(&s, &lera.token, png(1)).await;
}

/// Calls and streams come first.
#[tokio::test]
async fn pictures_go_out_slowly_only_while_somebody_shares() {
    let folder = tempfile::tempdir().unwrap();
    let s = start(folder.path(), GB).await;
    let owner = s.owner().await;
    let general = s.general(&owner.token).await;
    // 1 MB: a second at the 8 Mbit/s of `start`.
    let mut large = png(1);
    large.resize(1_000_000, 0);
    let mine = uploaded(&s, &owner.token, large).await;
    sent(&s, &owner.token, general, "", &[&mine.id]).await;
    let path = format!("/api/pictures/{}", mine.id);
    let takes = || async {
        let start = Instant::now();
        assert_eq!(s.download(&path, &owner.token).await.0, 200);
        start.elapsed()
    };
    let alone = takes().await;

    let (mut gateway, ready) = s.gateway(&owner.token).await;
    let ServerEvent::Ready { channels, .. } = ready else {
        panic!("{ready:?}");
    };
    let voice = channels.iter().find(|c| c.id != general).unwrap().id;
    gateway
        .send(&ClientEvent::VoiceJoin {
            channel_id: voice,
            muted: true,
            deafened: false,
        })
        .await;
    let stream = Some(StreamInfo {
        title: "Screen 1".into(),
        sound: false,
    });
    gateway.send(&ClientEvent::VoiceStream { stream }).await;
    gateway
        .expect(|e| matches!(e, ServerEvent::VoiceState { state } if state.stream.is_some()))
        .await;
    let meanwhile = takes().await;
    println!("1 MB: {alone:?} alone, {meanwhile:?} while somebody shares");
    assert!(alone < Duration::from_millis(500), "{alone:?}");
    assert!(meanwhile > Duration::from_millis(900), "{meanwhile:?}");
}

#[tokio::test]
async fn a_server_without_a_folder_says_so() {
    let s = common::start().await;
    let owner = s.owner().await;
    assert_eq!(upload(&s, Some(&owner.token), "a", png(1)).await.0, 404);
}
