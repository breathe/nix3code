//! Ephemeral connector for an external agent. Unlike a device client this
//! has no saved credentials, shell subscription or owner operations.
use crate::{DeviceKey, Error, Result, conn};
use nc_trust::{FileKey, Signer};
use serde_json::{Value, json};
use std::sync::Arc;

pub struct External {
    server: String,
    thread: String,
    key: Arc<Key>,
    connection: Option<conn::Handle>,
}
struct Key(FileKey);
impl DeviceKey for Key {
    fn public_key(&self) -> Vec<u8> {
        self.0.public_key()
    }
    fn sign(&self, message: &[u8]) -> Vec<u8> {
        self.0.sign(message)
    }
}
impl External {
    pub fn new(server: String, thread: String) -> Self {
        Self {
            server,
            thread,
            key: Arc::new(Key(FileKey::generate())),
            connection: None,
        }
    }
    pub fn public_key(&self) -> String {
        hex::encode(self.key.public_key())
    }
    pub async fn connect(&mut self) -> Result<bool> {
        let h = conn::connect(&self.server, self.key.clone(), None, None).await?;
        let token: Option<String> = crate::decode(
            h.call("external.claim", json!({"thread_id":self.thread}))
                .await?,
        )?;
        let Some(token) = token else { return Ok(false) };
        self.connection =
            Some(conn::connect(&self.server, self.key.clone(), Some(token), None).await?);
        Ok(true)
    }
    fn handle(&self) -> Result<&conn::Handle> {
        self.connection.as_ref().ok_or(Error::NotEnrolled)
    }
    pub async fn read(&self, after: u32) -> Result<Value> {
        self.handle()?
            .call(
                "external.read",
                json!({"thread_id":self.thread,"after":after}),
            )
            .await
    }
    pub async fn send(&self, request_id: &str, text: &str) -> Result<Value> {
        self.handle()?
            .call(
                "external.send",
                json!({"thread_id":self.thread,"text":text,"request_id":request_id}),
            )
            .await
    }
}
