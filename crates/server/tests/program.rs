//! The program itself, started the way the owner starts it. The other tests
//! put a server together on their own, so they can't tell when `main` forgets
//! to turn encryption on, or to read the owner's characters.

use std::io::{BufRead, BufReader};
use std::net::{SocketAddr, TcpListener, UdpSocket};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use nerve_tls::Identity;
use nerve_tls::rustls::pki_types::ServerName;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

const PATIENCE: Duration = Duration::from_secs(30);

/// Stopped even when the test fails.
struct Program(Child);

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Free for both the connections and the voice packets: the server wants the
/// same number for both.
fn free_address() -> SocketAddr {
    (0..100)
        .filter_map(|_| {
            let udp = UdpSocket::bind("127.0.0.1:0").ok()?;
            let address = udp.local_addr().ok()?;
            TcpListener::bind(address).ok().map(|_| address)
        })
        .next()
        .expect("no free port")
}

#[tokio::test]
async fn it_encrypts_and_the_invite_it_prints_says_who_it_is() {
    let data = tempfile::tempdir().unwrap();
    let characters = data.path().join("characters");
    std::fs::create_dir(&characters).unwrap();
    let picture = image::RgbImage::from_pixel(300, 400, image::Rgb([90, 20, 160]));
    picture.save(characters.join("01.png")).unwrap();
    let address = free_address();
    let mut program = Command::new(env!("CARGO_BIN_EXE_nerve-server"))
        .args(["--listen", &address.to_string(), "--data-dir"])
        .arg(data.path())
        .env("NO_COLOR", "1")
        .env_remove("NERVE_LOG")
        .stdout(Stdio::piped())
        .spawn()
        .map(Program)
        .unwrap();

    // Read to the end on a thread of its own: the wait for a line can then
    // give up, and the program never writes to a closed pipe.
    let log = BufReader::new(program.0.stdout.take().unwrap());
    let (lines, log_lines) = mpsc::channel();
    std::thread::spawn(move || {
        for line in log.lines().map_while(Result::ok) {
            let _ = lines.send(line);
        }
    });
    let after = |start: &str| loop {
        let line = log_lines.recv_timeout(PATIENCE).expect("it isn't logged");
        if let Some((_, rest)) = line.split_once(start) {
            break rest.split(' ').next().unwrap().to_owned();
        }
    };
    assert_eq!(after("its own characters pictures="), "1");
    let invite = after("with invite code ");
    let (_, identity) = nerve_tls::read_invite(&invite).unwrap();
    let identity: Identity = identity.expect("the invite doesn't say whose it is");

    // Connects only to the server the invite names.
    let answer = tokio::time::timeout(PATIENCE, async {
        let stream = TcpStream::connect(address).await.unwrap();
        let mut stream = TlsConnector::from(nerve_tls::client_config(Some(identity)))
            .connect(ServerName::from(address.ip()), stream)
            .await
            .expect("it doesn't encrypt");
        stream
            .write_all(b"GET /api/health HTTP/1.1\r\nHost: nerve\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
        answer
    })
    .await
    .unwrap();
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
}
