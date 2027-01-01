//! The devices that get alerts, and the entries they were sent (specs/alerts.md).

use rusqlite::{OptionalExtension, params};
use time::OffsetDateTime;

use crate::{Result, Store, parse_ts, ts};

/// A phone or a computer signed up for alerts, as its browser gave it.
#[derive(Debug, Clone)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
    pub added_at: OffsetDateTime,
    /// When an alert last reached it.
    pub last_at: Option<OffsetDateTime>,
    /// Until when its page is in front, in seconds since the Unix epoch; 0 for not at all.
    pub front_until: i64,
}

const COLUMNS: &str = "id, name, endpoint, p256dh, auth, added_at, last_at, front_until";

fn device(r: &rusqlite::Row<'_>) -> rusqlite::Result<Device> {
    let last: Option<String> = r.get(6)?;
    Ok(Device {
        id: r.get(0)?,
        name: r.get(1)?,
        endpoint: r.get(2)?,
        p256dh: r.get(3)?,
        auth: r.get(4)?,
        added_at: parse_ts(&r.get::<_, String>(5)?)?,
        last_at: last.as_deref().map(parse_ts).transpose()?,
        front_until: r.get(7)?,
    })
}

impl Store {
    /// Sign a device up. The same address again is the same device: its name and keys are
    /// renewed. The second is true when it is the first device, whose sign up does not bring
    /// the entries that are there already (see [`Store::alert_take_baseline`]).
    pub fn alert_add(&self, name: &str, endpoint: &str, p256dh: &str, auth: &str, now: OffsetDateTime) -> Result<(String, bool)> {
        let first = self.alert_devices()?.is_empty();
        let known: Option<String> = self
            .conn
            .query_row("SELECT id FROM alert_devices WHERE endpoint = ?1", params![endpoint], |r| r.get(0))
            .optional()?;
        if let Some(id) = known {
            self.conn.execute(
                "UPDATE alert_devices SET name = ?2, p256dh = ?3, auth = ?4 WHERE id = ?1",
                params![id, name, p256dh, auth],
            )?;
            return Ok((id, false));
        }
        let id = uuid::Uuid::now_v7().to_string();
        self.conn.execute(
            "INSERT INTO alert_devices (id, name, endpoint, p256dh, auth, added_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, name, endpoint, p256dh, auth, ts(now)?],
        )?;
        if first {
            self.conn.execute("INSERT OR IGNORE INTO alert_flags (name) VALUES ('baseline')", [])?;
        }
        Ok((id, first))
    }

    /// The devices, oldest first.
    pub fn alert_devices(&self) -> Result<Vec<Device>> {
        let mut st = self.conn.prepare(&format!("SELECT {COLUMNS} FROM alert_devices ORDER BY added_at, id"))?;
        let rows = st.query_map([], device)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn alert_device(&self, id: &str) -> Result<Option<Device>> {
        Ok(self
            .conn
            .query_row(&format!("SELECT {COLUMNS} FROM alert_devices WHERE id = ?1"), params![id], device)
            .optional()?)
    }

    /// Forget a device; false when it was not there.
    pub fn alert_remove(&self, id: &str) -> Result<bool> {
        Ok(self.conn.execute("DELETE FROM alert_devices WHERE id = ?1", params![id])? == 1)
    }

    /// An alert reached the device.
    pub fn alert_reached(&self, id: &str, now: OffsetDateTime) -> Result<()> {
        self.conn.execute("UPDATE alert_devices SET last_at = ?2 WHERE id = ?1", params![id, ts(now)?])?;
        Ok(())
    }

    /// The page of a device is in front until `until` (seconds since the epoch), or not, at 0.
    pub fn alert_front(&self, id: &str, until: i64) -> Result<bool> {
        Ok(self.conn.execute("UPDATE alert_devices SET front_until = ?2 WHERE id = ?1", params![id, until])? == 1)
    }

    /// Note that the entry `key` is alerted; false when it was, so that it is sent once, also
    /// over a restart and when two servers see it.
    pub fn alert_claim(&self, key: &str, now: OffsetDateTime) -> Result<bool> {
        Ok(self.conn.execute("INSERT OR IGNORE INTO alert_sent (key, at) VALUES (?1, ?2)", params![key, ts(now)?])? == 1)
    }

    /// Forget the entries that are gone, so that one of the same key later is new. Those of a
    /// computer in `away` stay: it is only out of reach, and its entries are not gone.
    pub fn alert_forget_gone(&self, present: &[String], away: &[String]) -> Result<usize> {
        let mut st = self.conn.prepare("SELECT key FROM alert_sent")?;
        let keys: Vec<String> = st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        let mut gone = 0;
        for key in keys {
            let kept = present.contains(&key) || away.iter().any(|label| key.contains(&format!("@{label}")));
            if !kept {
                gone += self.conn.execute("DELETE FROM alert_sent WHERE key = ?1", params![key])?;
            }
        }
        Ok(gone)
    }

    /// True once after the first device signed up: what is on the board then is not new to it.
    pub fn alert_take_baseline(&self) -> Result<bool> {
        Ok(self.conn.execute("DELETE FROM alert_flags WHERE name = 'baseline'", [])? == 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(1_800_000_000).expect("time")
    }

    #[test]
    fn a_device_signs_up_once_per_address_and_the_first_sets_the_baseline() {
        let dir = tempfile::tempdir().expect("dir");
        let s = Store::open(&dir.path().join("a.db")).expect("store");
        let (a, first) = s.alert_add("Phone", "https://push.example/1", "k", "a", now()).expect("add");
        assert!(first);
        assert!(s.alert_take_baseline().expect("take"));
        assert!(!s.alert_take_baseline().expect("take again"));
        let (again, first) = s.alert_add("Phone 2", "https://push.example/1", "k2", "a2", now()).expect("add");
        assert_eq!((again, first), (a.clone(), false));
        let (b, first) = s.alert_add("Laptop", "https://push.example/2", "k", "a", now()).expect("add");
        assert!(!first && b != a);
        let devices = s.alert_devices().expect("list");
        assert_eq!(devices.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), ["Phone 2", "Laptop"]);
        assert!(s.alert_remove(&a).expect("remove") && !s.alert_remove(&a).expect("again"));
    }

    #[test]
    fn an_entry_is_claimed_once_until_it_is_gone() {
        let dir = tempfile::tempdir().expect("dir");
        let s = Store::open(&dir.path().join("a.db")).expect("store");
        assert!(s.alert_claim("approval|ask:1", now()).expect("claim"));
        assert!(!s.alert_claim("approval|ask:1", now()).expect("claim again"));
        assert!(s.alert_claim("approval|ask:2@mac", now()).expect("claim"));
        // Still there, and one of a computer that is out of reach.
        assert_eq!(s.alert_forget_gone(&["approval|ask:1".into()], &["mac".into()]).expect("forget"), 0);
        assert_eq!(s.alert_forget_gone(&[], &[]).expect("forget"), 2);
        assert!(s.alert_claim("approval|ask:1", now()).expect("new again"));
    }
}
