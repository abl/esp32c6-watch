//! A spoken message on its way to the watches nearby (the Message app).
//!
//! **Why this takes seconds.** There is one radio. Turning speech into text needs WiFi, on the
//! access point's channel, while idle watches listen on the mesh's own channel. So the message
//! goes out once at once, for watches on the same access point, then the caller lets go of
//! WiFi, and once the radio is back on the mesh's channel it goes out [`COPIES`] more times:
//! nobody confirms a broadcast. Receivers drop the copies (`say_proto::Repeats`).
//!
//! It then waits until every watch in range has had time to say HELLO, to be able to tell
//! the user who is there. That is no proof that they got it.

use alloc::string::String;

use embassy_time::{Duration, Instant};
use esp_radio::esp_now::EspNow;

use super::smol_mesh::SmolMesh;

const COPIES: u8 = 3;
const BETWEEN: Duration = Duration::from_millis(700);
/// On the mesh's channel. A HELLO comes every 2 s.
const LISTEN: Duration = Duration::from_millis(2_600);
/// To get there. Something else may be holding WiFi.
const LEAVE_WIFI: Duration = Duration::from_secs(6);

#[derive(Clone, Copy, PartialEq)]
pub enum Sent {
    /// On the mesh's channel; its roster now shows who is near.
    OnMesh,
    /// WiFi stayed up, so only on the access point's channel.
    OnWifiOnly,
}

pub struct Message {
    text: String,
    queued: Instant,
    on_mesh_since: Option<Instant>,
    copies: u8,
    next: Instant,
}

impl Message {
    pub fn new(text: &str) -> Self {
        let now = Instant::now();
        Message { text: text.into(), queued: now, on_mesh_since: None, copies: 0, next: now }
    }

    /// Call every 100 ms or so, until it returns how it ended. `on_mesh`: the radio is on
    /// the mesh's channel.
    pub async fn tick(&mut self, mesh: &mut SmolMesh, esp_now: &mut EspNow, on_mesh: bool) -> Option<Sent> {
        let now = Instant::now();
        if on_mesh && self.on_mesh_since.is_none() {
            self.on_mesh_since = Some(now);
            self.copies = 0;
            self.next = now;
        }
        // Before that: a single copy.
        let copies = if self.on_mesh_since.is_some() { COPIES } else { 1 };
        if self.copies < copies && now >= self.next {
            for part in say_proto::parts(&self.text) {
                mesh.send_say(esp_now, &part).await;
            }
            self.copies += 1;
            self.next = now + BETWEEN;
        }
        match self.on_mesh_since {
            Some(since) if now >= since + LISTEN && self.copies >= COPIES => Some(Sent::OnMesh),
            None if now >= self.queued + LEAVE_WIFI => Some(Sent::OnWifiOnly),
            _ => None,
        }
    }
}
