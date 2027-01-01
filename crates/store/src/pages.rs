//! The pages agents publish and their versions (specs/pages.md). A page is kept by its team
//! (the lead at the top of the maker's chain) and its name: the same pair is a new version.

use rusqlite::{OptionalExtension, Row, params};
use serde::Serialize;

use crate::{Result, Store};

/// The tables, made with the others when the store opens.
pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS pages (
    id         TEXT PRIMARY KEY,
    team       TEXT NOT NULL,
    name       TEXT NOT NULL,
    title      TEXT NOT NULL,
    by         TEXT NOT NULL,
    project    TEXT NOT NULL,
    host       TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    version    INTEGER NOT NULL,
    secret     TEXT UNIQUE,
    UNIQUE (team, name)
);
CREATE TABLE IF NOT EXISTS page_versions (
    page    TEXT NOT NULL,
    version INTEGER NOT NULL,
    title   TEXT NOT NULL,
    by      TEXT NOT NULL,
    at      INTEGER NOT NULL,
    html    TEXT NOT NULL,
    PRIMARY KEY (page, version)
);
";

/// How many versions of a page stay.
pub const KEPT_VERSIONS: i64 = 20;

/// A page without its HTML.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PageRow {
    pub id: String,
    pub title: String,
    pub name: String,
    pub by: String,
    pub project: String,
    /// The computer it was made on, empty for the one that keeps it.
    pub host: String,
    /// When the newest version came, in milliseconds.
    pub at: i64,
    pub version: i64,
    pub shared: bool,
}

/// One version, listed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VersionRow {
    pub version: i64,
    pub title: String,
    pub by: String,
    pub at: i64,
    pub bytes: i64,
}

/// What a publish gives a page.
pub struct NewVersion<'a> {
    pub id: &'a str,
    pub team: &'a str,
    pub name: &'a str,
    pub title: &'a str,
    pub by: &'a str,
    pub project: &'a str,
    pub host: &'a str,
    pub html: &'a str,
    pub at: i64,
}

const COLUMNS: &str = "id, title, name, by, project, host, updated_at, version, secret IS NOT NULL";

fn row(r: &Row<'_>) -> rusqlite::Result<PageRow> {
    Ok(PageRow {
        id: r.get(0)?,
        title: r.get(1)?,
        name: r.get(2)?,
        by: r.get(3)?,
        project: r.get(4)?,
        host: r.get(5)?,
        at: r.get(6)?,
        version: r.get(7)?,
        shared: r.get(8)?,
    })
}

