//! State shared between the territory and game connections of one account.

use std::{
    collections::HashMap,
    sync::{
        LazyLock, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use lmoxide_net::types::Id32;
use tokio::sync::watch;

use crate::world;

/// account instance -> "territory connection is open"
static TERRITORY: LazyLock<Mutex<HashMap<u32, watch::Sender<bool>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Marks the account's territory connection open; drop the guard when it closes.
pub fn territory_opened(account: u32) -> TerritoryGuard {
    let (tx, _) = watch::channel(true);
    TERRITORY.lock().unwrap().insert(account, tx);
    TerritoryGuard(account)
}

pub struct TerritoryGuard(u32);

impl Drop for TerritoryGuard {
    fn drop(&mut self) {
        if let Some(tx) = TERRITORY.lock().unwrap().remove(&self.0) {
            let _ = tx.send(false);
        }
    }
}

/// Waits (up to `timeout`) until the account has no open territory connection.
///
/// The client drops the territory connection itself when it moves to the game server, but
/// FlowControl only tolerates that while still in WaitingForFullUpdate (0x410290): if the
/// character arrives first, the client reaches WaitingToSendInPlay, sees the territory
/// connection go, and logs out. So the game server sends the world only after it is gone.
pub async fn territory_closed(account: u32, timeout: Duration) -> bool {
    let rx = TERRITORY.lock().unwrap().get(&account).map(|tx| tx.subscribe());
    let Some(mut rx) = rx else { return true };
    tokio::time::timeout(timeout, rx.wait_for(|open| !*open)).await.is_ok()
}

/// account instance -> the character it plays (picked in the territory; the chat server finds
/// the character by the account's login cookie)
static CHARACTERS: LazyLock<Mutex<HashMap<u32, u32>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn set_character(account: u32, character: u32) {
    let old = CHARACTERS.lock().unwrap().insert(account, character).unwrap_or(account);
    if old != character {
        // a chat connection made before (after a server restart the client's chat reconnects
        // before its game login: it went to the account's id) is this character's now
        crate::chat::retarget(old, character);
    }
}

/// account -> the login cookie the territory or game port last accepted for it, and the address
/// it came from. Chat takes the cookie from there too: after a player's address changes, the
/// client's reconnect (`LoginFromCrash`) authenticates on the territory again before it
/// reconnects chat, and the universe login (which records `last_login_ip`) isn't part of it.
static ACCEPTED_FROM: LazyLock<Mutex<HashMap<u32, (u32, std::net::IpAddr)>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// Woken whenever [`ACCEPTED_FROM`] changes (a chat login waiting for its address).
static ACCEPTED_CHANGED: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// The territory or game port accepted `cookie` for `account` from `from`.
pub fn cookie_accepted(account: u32, cookie: u32, from: std::net::IpAddr) {
    ACCEPTED_FROM.lock().unwrap().insert(account, (cookie, from));
    ACCEPTED_CHANGED.notify_waiters();
}

/// Completes when [`cookie_accepted`] is next called (for any account). Make it (and `enable` it)
/// before looking at [`cookie_accepted_from`], so a call in between isn't missed.
pub fn cookie_accepted_changed() -> tokio::sync::futures::Notified<'static> {
    ACCEPTED_CHANGED.notified()
}

/// Where the territory or game port last accepted `cookie` for `account` (none if they last
/// accepted another of its cookies, or none yet).
pub fn cookie_accepted_from(account: u32, cookie: u32) -> Option<std::net::IpAddr> {
    ACCEPTED_FROM.lock().unwrap().get(&account).filter(|(c, _)| *c == cookie).map(|(_, ip)| *ip)
}

/// The character the account plays (its first, the account's id, if none was picked).
pub fn character_of(account: u32) -> u32 {
    CHARACTERS.lock().unwrap().get(&account).copied().unwrap_or(account)
}

/// A logged-in game connection (for the control interface: players online, kicks), by character.
struct Online {
    account: u32,
    /// Tells apart a newer connection of the same account.
    conn_id: u64,
    username: String,
    character_name: String,
    gm_level: u32,
    /// The character's game mode.
    mode: crate::instance::Mode,
    logged_in_at: i64,
    outbox: world::Outbox,
}

static ONLINE: LazyLock<Mutex<HashMap<u32, Online>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT_CONN: AtomicU64 = AtomicU64::new(1);

/// Registers the account's game connection with `character`, kicking an older one of the
/// account; dropping the guard unregisters it.
#[allow(clippy::too_many_arguments)]
pub fn online(
    account: u32,
    character: u32,
    username: &str,
    character_name: &str,
    gm_level: u32,
    mode: crate::instance::Mode,
    outbox: world::Outbox,
) -> OnlineGuard {
    let conn_id = NEXT_CONN.fetch_add(1, Ordering::Relaxed);
    let entry = Online {
        account,
        conn_id,
        username: username.into(),
        character_name: character_name.into(),
        gm_level,
        mode,
        logged_in_at: lmoxide_db::now(),
        outbox,
    };
    let mut online = ONLINE.lock().unwrap();
    for old in online.values().filter(|o| o.account == account) {
        let _ = old.outbox.send(world::Out::Kick(Some("Logged in from another client.".into())));
    }
    online.insert(character, entry);
    OnlineGuard { character, conn_id }
}

pub struct OnlineGuard {
    character: u32,
    conn_id: u64,
}

impl Drop for OnlineGuard {
    fn drop(&mut self) {
        let mut online = ONLINE.lock().unwrap();
        if online.get(&self.character).is_some_and(|o| o.conn_id == self.conn_id) {
            online.remove(&self.character);
        }
    }
}

/// Sends `out` to `character`'s connection, wherever it is (between playfields too); false if it
/// isn't online.
pub fn send(character: u32, out: world::Out) -> bool {
    ONLINE.lock().unwrap().get(&character).is_some_and(|o| o.outbox.send(out).is_ok())
}

/// The game mode of a character that is online.
pub fn mode_of(character: u32) -> Option<crate::instance::Mode> {
    ONLINE.lock().unwrap().get(&character).map(|o| o.mode)
}

/// Whether a character is in play.
pub fn is_online(character: u32) -> bool {
    ONLINE.lock().unwrap().contains_key(&character)
}

/// The GM level of a character that is online (0 otherwise).
pub fn gm_level(character: u32) -> u32 {
    ONLINE.lock().unwrap().get(&character).map_or(0, |o| o.gm_level)
}

/// Disconnects the account's game connection; false if it isn't online.
pub fn kick(account: u32, reason: Option<String>) -> bool {
    let online = ONLINE.lock().unwrap();
    let mut kicked = false;
    for o in online.values().filter(|o| o.account == account) {
        kicked |= o.outbox.send(world::Out::Kick(reason.clone())).is_ok();
    }
    kicked
}

/// Runs a test command as the account's character (as typed in chat): the characters it went
/// to, each with a receiver that resolves (with an error: the sender is dropped) once the
/// command has been handled. Empty if the account isn't online.
pub fn command(account: u32, text: &str) -> Vec<(u32, tokio::sync::oneshot::Receiver<()>)> {
    let online = ONLINE.lock().unwrap();
    let mut sent = Vec::new();
    for (&character, o) in online.iter().filter(|(_, o)| o.account == account) {
        let (done, handled) = tokio::sync::oneshot::channel();
        if o.outbox.send(world::Out::Command(text.to_string(), Some(std::sync::Arc::new(done)))).is_ok() {
            sent.push((character, handled));
        }
    }
    sent
}

/// Asks `character`'s connection to take achievements away (`None`: all); `None` if it isn't
/// online.
pub fn remove_achievements(character: u32, which: Option<Vec<u32>>) -> Option<tokio::sync::oneshot::Receiver<Vec<u32>>> {
    let online = ONLINE.lock().unwrap();
    let o = online.get(&character)?;
    let (tx, rx) = tokio::sync::oneshot::channel();
    o.outbox.send(world::Out::RemoveAchievements(which, std::sync::Arc::new(std::sync::Mutex::new(Some(tx))))).ok()?;
    Some(rx)
}

/// Asks `character`'s connection to rename it; `None` if it isn't online.
pub fn rename(character: u32, name: &str) -> Option<tokio::sync::oneshot::Receiver<Result<String, std::sync::Arc<lmoxide_db::Error>>>> {
    let online = ONLINE.lock().unwrap();
    let o = online.get(&character)?;
    let (tx, rx) = tokio::sync::oneshot::channel();
    o.outbox.send(world::Out::Rename(name.to_string(), std::sync::Arc::new(std::sync::Mutex::new(Some(tx))))).ok()?;
    Some(rx)
}

/// The name of a character in play changed (creation, a rename).
pub fn set_character_name(character: u32, name: &str) {
    if let Some(o) = ONLINE.lock().unwrap().get_mut(&character) {
        o.character_name = name.to_string();
    }
}

/// An online character by name (case-insensitive).
pub fn character_named(name: &str) -> Option<u32> {
    ONLINE.lock().unwrap().iter().find(|(_, o)| o.character_name.eq_ignore_ascii_case(name)).map(|(&c, _)| c)
}

/// The account's characters online (usually one).
pub fn characters_of(account: u32) -> Vec<u32> {
    ONLINE.lock().unwrap().iter().filter(|(_, o)| o.account == account).map(|(&c, _)| c).collect()
}

pub fn players() -> Vec<lmoxide_control::OnlinePlayer> {
    let online = ONLINE.lock().unwrap();
    let mut list: Vec<_> = online
        .iter()
        .map(|(&character, o)| {
            let id = Id32::new(crate::territory::CHARACTER_TYPE, character);
            lmoxide_control::OnlinePlayer {
                account_id: o.account,
                username: o.username.clone(),
                character_id: character,
                character_name: o.character_name.clone(),
                playfield: world::whereabouts(id).map(|(pf, _)| pf.model()),
                copy: world::whereabouts(id).map(|(pf, _)| pf.copy()),
                mode: Some(o.mode.id().into()),
                position: world::live_position(id),
                heading: world::live_position(id).and(world::facing_of(id)).map(|f| f[0].atan2(f[1]).to_degrees().rem_euclid(360.0)),
                gm_level: o.gm_level,
                logged_in_at: o.logged_in_at,
            }
        })
        .collect();
    list.sort_by(|a, b| a.character_name.cmp(&b.character_name));
    list
}

pub fn players_online() -> u32 {
    ONLINE.lock().unwrap().len() as u32
}

/// Disconnects everyone (shutdown); their connections save the characters as they close.
pub fn kick_all(reason: &str) {
    for o in ONLINE.lock().unwrap().values() {
        let _ = o.outbox.send(world::Out::Kick(Some(reason.into())));
    }
}
