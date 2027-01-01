//! Alerts to the phones and computers of the person (specs/alerts.md): the devices, this
//! server's key, and the delivery. What is new in "needs you" is decided by the page server,
//! which has the board of all computers; it tells this with `notify`.

use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;

use super::control::HUMAN;
use super::owner::human_only;
use super::{Daemon, RpcResult, store_err};
use crate::push::{self, Sent, Vapid};
use crate::rpc::RpcError;

/// How long the page of a device counts as in front after it said so. It says so again before
/// this ends, while it is in front: no event says that a tab was killed.
const FRONT_LEASE_S: i64 = 90;

/// The longest name of a device.
const NAME_MAX: usize = 60;

/// How many devices may be signed up: each new entry goes to each of them.
const DEVICES_MAX: usize = 20;

/// More new entries than this at once are one alert that says how many: a phone is not flooded.
const MANY: usize = 5;

/// Deliveries that run at once, for all devices: a push service that does not answer holds these
/// and no more.
static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(16);

/// Set only by tests, in seconds: [`FRONT_LEASE_S`].
fn front_lease_s() -> i64 {
    std::env::var("FLEETOS_TEST_FRONT_LEASE_S").ok().and_then(|v| v.parse().ok()).unwrap_or(FRONT_LEASE_S)
}

#[derive(Deserialize)]
pub(super) struct AlertParams {
    #[serde(rename = "as")]
    caller: String,
    #[serde(flatten)]
    op: AlertOp,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum AlertOp {
    Key,
    Add { name: String, endpoint: String, p256dh: String, auth: String },
    List,
    Remove { id: String },
    Try { id: String },
    Front { id: String, front: bool },
    /// What the page server found in "needs you": `entries` are those to alert if they are new,
    /// `present` the keys of all that are there, and `away` the computers it could not read.
    Notify {
        entries: Vec<Entry>,
        #[serde(default)]
        present: Vec<String>,
        #[serde(default)]
        away: Vec<String>,
    },
}

#[derive(Deserialize)]
struct Entry {
    /// What the entry is, the same each time it is seen.
    key: String,
    title: String,
    body: String,
    /// The work it is for, where the page opens.
    #[serde(default)]
    at: String,
}

impl Entry {
    /// What the device is given, as the service worker reads it.
    fn content(&self) -> Vec<u8> {
        json!({ "title": self.title, "body": self.body, "at": self.at, "tag": self.key }).to_string().into_bytes()
    }
}

fn bad(why: impl Into<String>) -> RpcError {
    RpcError::app("bad_device", why)
}

impl Daemon {
    fn vapid(&self) -> Result<Vapid, RpcError> {
        Vapid::load_or_make(&push::key_path(&self.home)).map_err(|e| RpcError::internal(format!("the alert key: {e}")))
    }