impl Store {
    /// Keep `v` as the next version of the page of its team and name, and make the page when
    /// there is none. The page's id is `v.id` only then. Returns the page and its new version.
    pub fn page_publish(&self, v: &NewVersion<'_>) -> Result<PageRow> {
        let tx = self.conn.unchecked_transaction()?;
        let found: Option<(String, i64)> = tx
            .query_row(
                "SELECT id, version FROM pages WHERE team = ?1 AND name = ?2",
                params![v.team, v.name],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let (id, version) = match found {
            Some((id, last)) => {
                let version = last + 1;
                tx.execute(
                    "UPDATE pages SET title = ?2, by = ?3, project = ?4, host = ?5, updated_at = ?6, version = ?7 WHERE id = ?1",
                    params![id, v.title, v.by, v.project, v.host, v.at, version],
                )?;
                (id, version)
            }
            None => {
                tx.execute(
                    "INSERT INTO pages (id, team, name, title, by, project, host, created_at, updated_at, version) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8, 1)",
                    params![v.id, v.team, v.name, v.title, v.by, v.project, v.host, v.at],
                )?;
                (v.id.to_owned(), 1)
            }
        };
        tx.execute(
            "INSERT INTO page_versions (page, version, title, by, at, html) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, version, v.title, v.by, v.at, v.html],
        )?;
        tx.execute(
            "DELETE FROM page_versions WHERE page = ?1 AND version <= ?2",
            params![id, version - KEPT_VERSIONS],
        )?;
        let page = tx.query_row(
            &format!("SELECT {COLUMNS} FROM pages WHERE id = ?1"),
            params![id],
            row,
        )?;
        tx.commit()?;
        Ok(page)
    }

    /// Every page, the newest first.
    pub fn pages(&self) -> Result<Vec<PageRow>> {
        let mut q = self
            .conn
            .prepare(&format!("SELECT {COLUMNS} FROM pages ORDER BY updated_at DESC, id"))?;
        Ok(q.query_map([], row)?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn page(&self, id: &str) -> Result<Option<PageRow>> {
        Ok(self
            .conn
            .query_row(&format!("SELECT {COLUMNS} FROM pages WHERE id = ?1"), params![id], row)
            .optional()?)
    }

    /// The page a secret link is of.
    pub fn page_of_secret(&self, secret: &str) -> Result<Option<PageRow>> {
        Ok(self
            .conn
            .query_row(&format!("SELECT {COLUMNS} FROM pages WHERE secret = ?1"), params![secret], row)
            .optional()?)
    }

    /// The versions of a page, the newest first.
    pub fn page_versions(&self, id: &str) -> Result<Vec<VersionRow>> {
        let mut q = self.conn.prepare(
            "SELECT version, title, by, at, length(CAST(html AS BLOB)) FROM page_versions WHERE page = ?1 ORDER BY version DESC",
        )?;
        let rows = q.query_map(params![id], |r| {
            Ok(VersionRow { version: r.get(0)?, title: r.get(1)?, by: r.get(2)?, at: r.get(3)?, bytes: r.get(4)? })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The HTML of one version, the newest when `version` is none.
    pub fn page_html(&self, id: &str, version: Option<i64>) -> Result<Option<String>> {
        let sql = match version {
            Some(_) => "SELECT html FROM page_versions WHERE page = ?1 AND version = ?2",
            None => "SELECT html FROM page_versions WHERE page = ?1 ORDER BY version DESC LIMIT 1",
        };
        let got = match version {
            Some(n) => self.conn.query_row(sql, params![id, n], |r| r.get(0)),
            None => self.conn.query_row(sql, params![id], |r| r.get(0)),
        };
        Ok(got.optional()?)
    }

    /// Give a page the secret `secret` unless it has one; returns the secret it has now, or
    /// none when there is no such page.
    pub fn page_share(&self, id: &str, secret: &str) -> Result<Option<String>> {
        self.conn.execute(
            "UPDATE pages SET secret = ?2 WHERE id = ?1 AND secret IS NULL",
            params![id, secret],
        )?;
        Ok(self
            .conn
            .query_row("SELECT secret FROM pages WHERE id = ?1", params![id], |r| r.get::<_, Option<String>>(0))
            .optional()?
            .flatten())
    }

    /// The secret of a page, none when it is private or there is no such page.
    pub fn page_secret(&self, id: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT secret FROM pages WHERE id = ?1", params![id], |r| r.get::<_, Option<String>>(0))
            .optional()?
            .flatten())
    }

    /// Make a page private: its link is dead, and a later one is new. False when there is no
    /// such page.
    pub fn page_unshare(&self, id: &str) -> Result<bool> {
        Ok(self.conn.execute("UPDATE pages SET secret = NULL WHERE id = ?1", params![id])? > 0)
    }

    /// Delete a page with its versions. False when there is no such page.
    pub fn page_remove(&self, id: &str) -> Result<bool> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute("DELETE FROM page_versions WHERE page = ?1", params![id])?;
        let gone = tx.execute("DELETE FROM pages WHERE id = ?1", params![id])? > 0;
        tx.commit()?;
        Ok(gone)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version<'a>(id: &'a str, team: &'a str, name: &'a str, html: &'a str, at: i64) -> NewVersion<'a> {
        NewVersion { id, team, name, title: "T", by: "a", project: "p", host: "", html, at }
    }

    #[test]
    fn the_same_team_and_name_is_a_new_version_and_another_team_is_a_new_page() {
        let s = Store::open_in_memory().expect("store");
        let one = s.page_publish(&version("id1", "lead", "report", "<p>1</p>", 10)).expect("first");
        let two = s.page_publish(&version("id2", "lead", "report", "<p>2</p>", 20)).expect("second");
        let other = s.page_publish(&version("id3", "other", "report", "<p>3</p>", 30)).expect("other team");
        assert_eq!((one.id.as_str(), one.version), ("id1", 1));
        assert_eq!((two.id.as_str(), two.version), ("id1", 2));
        assert_eq!((other.id.as_str(), other.version), ("id3", 1));
        assert_eq!(s.page_html("id1", None).expect("html").as_deref(), Some("<p>2</p>"));
        assert_eq!(s.page_html("id1", Some(1)).expect("html").as_deref(), Some("<p>1</p>"));
        let listed: Vec<_> = s.pages().expect("list").into_iter().map(|p| p.id).collect();
        assert_eq!(listed, ["id3", "id1"], "the newest first");
    }

    #[test]
    fn only_the_last_versions_stay() {
        let s = Store::open_in_memory().expect("store");
        for n in 1..=(KEPT_VERSIONS + 5) {
            s.page_publish(&version("id", "t", "n", &format!("<p>{n}</p>"), n)).expect("publish");
        }
        let kept: Vec<_> = s.page_versions("id").expect("versions").into_iter().map(|v| v.version).collect();
        assert_eq!(kept.len() as i64, KEPT_VERSIONS);
        assert_eq!((kept[0], *kept.last().expect("one")), (KEPT_VERSIONS + 5, 6));
        assert_eq!(s.page_html("id", Some(5)).expect("html"), None);
    }

    #[test]
    fn a_link_lives_until_the_page_is_made_private_and_a_later_one_is_new() {
        let s = Store::open_in_memory().expect("store");
        s.page_publish(&version("id", "t", "n", "<p></p>", 1)).expect("publish");
        assert_eq!(s.page_share("id", "one").expect("share").as_deref(), Some("one"));
        // Sharing a shared page keeps its link.
        assert_eq!(s.page_share("id", "two").expect("share").as_deref(), Some("one"));
        assert!(s.page_of_secret("one").expect("by secret").expect("found").shared);
        assert!(s.page_unshare("id").expect("unshare"));
        assert_eq!(s.page_of_secret("one").expect("by secret"), None);
        assert_eq!(s.page_share("id", "three").expect("share").as_deref(), Some("three"));
        assert_eq!(s.page_share("nope", "x").expect("share"), None);
        assert!(s.page_remove("id").expect("remove"));
        assert_eq!(s.page_of_secret("three").expect("by secret"), None);
        assert_eq!(s.page_versions("id").expect("versions"), []);
    }
}
