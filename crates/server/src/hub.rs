//! Fan-out of live events to connected clients, plus who is online.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::extract::ws::Utf8Bytes;
use nerve_proto::{ServerEvent, UserId};
use tokio::sync::broadcast;

/// How many events a slow client may fall behind before it's told to resync.
const BACKLOG: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Audience {
    All,
    AllExcept(UserId),
}

impl Audience {
    pub fn includes(self, user: UserId) -> bool {
        match self {
            Audience::All => true,
            Audience::AllExcept(excluded) => user != excluded,
        }
    }
}

/// One event, serialized once and shared by every connection.
#[derive(Debug)]
pub struct Dispatch {
    pub audience: Audience,
    pub json: Utf8Bytes,
}

pub struct Hub {
    tx: broadcast::Sender<Arc<Dispatch>>,
    /// Open gateway connections per user (a user may have several devices).
    connections: Mutex<HashMap<UserId, usize>>,
}

impl Default for Hub {
    fn default() -> Self {
        Self {
            tx: broadcast::channel(BACKLOG).0,
            connections: Mutex::default(),
        }
    }
}

impl Hub {
    pub fn subscribe(&self) -> broadcast::Receiver<Arc<Dispatch>> {
        self.tx.subscribe()
    }

    pub fn publish(&self, event: &ServerEvent, audience: Audience) {
        let json = serde_json::to_string(event).expect("events always serialize");
        // An error only means nobody is connected right now.
        let _ = self.tx.send(Arc::new(Dispatch {
            audience,
            json: json.into(),
        }));
    }

    /// Register a connection; announces the user as online if it's their first.
    pub fn connect(&self, user: UserId) {
        let first = {
            let mut connections = self.connections.lock().unwrap_or_else(|e| e.into_inner());
            let count = connections.entry(user).or_default();
            *count += 1;
            *count == 1
        };
        if first {
            self.publish(
                &ServerEvent::Presence {
                    user_id: user,
                    online: true,
                },
                Audience::All,
            );
        }
    }

    /// Unregister a connection; announces the user as offline if it was their last.
    pub fn disconnect(&self, user: UserId) {
        let last = {
            let mut connections = self.connections.lock().unwrap_or_else(|e| e.into_inner());
            match connections.get_mut(&user) {
                Some(count) if *count > 1 => {
                    *count -= 1;
                    false
                }
                Some(_) => {
                    connections.remove(&user);
                    true
                }
                None => false,
            }
        };
        if last {
            self.publish(
                &ServerEvent::Presence {
                    user_id: user,
                    online: false,
                },
                Audience::All,
            );
        }
    }

    pub fn online(&self) -> Vec<UserId> {
        let connections = self.connections.lock().unwrap_or_else(|e| e.into_inner());
        let mut users: Vec<_> = connections.keys().copied().collect();
        users.sort_unstable();
        users
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presence_changes_only_on_first_and_last_connection() {
        let hub = Hub::default();
        let mut rx = hub.subscribe();

        hub.connect(1);
        hub.connect(1); // second device: no new event
        assert_eq!(hub.online(), vec![1]);
        hub.disconnect(1); // still one device left: no event
        hub.disconnect(1);
        assert!(hub.online().is_empty());

        let events: Vec<String> = std::iter::from_fn(|| rx.try_recv().ok())
            .map(|d| d.json.to_string())
            .collect();
        assert_eq!(
            events,
            [
                r#"{"t":"presence","d":{"user_id":1,"online":true}}"#,
                r#"{"t":"presence","d":{"user_id":1,"online":false}}"#,
            ]
        );
    }

    #[test]
    fn audience_filters() {
        assert!(Audience::All.includes(5));
        assert!(!Audience::AllExcept(5).includes(5));
        assert!(Audience::AllExcept(5).includes(6));
    }
}