    pub(super) async fn alerts(self: &Arc<Self>, p: AlertParams) -> RpcResult {
        human_only(&p.caller)?;
        let now = OffsetDateTime::now_utc();
        match p.op {
            AlertOp::Key => Ok(json!({ "key": self.vapid()?.public() })),
            AlertOp::Add { name, endpoint, p256dh, auth } => {
                let name = name.trim();
                if name.is_empty() || name.chars().count() > NAME_MAX {
                    return Err(bad(format!("A device name is 1 to {NAME_MAX} letters.")));
                }
                if self.store().alert_devices().map_err(store_err)?.len() >= DEVICES_MAX {
                    return Err(bad(format!("At most {DEVICES_MAX} devices get alerts. Remove one first.")));
                }
                push::check(&endpoint).await.map_err(bad)?;
                push::check_keys(&p256dh, &auth).map_err(bad)?;
                let (id, _) = self.store().alert_add(name, &endpoint, &p256dh, &auth, now).map_err(store_err)?;
                // Wakes the page server that sends, which then sees what is there for the first device.
                self.event(None, HUMAN, "alerts_changed", json!({}));
                Ok(json!({ "id": id }))
            }
            AlertOp::List => {
                let devices = self.store().alert_devices().map_err(store_err)?;
                let at = |t: OffsetDateTime| t.unix_timestamp() * 1000;
                Ok(Value::Array(
                    devices
                        .iter()
                        .map(|d| json!({ "id": d.id, "name": d.name, "added_at": at(d.added_at), "last_at": d.last_at.map(at) }))
                        .collect(),
                ))
            }
            AlertOp::Remove { id } => {
                let removed = self.store().alert_remove(&id).map_err(store_err)?;
                Ok(json!({ "removed": removed }))
            }
            AlertOp::Front { id, front } => {
                let until = if front { now.unix_timestamp() + front_lease_s() } else { 0 };
                let known = self.store().alert_front(&id, until).map_err(store_err)?;
                Ok(json!({ "known": known }))
            }
            AlertOp::Try { id } => {
                let device = self.store().alert_device(&id).map_err(store_err)?;
                let Some(device) = device else {
                    return Err(RpcError::app("gone", "That device is not signed up any more."));
                };
                let text = json!({ "title": "FleetOS", "body": format!("This is a try. Alerts reach {}.", device.name), "at": "", "tag": "try" });
                let body = push::seal(text.to_string().as_bytes(), &device.p256dh, &device.auth).map_err(bad)?;
                match push::deliver(&self.vapid()?, &device.endpoint, body, false).await {
                    Sent::Done => {
                        self.store().alert_reached(&id, now).map_err(store_err)?;
                        Ok(json!({ "sent": true }))
                    }
                    Sent::Gone => {
                        self.store().alert_remove(&id).map_err(store_err)?;
                        Err(RpcError::app("gone", "The browser says this device is gone, so it is forgotten. Sign it up again."))
                    }
                    Sent::Failed(why) => Err(RpcError::app("not_sent", format!("The try did not arrive: {why}"))),
                }
            }
            AlertOp::Notify { entries, present, away } => self.alert_new(entries, &present, &away, now),
        }
    }

    /// Alert each entry that was not alerted before, to each device whose page is not in front.
    fn alert_new(self: &Arc<Self>, entries: Vec<Entry>, present: &[String], away: &[String], now: OffsetDateTime) -> RpcResult {
        let store = self.store();
        store.alert_forget_gone(present, away).map_err(store_err)?;
        // The entries that were there when the first device signed up are not new to it.
        let baseline = store.alert_take_baseline().map_err(store_err)?;
        let mut fresh = Vec::new();
        for e in entries {
            if store.alert_claim(&e.key, now).map_err(store_err)? && !baseline {
                fresh.push(e);
            }
        }
        let devices: Vec<_> = store
            .alert_devices()
            .map_err(store_err)?
            .into_iter()
            .filter(|d| d.front_until <= now.unix_timestamp())
            .collect();
        drop(store);
        if fresh.is_empty() || devices.is_empty() {
            return Ok(json!({ "alerted": fresh.len(), "devices": 0 }));
        }
        let vapid = self.vapid()?;
        let reached = devices.len();
        let alerted = fresh.len();
        // What each device is given, in order.
        let contents: Arc<Vec<Vec<u8>>> = Arc::new(if fresh.len() > MANY {
            vec![json!({ "title": "FleetOS", "body": format!("{} things need you", fresh.len()), "at": "", "tag": "many" }).to_string().into_bytes()]
        } else {
            fresh.iter().map(Entry::content).collect()
        });
        for d in devices {
            let (daemon, vapid, contents) = (self.clone(), vapid.clone(), contents.clone());
            // One task per device: its alerts stay in order, and a slow one holds no other.
            tokio::spawn(async move {
                for content in contents.iter() {
                    let sent = match push::seal(content, &d.p256dh, &d.auth) {
                        Ok(body) => {
                            let _slot = SLOTS.acquire().await;
                            push::deliver(&vapid, &d.endpoint, body, true).await
                        }
                        Err(why) => Sent::Failed(why),
                    };
                    match sent {
                        Sent::Done => {
                            let _ = daemon.store().alert_reached(&d.id, OffsetDateTime::now_utc());
                        }
                        Sent::Gone => {
                            let _ = daemon.store().alert_remove(&d.id);
                            return;
                        }
                        Sent::Failed(why) => eprintln!("fleetosd: alert to {}: {why}", d.name),
                    }
                }
            });
        }
        Ok(json!({ "alerted": alerted, "devices": reached }))
    }
}
