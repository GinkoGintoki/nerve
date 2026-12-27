//! Pictures people chose for themselves.

mod common;

use std::io::Cursor;

use image::{DynamicImage, ImageFormat, Rgb, RgbImage};
use nerve_proto::{AVATAR_MAX_BYTES, AVATAR_SIZE, ServerEvent, User};
use nerve_server::{characters, store};
use serde_json::Value;

const MINE: &str = "/api/users/me/avatar";

fn picture(size: u32, format: ImageFormat, shade: u8) -> Vec<u8> {
    let image = RgbImage::from_fn(size, size, |x, y| Rgb([x as u8, y as u8, shade]));
    let mut bytes = Cursor::new(Vec::new());
    DynamicImage::from(image)
        .write_to(&mut bytes, format)
        .unwrap();
    bytes.into_inner()
}

async fn put(s: &common::Server, token: Option<&str>, body: Vec<u8>) -> (u16, Value) {
    let mut request = reqwest::Client::new()
        .put(format!("{}{MINE}", s.base))
        .body(body);
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    let reply = request.send().await.unwrap();
    let status = reply.status().as_u16();
    (status, reply.json().await.unwrap_or(Value::Null))
}

fn user(reply: (u16, Value)) -> User {
    assert_eq!(reply.0, 200, "{}", reply.1);
    serde_json::from_value(reply.1).unwrap()
}

#[tokio::test]
async fn everyone_sees_a_new_picture_and_its_end() {
    let s = common::start().await;
    let owner = s.owner().await;
    let lera = s.member(&owner.token, "lera").await;
    assert_eq!(lera.user.avatar, None);
    let (mut watching, _) = s.gateway(&owner.token).await;

    let mut names = Vec::new();
    for (format, kind) in [
        (ImageFormat::Jpeg, "image/jpeg"),
        (ImageFormat::Png, "image/png"),
    ] {
        let sent = picture(AVATAR_SIZE, format, 9);
        let changed = user(put(&s, Some(&lera.token), sent.clone()).await);
        let name = changed.avatar.clone().expect("has a picture now");
        let news = watching
            .expect(|e| matches!(e, ServerEvent::UserUpdated { .. }))
            .await;
        assert_eq!(news, ServerEvent::UserUpdated { user: changed });

        // Everyone who is signed in gets it, and nobody else.
        let path = format!("/api/users/{}/avatar/{name}", lera.user.id);
        assert_eq!(s.download(&path, &owner.token).await, (200, sent));
        assert_eq!(s.get(&path, None).await.0, 401);
        let reply = reqwest::Client::new()
            .get(format!("{}{path}", s.base))
            .bearer_auth(&owner.token)
            .send()
            .await
            .unwrap();
        assert_eq!(reply.headers()["content-type"], kind);
        names.push(name);
    }
    assert_ne!(names[0], names[1], "another picture needs another name");
    let old = format!("/api/users/{}/avatar/{}", lera.user.id, names[0]);
    assert_eq!(s.download(&old, &owner.token).await.0, 404);

    // Whoever comes later knows about it.
    let (_, users) = s.get("/api/users", Some(&owner.token)).await;
    let users: Vec<User> = serde_json::from_value(users).unwrap();
    let avatars: Vec<_> = users.into_iter().map(|u| u.avatar).collect();
    assert_eq!(avatars, [None, Some(names[1].clone())]);

    let after = user(s.delete(MINE, Some(&lera.token)).await);
    assert_eq!(after.avatar, None);
    let gone = format!("/api/users/{}/avatar/{}", lera.user.id, names[1]);
    assert_eq!(s.download(&gone, &owner.token).await.0, 404);
}

#[tokio::test]
async fn only_whole_pictures_of_the_right_size_are_taken() {
    let s = common::start().await;
    let owner = s.owner().await;
    let fine = picture(AVATAR_SIZE, ImageFormat::Png, 1);
    let mut broken = fine.clone();
    broken.truncate(fine.len() / 2);
    // Says it's 60000 pixels wide.
    let mut bomb = fine.clone();
    bomb[16..20].copy_from_slice(&60_000u32.to_be_bytes());
    let mut huge = fine.clone();
    huge.resize(AVATAR_MAX_BYTES + 1, 0);
    for (what, body, status) in [
        ("empty", vec![], 400),
        ("text", b"<svg onload=alert(1)>".to_vec(), 400),
        ("small", picture(64, ImageFormat::Png, 1), 400),
        ("large", picture(AVATAR_SIZE * 2, ImageFormat::Jpeg, 1), 400),
        ("gif", picture(AVATAR_SIZE, ImageFormat::Gif, 1), 400),
        ("broken", broken, 400),
        ("bomb", bomb, 400),
        ("huge", huge, 413),
    ] {
        let (got, body) = put(&s, Some(&owner.token), body).await;
        assert_eq!(got, status, "{what}: {body}");
        assert!(body["message"].is_string(), "{what}: {body}");
    }
    assert_eq!(put(&s, None, fine).await.0, 401);
    let (_, me) = s.get("/api/users/me", Some(&owner.token)).await;
    assert_eq!(me["avatar"], Value::Null);
}

