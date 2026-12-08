//! Account friends: one account asks another, and once the other accepts, every character of
//! each is friends with every character of the other (`friendships` rows, so the game's friend
//! list and its removal work as for any friend). Characters made later become friends with the
//! other account's characters when first saved ([`Db::save_character`]). Removing the account
//! friendship removes the friendships between their characters that it made (`account_friend`;
//! not those they had before or made in game). The Discord bot sends requests
//! to linked targets by DM ([`Db::unnotified_friend_requests`]).

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use crate::{Db, Error, Result, now};

/// How an account stands with another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FriendState {
    /// Accepted: their characters are friends.
    Friends,
    /// The other account asked; waiting for this one's answer.
    Incoming,
    /// This account asked; waiting for the other's answer.
    Outgoing,
}

/// Another account as one account sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AccountFriend {
    pub account_id: u32,
    pub username: String,
    pub state: FriendState,
    /// Unix time it was asked.
    pub requested_at: i64,
    /// Unix time it was accepted (friends).
    pub accepted_at: Option<i64>,
}

/// A request waiting for its target, who is linked to Discord and hasn't been sent it yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FriendRequestNotice {
    pub requester_id: u32,
    pub requester_username: String,
    pub target_id: u32,
    pub target_username: String,
    /// The target's Discord user id.
    pub discord_id: String,
    pub requested_at: i64,
}

/// What a request did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Requested {
    /// Waiting for the other account's answer.
    Sent,
    /// The other account had asked this one already: now friends, with these character
    /// friendships (low, high) new.
    Accepted(Vec<(u32, u32)>),
}

/// Requests an account may have waiting for an answer.
pub const MAX_PENDING_REQUESTS: i64 = 25;
/// Accounts an account may ask in an hour (asking the same one again counts once).
pub const MAX_NEW_REQUESTS_PER_HOUR: i64 = 10;
/// How long the bot doesn't DM a target about the same requester again, s (a request withdrawn
/// and asked again is listed once this is over, if it still waits).
pub const RENOTIFY_AFTER: i64 = 24 * 3600;

/// The character pairs (low, high) of two accounts.
fn character_pairs(conn: &Connection, a: u32, b: u32) -> rusqlite::Result<Vec<(u32, u32)>> {
    let mut stmt = conn.prepare(
        "SELECT min(x.id, y.id), max(x.id, y.id) FROM characters x, characters y
         WHERE x.account_id = ?1 AND y.account_id = ?2 ORDER BY 1, 2",
    )?;
    let rows = stmt.query_map(params![a, b], |r| Ok((r.get(0)?, r.get(1)?)))?;
    rows.collect()
}

/// The most character friendships accepting one account friend makes. With the game's character
/// slots (4 per mode) two accounts have far fewer; more means characters made around the slots,
/// and inserting them all would hold the write lock for long.
pub const MAX_CHARACTER_PAIRS: i64 = 1024;

/// How many character pairs two accounts have.
fn pair_count(conn: &Connection, a: u32, b: u32) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT (SELECT count(*) FROM characters WHERE account_id = ?1) * (SELECT count(*) FROM characters WHERE account_id = ?2)",
        params![a, b],
        |r| r.get(0),
    )
}

/// A new character `id` of `account` becomes friends with the characters of the account's
/// friends (inside [`Db::save_character`]'s transaction).
pub(crate) fn befriend_new_character(conn: &Connection, id: u32, account: u32, at: i64) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO friendships (low, high, created_at, account_friend)
         SELECT min(?1, c.id), max(?1, c.id), ?3, 1 FROM characters c JOIN account_friends f
           ON (f.requester = ?2 AND c.account_id = f.target) OR (f.target = ?2 AND c.account_id = f.requester)
         WHERE f.accepted = 1 AND c.id <> ?1",
        params![id, account, at],
    )?;
    Ok(())
}

