//! 两张投影输入缓存表的读写。缓存独立于"是否发生文件写入"，每轮按输入哈希
//! 无条件 INSERT OR REPLACE，修掉"内容不变→不 append projection→缓存永不更新"漏洞。
use crate::db::Db;
use anyhow::Result;
use rusqlite::{params, OptionalExtension};

pub const GLOBAL_TARGET: &str = "global";

#[derive(Debug, Clone, PartialEq)]
pub struct DirectionCache {
    pub docs_hash: String,
    pub direction: String,
    pub keywords: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BodyCache {
    pub docs_hash: String,
    pub hits_hash: Option<String>,
    pub body: String,
}

pub fn get_direction(db: &Db, target: &str) -> Result<Option<DirectionCache>> {
    let row = db.conn().query_row(
        "SELECT docs_hash, direction, keywords FROM projection_direction_cache WHERE target=?1",
        params![target],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)),
    ).optional()?;
    Ok(row.map(|(docs_hash, direction, kw_json)| DirectionCache {
        docs_hash,
        direction,
        keywords: serde_json::from_str(&kw_json).unwrap_or_default(),
    }))
}

pub fn put_direction(db: &Db, target: &str, c: &DirectionCache, now_ms: i64) -> Result<()> {
    let kw = serde_json::to_string(&c.keywords)?;
    db.conn().execute(
        "INSERT OR REPLACE INTO projection_direction_cache(target, docs_hash, direction, keywords, updated_at)\
         VALUES (?1,?2,?3,?4,?5)",
        params![target, c.docs_hash, c.direction, kw, now_ms],
    )?;
    Ok(())
}

pub fn get_body(db: &Db, target: &str) -> Result<Option<BodyCache>> {
    let row = db.conn().query_row(
        "SELECT docs_hash, hits_hash, body FROM projection_body_cache WHERE target=?1",
        params![target],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, String>(2)?)),
    ).optional()?;
    Ok(row.map(|(docs_hash, hits_hash, body)| BodyCache { docs_hash, hits_hash, body }))
}

pub fn put_body(db: &Db, target: &str, c: &BodyCache, now_ms: i64) -> Result<()> {
    db.conn().execute(
        "INSERT OR REPLACE INTO projection_body_cache(target, docs_hash, hits_hash, body, updated_at)\
         VALUES (?1,?2,?3,?4,?5)",
        params![target, c.docs_hash, c.hits_hash, c.body, now_ms],
    )?;
    Ok(())
}

pub fn delete_caches(db: &Db, target: &str) -> Result<()> {
    db.conn().execute("DELETE FROM projection_direction_cache WHERE target=?1", params![target])?;
    db.conn().execute("DELETE FROM projection_body_cache WHERE target=?1", params![target])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_roundtrip_and_replace() {
        let db = Db::open_in_memory().unwrap();
        assert!(get_body(&db, "global").unwrap().is_none());
        put_body(&db, "global", &BodyCache { docs_hash: "h1".into(), hits_hash: None, body: "b1".into() }, 1).unwrap();
        assert_eq!(get_body(&db, "global").unwrap().unwrap().body, "b1");
        // REPLACE 同 target
        put_body(&db, "global", &BodyCache { docs_hash: "h2".into(), hits_hash: None, body: "b2".into() }, 2).unwrap();
        let got = get_body(&db, "global").unwrap().unwrap();
        assert_eq!((got.docs_hash.as_str(), got.body.as_str()), ("h2", "b2"));
    }

    #[test]
    fn direction_roundtrip_and_delete() {
        let db = Db::open_in_memory().unwrap();
        put_direction(&db, "/p", &DirectionCache { docs_hash: "d".into(),
            direction: "dir".into(), keywords: vec!["a".into(), "b".into()] }, 1).unwrap();
        let got = get_direction(&db, "/p").unwrap().unwrap();
        assert_eq!(got.keywords, vec!["a".to_string(), "b".to_string()]);
        put_body(&db, "/p", &BodyCache { docs_hash: "d".into(), hits_hash: Some("hh".into()), body: "m".into() }, 1).unwrap();
        delete_caches(&db, "/p").unwrap();
        assert!(get_direction(&db, "/p").unwrap().is_none());
        assert!(get_body(&db, "/p").unwrap().is_none());
    }
}