/// A folder with a set of characters for the server.
fn folder(files: &[(&str, Vec<u8>)]) -> tempfile::TempDir {
    let folder = tempfile::tempdir().unwrap();
    for (name, content) in files {
        std::fs::write(folder.path().join(name), content).unwrap();
    }
    folder
}

async fn use_characters(s: &common::Server, folder: &tempfile::TempDir) -> Vec<String> {
    let set = characters::of(folder.path());
    let names = set.iter().map(|c| c.name.clone()).collect();
    s.db.call(move |c| store::set_characters(c, &set))
        .await
        .unwrap();
    names
}

#[tokio::test]
async fn people_without_a_picture_get_the_servers_characters_in_turn() {
    let s = common::start().await;
    // Any size and kind, in the order of the names; the rest is left out.
    let set = folder(&[
        ("02.jpg", picture(700, ImageFormat::Jpeg, 80)),
        ("01.png", picture(64, ImageFormat::Png, 200)),
        ("03.webp", picture(300, ImageFormat::WebP, 5)),
        ("04.png", b"shopping list".to_vec()),
        ("notes.txt", b"who is who".to_vec()),
    ]);
    std::fs::create_dir(set.path().join("00")).unwrap();
    let names = use_characters(&s, &set).await;
    assert_eq!(names.len(), 3);

    // Signing up already tells, and so does every other answer.
    let owner = s.owner().await;
    let mut people = vec![owner.user.clone()];
    for name in ["lera", "max", "stella"] {
        people.push(s.member(&owner.token, name).await.user);
    }
    let given: Vec<_> = people.iter().map(|u| u.avatar.clone().unwrap()).collect();
    assert_eq!(given[..3], names);
    assert_eq!(given[3], names[0], "after the last one comes the first");
    assert!(people.iter().all(|u| u.avatar_given));
    let (_, users) = s.get("/api/users", Some(&owner.token)).await;
    assert_eq!(serde_json::from_value::<Vec<User>>(users).unwrap(), people);
    let (_, me) = s.get("/api/users/me", Some(&owner.token)).await;
    assert_eq!(serde_json::from_value::<User>(me).unwrap(), people[0]);

    // They're as good as pictures that people choose themselves.
    for (person, name) in people.iter().zip(&given) {
        let path = format!("/api/users/{}/avatar/{name}", person.id);
        let (status, picture) = s.download(&path, &owner.token).await;
        assert_eq!(status, 200);
        assert!(picture.len() <= AVATAR_MAX_BYTES);
        let picture = image::load_from_memory(&picture).unwrap();
        assert_eq!(
            (picture.width(), picture.height()),
            (AVATAR_SIZE, AVATAR_SIZE)
        );
        assert_eq!(s.get(&path, None).await.0, 401);
    }

    // An own picture comes first; without it, the character is back.
    let mine = picture(AVATAR_SIZE, ImageFormat::Png, 9);
    let changed = user(put(&s, Some(&owner.token), mine.clone()).await);
    assert!(!changed.avatar_given);
    let own = changed.avatar.unwrap();
    assert!(!names.contains(&own));
    let path = format!("/api/users/{}/avatar/{own}", owner.user.id);
    assert_eq!(s.download(&path, &owner.token).await, (200, mine));
    let after = user(s.delete(MINE, Some(&owner.token)).await);
    assert_eq!(after, people[0]);

    // Another set replaces this one, and an empty folder ends it.
    let other = folder(&[("a.png", picture(256, ImageFormat::Png, 77))]);
    let names = use_characters(&s, &other).await;
    let (_, me) = s.get("/api/users/me", Some(&owner.token)).await;
    assert_eq!(me["avatar"], names[0]);
    use_characters(&s, &folder(&[])).await;
    let (_, me) = s.get("/api/users/me", Some(&owner.token)).await;
    assert_eq!(
        (&me["avatar"], &me["avatar_given"]),
        (&Value::Null, &Value::Null)
    );
}
