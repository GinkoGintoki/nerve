//! A message on its way to the server, with its pictures. No UI.

use std::sync::{Arc, Mutex, PoisonError};

use nerve_proto::{ChannelId, Message, PictureId};

use crate::client::{Api, ClientError, Progress, new_nonce};
use crate::pictures::Prepared;

pub struct Outgoing {
    pub channel: ChannelId,
    pub text: String,
    pub pictures: Vec<Arc<Prepared>>,
    pub nonce: String,
    pub progress: Arc<Progress>,
    /// What the server has already: another try doesn't start all over.
    uploaded: Mutex<Vec<PictureId>>,
}

/// It got there.
#[derive(Debug)]
pub enum Delivered {
    Now(Message),
    /// With an earlier try, whose answer never came.
    Before,
}

impl Outgoing {
    pub fn new(channel: ChannelId, text: String, pictures: Vec<Arc<Prepared>>) -> Self {
        Self {
            channel,
            text,
            pictures,
            nonce: new_nonce(),
            progress: Arc::default(),
            uploaded: Mutex::default(),
        }
    }

    fn uploaded(&self) -> Vec<PictureId> {
        let uploaded = self.uploaded.lock();
        uploaded.unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn set_uploaded(&self, ids: Vec<PictureId>) {
        let uploaded = self.uploaded.lock();
        *uploaded.unwrap_or_else(PoisonError::into_inner) = ids;
    }

    /// All of its pictures, in bytes.
    pub fn size(&self) -> u64 {
        self.pictures.iter().map(|p| p.size() as u64).sum()
    }

    /// Call it again if it fails.
    pub async fn deliver(&self, api: &Api) -> Result<Delivered, ClientError> {
        let had_some = !self.uploaded().is_empty();
        match self.try_to(api).await {
            Ok(message) => Ok(Delivered::Now(message)),
            Err(err) if err.code() == Some("already_sent") => Ok(Delivered::Before),
            // The server doesn't keep them for long.
            Err(err) if had_some && err.code() == Some("unknown_picture") => {
                self.set_uploaded(Vec::new());
                self.try_to(api).await.map(Delivered::Now)
            }
            Err(err) => Err(err),
        }
    }

    async fn try_to(&self, api: &Api) -> Result<Message, ClientError> {
        let mut ids = self.uploaded();
        for picture in &self.pictures[ids.len()..] {
            let content = picture.content.clone();
            let progress = &self.progress;
            let there = api.upload_picture(&picture.name, content, progress).await?;
            if let Some(small) = &picture.small {
                let small = small.clone();
                api.upload_small_picture(&there.id, small, progress).await?;
            }
            ids.push(there.id);
            self.set_uploaded(ids.clone());
        }
        api.send_with_pictures(self.channel, &self.text, ids, &self.nonce)
            .await
    }

    /// It won't be sent after all: no need to keep its pictures.
    pub async fn take_back(&self, api: &Api) {
        for id in self.uploaded() {
            if let Err(err) = api.forget_picture(&id).await {
                log::debug!("a picture stays for an hour: {err}");
            }
        }
    }
}