impl Db {
    /// The accounts `account` is friends with or has a request with, by username.
    pub fn account_friends(&self, account: u32) -> Result<Vec<AccountFriend>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT a.id, a.username, f.accepted, f.requester = ?1, f.created_at, f.accepted_at
             FROM account_friends f JOIN accounts a ON a.id = CASE WHEN f.requester = ?1 THEN f.target ELSE f.requester END
             WHERE f.requester = ?1 OR f.target = ?1 ORDER BY a.username",
        )?;
        let rows = stmt.query_map([account], |r| {
            let (accepted, mine): (bool, bool) = (r.get(2)?, r.get(3)?);
            Ok(AccountFriend {
                account_id: r.get(0)?,
                username: r.get(1)?,
                state: match (accepted, mine) {
                    (true, _) => FriendState::Friends,
                    (false, true) => FriendState::Outgoing,
                    (false, false) => FriendState::Incoming,
                },
                requested_at: r.get(4)?,
                accepted_at: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// How `account` stands with `other` (none: neither asked).
    pub fn account_friend(&self, account: u32, other: u32) -> Result<Option<AccountFriend>> {
        Ok(self.account_friends(account)?.into_iter().find(|f| f.account_id == other))
    }

    /// `from` asks `to`. If `to` had asked `from` already, that is accepted instead.
    pub fn request_account_friend(&self, from: u32, to: u32) -> Result<Requested> {
        if from == to {
            return Err(Error::Invalid("an account can't befriend itself".into()));
        }
        if self.account(to)?.is_none() {
            return Err(Error::NotFound("account"));
        }
        match self.account_friend(from, to)?.map(|f| f.state) {
            Some(FriendState::Friends) => Err(Error::Conflict("already friends".into())),
            Some(FriendState::Outgoing) => Err(Error::Conflict("already asked".into())),
            Some(FriendState::Incoming) => Ok(Requested::Accepted(self.accept_account_friend(from, to)?)),
            None => {
                let mut conn = self.conn();
                let tx = conn.transaction()?;
                let t = now();
                tx.execute(
                    "DELETE FROM friend_request_history WHERE requested_at < ?1 AND (notified_at IS NULL OR notified_at < ?1)",
                    [t - RENOTIFY_AFTER],
                )?;
                let pending: i64 =
                    tx.query_row("SELECT count(*) FROM account_friends WHERE requester = ?1 AND accepted = 0", [from], |r| r.get(0))?;
                if pending >= MAX_PENDING_REQUESTS {
                    return Err(Error::Conflict(format!("{pending} friend requests are waiting for an answer: withdraw some first")));
                }
                let lately: i64 = tx.query_row(
                    "SELECT count(*) FROM friend_request_history WHERE requester = ?1 AND target <> ?2 AND requested_at >= ?3",
                    params![from, to, t - 3600],
                    |r| r.get(0),
                )?;
                if lately >= MAX_NEW_REQUESTS_PER_HOUR {
                    return Err(Error::TooMany("too many friend requests this hour: try again later".into()));
                }
                tx.execute("INSERT INTO account_friends (requester, target, created_at) VALUES (?1, ?2, ?3)", params![from, to, t])?;
                tx.execute(
                    "INSERT INTO friend_request_history (requester, target, requested_at) VALUES (?1, ?2, ?3)
                     ON CONFLICT (requester, target) DO UPDATE SET requested_at = excluded.requested_at",
                    params![from, to, t],
                )?;
                tx.commit()?;
                Ok(Requested::Sent)
            }
        }
    }

    /// `target` accepts `requester`'s request: every character of each becomes friends with
    /// every character of the other. Returns the character friendships (low, high) that are new.
    /// Refused (the request kept) when that is more than [`MAX_CHARACTER_PAIRS`].
    pub fn accept_account_friend(&self, target: u32, requester: u32) -> Result<Vec<(u32, u32)>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let t = now();
        let pairs = pair_count(&tx, requester, target)?;
        if pairs > MAX_CHARACTER_PAIRS {
            return Err(Error::Invalid(format!(
                "the two accounts have too many characters to befriend them all ({pairs} pairs, at most {MAX_CHARACTER_PAIRS}): delete some first"
            )));
        }
        let n = tx.execute(
            "UPDATE account_friends SET accepted = 1, accepted_at = ?3 WHERE requester = ?1 AND target = ?2 AND accepted = 0",
            params![requester, target, t],
        )?;
        if n == 0 {
            return Err(Error::NotFound("friend request"));
        }
        let mut added = Vec::new();
        {
            let mut insert = tx.prepare("INSERT OR IGNORE INTO friendships (low, high, created_at, account_friend) VALUES (?1, ?2, ?3, 1)")?;
            for (low, high) in character_pairs(&tx, requester, target)? {
                if insert.execute(params![low, high, t])? > 0 {
                    added.push((low, high));
                }
            }
        }
        tx.commit()?;
        Ok(added)
    }

    /// `target` turns down `requester`'s request (it is deleted; they may ask again).
    pub fn reject_account_friend(&self, target: u32, requester: u32) -> Result<()> {
        let n = self.conn().execute(
            "DELETE FROM account_friends WHERE requester = ?1 AND target = ?2 AND accepted = 0",
            params![requester, target],
        )?;
        if n == 0 { Err(Error::NotFound("friend request")) } else { Ok(()) }
    }

    /// Ends `account`'s friendship with `other` (or a request either way). For a friendship,
    /// every friendship between their characters goes too; returns those (low, high).
    pub fn remove_account_friend(&self, account: u32, other: u32) -> Result<Vec<(u32, u32)>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let accepted: Option<bool> = tx
            .query_row(
                "DELETE FROM account_friends WHERE (requester = ?1 AND target = ?2) OR (requester = ?2 AND target = ?1)
                 RETURNING accepted",
                params![account, other],
                |r| r.get(0),
            )
            .optional()?;
        let Some(accepted) = accepted else {
            return Err(Error::NotFound("account friend"));
        };
        let mut removed = Vec::new();
        if accepted {
            let mut delete = tx.prepare("DELETE FROM friendships WHERE low = ?1 AND high = ?2 AND account_friend = 1")?;
            for (low, high) in character_pairs(&tx, account, other)? {
                if delete.execute(params![low, high])? > 0 {
                    removed.push((low, high));
                }
            }
        }
        tx.commit()?;
        Ok(removed)
    }

    /// Requests waiting for a target linked to Discord that the bot hasn't sent yet, oldest first.
    pub fn unnotified_friend_requests(&self) -> Result<Vec<FriendRequestNotice>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT r.id, r.username, t.id, t.username, t.discord_id, f.created_at
             FROM account_friends f JOIN accounts r ON r.id = f.requester JOIN accounts t ON t.id = f.target
             WHERE f.accepted = 0 AND f.notified_at IS NULL AND t.discord_id IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM friend_request_history h
                               WHERE h.requester = f.requester AND h.target = f.target AND h.notified_at >= ?1)
             ORDER BY f.created_at, r.id",
        )?;
        let rows = stmt.query_map([now() - RENOTIFY_AFTER], |r| {
            Ok(FriendRequestNotice {
                requester_id: r.get(0)?,
                requester_username: r.get(1)?,
                target_id: r.get(2)?,
                target_username: r.get(3)?,
                discord_id: r.get(4)?,
                requested_at: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The bot sent `target` the request from `requester`; false if there is no such request.
    /// Remembered for the pair ([`RENOTIFY_AFTER`]), also if the request is withdrawn.
    pub fn mark_friend_request_notified(&self, requester: u32, target: u32) -> Result<bool> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let t = now();
        let n = tx.execute(
            "UPDATE account_friends SET notified_at = ?3 WHERE requester = ?1 AND target = ?2 AND accepted = 0",
            params![requester, target, t],
        )?;
        if n > 0 {
            tx.execute(
                "INSERT INTO friend_request_history (requester, target, requested_at, notified_at) VALUES (?1, ?2, ?3, ?3)
                 ON CONFLICT (requester, target) DO UPDATE SET notified_at = excluded.notified_at",
                params![requester, target, t],
            )?;
        }
        tx.commit()?;
        Ok(n > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Character;

    fn character(name: &str) -> Character {
        Character {
            name: name.into(),
            mode: "progression".into(),
            playfield: 1200,
            pos: [0.0; 3],
            team: Vec::new(),
            stars: 0,
            upgrades: Default::default(),
            tokens: Default::default(),
            xp: 0,
            level: 1,
            minifigure_levels: Default::default(),
            purchased_upgrades: Default::default(),
            tags: Default::default(),
            counters: Default::default(),
            defeats: Default::default(),
            visits: Default::default(),
            finds: Default::default(),
            smashed: Default::default(),
            collection: None,
            quests: Default::default(),
            story: Default::default(),
            speed: 1.0,
        }
    }

    /// Accounts with characters made around the slots can't be befriended: it would insert
    /// every pair at once.
    #[test]
    fn too_many_pairs_are_refused() {
        let db = Db::open_in_memory().unwrap();
        let a = db.create_account("alice", None, 0).unwrap();
        let b = db.create_account("bob", None, 0).unwrap();
        let mut last = 0;
        for (account, n) in [(a.id, 32), (b.id, 33)] {
            for i in 0..n {
                last = db.new_character_id().unwrap();
                db.save_character(last, account, &character(&format!("c{account}x{i}"))).unwrap();
            }
        }
        assert!(32 * 33 > MAX_CHARACTER_PAIRS);
        db.request_account_friend(a.id, b.id).unwrap();
        assert!(matches!(db.accept_account_friend(b.id, a.id), Err(Error::Invalid(_))));
        // nothing made, the request still there
        assert!(db.friends_of(last).unwrap().is_empty());
        assert_eq!(db.account_friend(b.id, a.id).unwrap().unwrap().state, FriendState::Incoming);
        assert!(matches!(db.request_account_friend(b.id, a.id), Err(Error::Invalid(_))));
    }

    /// Asking, withdrawing and asking again doesn't DM the target again within a day; requests
    /// waiting and new ones an hour are limited.
    #[test]
    fn request_spam_is_limited() {
        let db = Db::open_in_memory().unwrap();
        let a = db.create_account("alice", None, 0).unwrap();
        let b = db.create_account("bob", None, 0).unwrap();
        db.link_discord(b.id, "100000000000000002").unwrap();
        db.request_account_friend(a.id, b.id).unwrap();
        assert_eq!(db.unnotified_friend_requests().unwrap().len(), 1);
        assert!(db.mark_friend_request_notified(a.id, b.id).unwrap());
        for _ in 0..3 {
            db.remove_account_friend(a.id, b.id).unwrap();
            db.request_account_friend(a.id, b.id).unwrap();
            assert!(db.unnotified_friend_requests().unwrap().is_empty(), "not DMed again");
        }
        // a day later it is listed again (still waiting)
        db.conn().execute("UPDATE friend_request_history SET notified_at = notified_at - ?1", [RENOTIFY_AFTER + 1]).unwrap();
        assert_eq!(db.unnotified_friend_requests().unwrap().len(), 1);

        // new accounts an hour
        let others: Vec<u32> =
            (0..MAX_NEW_REQUESTS_PER_HOUR + 1).map(|i| db.create_account(&format!("player{i}"), None, 0).unwrap().id).collect();
        for &o in &others[..MAX_NEW_REQUESTS_PER_HOUR as usize - 1] {
            db.request_account_friend(a.id, o).unwrap();
        }
        assert!(matches!(db.request_account_friend(a.id, others[others.len() - 1]), Err(Error::TooMany(_))));
        // asking bob again doesn't count as new
        db.remove_account_friend(a.id, b.id).unwrap();
        db.request_account_friend(a.id, b.id).unwrap();

        // requests waiting (each an hour apart)
        for i in 0.. {
            db.conn().execute("UPDATE friend_request_history SET requested_at = requested_at - 7200", []).unwrap();
            let o = db.create_account(&format!("queued{i}"), None, 0).unwrap().id;
            match db.request_account_friend(a.id, o) {
                Ok(_) => {}
                Err(Error::Conflict(m)) if m.contains("waiting") => break,
                Err(e) => panic!("{e}"),
            }
        }
        let outgoing = db.account_friends(a.id).unwrap().into_iter().filter(|f| f.state == FriendState::Outgoing).count();
        assert_eq!(outgoing as i64, MAX_PENDING_REQUESTS);
    }

    fn sorted(mut v: Vec<u32>) -> Vec<u32> {
        v.sort();
        v
    }

    #[test]
    fn requests_accept_and_remove() {
        let db = Db::open_in_memory().unwrap();
        let a = db.create_account("alice", None, 0).unwrap();
        let b = db.create_account("bob", None, 0).unwrap();
        let c = db.create_account("carol", None, 0).unwrap();
        db.save_character(a.id, a.id, &character("alice")).unwrap();
        let a2 = db.new_character_id().unwrap();
        db.save_character(a2, a.id, &character("alice2")).unwrap();
        db.save_character(b.id, b.id, &character("bob")).unwrap();

        assert!(matches!(db.request_account_friend(a.id, a.id), Err(Error::Invalid(_))));
        assert!(matches!(db.request_account_friend(a.id, 1), Err(Error::NotFound(_))));
        assert_eq!(db.request_account_friend(a.id, b.id).unwrap(), Requested::Sent);
        assert!(matches!(db.request_account_friend(a.id, b.id), Err(Error::Conflict(_))));
        assert_eq!(db.account_friend(a.id, b.id).unwrap().unwrap().state, FriendState::Outgoing);
        assert_eq!(db.account_friend(b.id, a.id).unwrap().unwrap().state, FriendState::Incoming);
        assert!(db.friends_of(b.id).unwrap().is_empty(), "nothing until accepted");

        // the bot's DMs: only targets linked to Discord, once
        assert!(db.unnotified_friend_requests().unwrap().is_empty());
        db.link_discord(b.id, "100000000000000002").unwrap();
        let n = db.unnotified_friend_requests().unwrap();
        assert_eq!((n.len(), n[0].requester_username.as_str(), n[0].discord_id.as_str()), (1, "alice", "100000000000000002"));
        assert!(db.mark_friend_request_notified(a.id, b.id).unwrap());
        assert!(db.unnotified_friend_requests().unwrap().is_empty());

        // accepting befriends every pair of characters (alice and bob were friends already)
        assert!(db.add_friendship(a.id, b.id).unwrap());
        assert!(matches!(db.accept_account_friend(a.id, b.id), Err(Error::NotFound(_))), "only the target accepts");
        let added = db.accept_account_friend(b.id, a.id).unwrap();
        assert_eq!(added, vec![(a2.min(b.id), a2.max(b.id))]);
        assert_eq!(sorted(db.friends_of(b.id).unwrap()), sorted(vec![a.id, a2]));
        assert_eq!(db.account_friend(a.id, b.id).unwrap().unwrap().state, FriendState::Friends);
        assert!(matches!(db.request_account_friend(b.id, a.id), Err(Error::Conflict(_))));

        // a character made later too (not when saved again)
        let b2 = db.new_character_id().unwrap();
        db.save_character(b2, b.id, &character("bob2")).unwrap();
        db.save_character(b2, b.id, &character("bob2")).unwrap();
        assert_eq!(sorted(db.friends_of(b2).unwrap()), sorted(vec![a.id, a2]));
        assert!(db.friends_of(c.id).unwrap().is_empty());
        // befriended in game as well: theirs from now on
        assert!(!db.add_friendship(b2, a2).unwrap());

        // asking someone who asked you accepts
        db.save_character(c.id, c.id, &character("carol")).unwrap();
        assert_eq!(db.request_account_friend(c.id, a.id).unwrap(), Requested::Sent);
        let Requested::Accepted(pairs) = db.request_account_friend(a.id, c.id).unwrap() else { panic!("not accepted") };
        assert_eq!(pairs.len(), 2);
        assert_eq!(sorted(db.friends_of(c.id).unwrap()), sorted(vec![a.id, a2]));

        // removing takes the characters' friendships it made along, not one they had before or
        // made in game; a rejected request is gone
        assert_eq!(db.remove_account_friend(a.id, b.id).unwrap().len(), 2);
        assert_eq!(sorted(db.friends_of(b.id).unwrap()), vec![a.id]);
        assert_eq!(db.friends_of(b2).unwrap(), vec![a2]);
        assert!(db.account_friend(a.id, b.id).unwrap().is_none());
        assert!(matches!(db.remove_account_friend(a.id, b.id), Err(Error::NotFound(_))));
        db.request_account_friend(b.id, c.id).unwrap();
        db.reject_account_friend(c.id, b.id).unwrap();
        assert!(db.account_friend(c.id, b.id).unwrap().is_none());
        assert_eq!(db.account_friends(a.id).unwrap().len(), 1);
    }
}
