//! Chat server. The client speaks plain-text IRC to it (`net::protocol::IRCConnection`, CRLF
//! lines) after the territory sends `PlayerInterface::ChatServerConnectReady(address, cookie,
//! character)`; zlib compression is off via `ChatCompression=false` in LocalConfig.xml.
//!
//! Client: `PASS :<cookie>`, `NICK <name>-<PlayerID stat>`, `USER hepp ignore ignore :<name>`;
//! we answer `001` (welcome) and `PONG`. Vicinity ("Say") text does not come through here: the
//! client sends it to the game server (`GameCharAgent::VicinityChatMessage`) after the HTTP chat
//! filter (`/rest/chat_filter`, see http.rs) approves it, and shows other players' lines only
//! when they arrive as `:<nick>!u@<inst>.0.0 VICINITYCHAT <sender> <mood> :<text>` on this
//! connection. The sender echoes its own line locally.
//!
//! Channels are IRC channels. The chat window's groups come from joined channels named
//! `#<group>_D<dimension>_<n>` (e.g. `ChatGroup_General`, the default "Global" tab): the server
//! makes the client join General on login. Other lines arrive as `FILTEREDPRIVMSG <target>
//! [<hash>] :<text>` (after the HTTP filter) and are relayed as `PRIVMSG` to the channel's other
//! members.
//!
//! The chat window only shows lines for groups it knows: channel lines (`PRIVMSG #channel`) and
//! tells (`PRIVMSG <own nick>`, the "Tell" group). `VICINITYCHAT` from a sender that isn't a
//! dynel near the player is dropped, so server lines (broadcasts, command answers) are a channel
//! message or a tell from "Server". A team is the channel `#ChatGroup_Team_D1_<team>` (the
//! window's "Team" button matches `ChatGroup_Team`): the server joins and parts its members.

use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    sync::{LazyLock, Mutex},
};

use futures::StreamExt;
use tokio::{
    io::AsyncWriteExt,
    net::TcpStream,
    sync::mpsc,
};
use tokio_util::codec::{FramedRead, LinesCodec};
use tracing::{Instrument, debug, info, info_span, warn};

/// character (the one the account plays) -> lines to send on its chat connection
static CLIENTS: LazyLock<Mutex<HashMap<u32, mpsc::Sender<String>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// character -> its IRC nick (`<name>-<PlayerID>`), the address of tells
static NICKS: LazyLock<Mutex<HashMap<u32, String>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// character -> its team's channel, while joined
static TEAM_CHANNELS: LazyLock<Mutex<HashMap<u32, String>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// channel name (lower case) -> member characters
static CHANNELS: LazyLock<Mutex<HashMap<String, HashSet<u32>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// Set by `--bot`: the test bot answers channel messages, so incoming chat can be seen with
/// a single client.
pub static BOT_ECHO: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Longest line accepted from a client.
const MAX_LINE: usize = 8 * 1024;
/// Lines waiting for one client's connection, at most.
const MAX_QUEUED_LINES: usize = 1024;
/// Channels one connection may be in.
const MAX_JOINED: usize = 32;
/// Messages a connection may send: a burst of this many, refilled at [`MESSAGES_PER_SECOND`]
/// (each is copied to everyone in the channel; past it they're dropped, not relayed).
const MESSAGE_BURST: f32 = 10.0;
const MESSAGES_PER_SECOND: f32 = 5.0;
/// The longest message text relayed to others (the client's chat box takes far less).
const MAX_TEXT: usize = 512;
/// How long a connection may take to log in (`PASS`).
const LOGIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Channels every character is put in.
const DEFAULT_CHANNELS: &[&str] = &["#ChatGroup_General_D1_1"];
/// Team channels: this prefix and the team number. Clients can't JOIN them themselves.
const TEAM_CHANNEL_PREFIX: &str = "#ChatGroup_Team_D1_";

pub async fn listen(addr: SocketAddr, max_per_ip: u32, proxies: Vec<ipnet::IpNet>) -> anyhow::Result<()> {
    let proxies = std::sync::Arc::new(proxies);
    let listener = crate::conn::bind(addr).await?;
    info!("chat listening on {addr}");
    loop {
        let (mut sock, proxy) = match listener.accept().await {
            Ok(a) => a,
            Err(e) => {
                warn!("chat: accept failed: {e}");
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                continue;
            }
        };
        let proxies = proxies.clone();
        tokio::spawn(async move {
            // the player's address: from a trusted TCP proxy's PROXY header (proxy.rs)
            let peer = match crate::proxy::client_addr(&mut sock, proxy, &proxies).await {
                Ok(peer) => peer,
                Err(e) => {
                    warn!(%proxy, "chat: {e:#}; closed");
                    return;
                }
            };
            let Some(guard) = crate::security::connection(peer.ip(), max_per_ip) else {
                warn!(%peer, "chat: too many connections from this address, refused");
                return;
            };
            async move {
                let _guard = guard;
                match handle(sock, peer).await {
                    Ok(()) => info!("disconnected"),
                    Err(e) => warn!("chat connection error: {e:#}"),
                }
            }
            .instrument(info_span!("chat", %peer))
            .await
        });
    }
}

async fn handle(sock: TcpStream, peer: SocketAddr) -> anyhow::Result<()> {
    let (rd, mut wr) = sock.into_split();
    let mut lines = FramedRead::new(rd, LinesCodec::new_with_max_length(MAX_LINE));
    let login_deadline = tokio::time::Instant::now() + LOGIN_TIMEOUT;
    // bounded: lines for a client that stops reading are dropped, not kept
    let (tx, mut rx) = mpsc::channel::<String>(MAX_QUEUED_LINES);
    // the account logged in, and the character it plays (looked up again for every line: the
    // game login can pick it after the chat connected, `retarget`)
    let mut login = None;
    let mut account = None;
    let mut nick = String::new();
    let mut budget = Budget::new();
    // a player this server sent to the peer server: its chat goes there (switch.rs)
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(login_deadline), if account.is_none() => {
                anyhow::bail!("no PASS within {LOGIN_TIMEOUT:?}");
            }
            line = lines.next() => {
                let Some(line) = line.transpose()? else { break };
                // (not the PASS cookie: it logs a player in)
                if line.get(..5).is_some_and(|c| c.eq_ignore_ascii_case("PASS ")) {
                    debug!("<- PASS …");
                } else {
                    debug!(%line, "<-");
                }
                if let Some(l) = login {
                    account = Some(crate::sessions::character_of(l));
                }
                let (cmd, rest) = line.split_once(' ').unwrap_or((line.as_str(), ""));
                match cmd.to_ascii_uppercase().as_str() {
                    "PASS" => {
                        let cookie: u32 = rest.trim_start_matches(':').trim().parse().unwrap_or(0);
                        let logged_in = chat_login(cookie, peer.ip(), login_deadline).await;
                        // chat is addressed to characters: the one the account plays
                        login = logged_in;
                        account = logged_in.map(crate::sessions::character_of);
                        info!(?account, "chat login");
                        let Some(a) = account else {
                            warn!("chat login with an invalid cookie");
                            break;
                        };
                        CLIENTS.lock().unwrap().insert(a, tx.clone());
                    }
                    "NICK" => {
                        // it goes into every line others receive from us: one IRC word only
                        let wanted = &one_word(rest.trim().trim_start_matches(':'));
                        if !valid_nick(wanted) {
                            warn!(len = wanted.len(), "chat: NICK refused, not a plain nick");
                            break;
                        }
                        if let Some(a) = account
                            && names_another(a, login, wanted)
                        {
                            warn!(%wanted, "chat: NICK refused, another character's name");
                            break;
                        }
                        // a change after USER: the same checks as at USER, and tells follow it
                        if let Some(a) = account
                            && NICKS.lock().unwrap().contains_key(&a)
                        {
                            if nick_taken(a, wanted) {
                                warn!(%wanted, "chat: NICK refused, in use by another character");
                                break;
                            }
                            NICKS.lock().unwrap().insert(a, wanted.clone());
                        }
                        nick = wanted.to_string();
                        info!(%nick, "chat nick");
                    }
                    "USER" => {
                        // tells go by nick: one character's only. A character whose name it is
                        // takes it back from one that registered it first (squatting).
                        if let Some(a) = account
                            && nick_taken(a, &nick)
                        {
                            if crate::sessions::character_named(name_part(&nick)).is_some_and(|c| ours(c, a, login)) {
                                let mut nicks = NICKS.lock().unwrap();
                                nicks.retain(|&other, n| other == a || !n.eq_ignore_ascii_case(&nick));
                                warn!(%nick, "chat: nick taken back from another character");
                            } else {
                                warn!(%nick, "chat: nick in use by another character, refused");
                                break;
                            }
                        }
                        send(&mut wr, &format!(":lmo 001 {nick} :Welcome to LEGO Minifigures Online")).await?;
                        if let Some(a) = account {
                            NICKS.lock().unwrap().insert(a, nick.clone());
                            for channel in DEFAULT_CHANNELS {
                                join(a, &nick, channel, &mut wr).await?;
                            }
                            set_team(a, crate::community::team_of(a));
                        }
                    }
                    "PING" => send(&mut wr, &format!(":lmo PONG lmo {rest}")).await?,
                    "JOIN" => {
                        if let Some(a) = account {
                            for channel in rest.split_whitespace().next().unwrap_or("").split(',') {
                                if is_team_channel(channel) {
                                    warn!(%nick, %channel, "chat: JOIN of a team channel refused");
                                    continue;
                                }
                                join(a, &nick, channel, &mut wr).await?;
                            }
                        }
                    }
                    "PART" => {
                        if let Some(a) = account {
                            for channel in rest.split_whitespace().next().unwrap_or("").split(',') {
                                part(a, channel);
                            }
                        }
                    }
                    "FILTEREDPRIVMSG" | "PRIVMSG" => {
                        let (target, text) = rest.split_once(" :").unwrap_or((rest, ""));
                        let target = target.split_whitespace().next().unwrap_or("");
                        // (a line ends at \n; a \r inside one would end it early for others)
                        let text = &text.replace('\r', " ");
                        if !budget.take() {
                            debug!(%nick, "chat: message dropped, sending too fast");
                            continue;
                        }
                        // relayed lines are short; a long one is cut on a character boundary
                        let text = &text[..text.floor_char_boundary(MAX_TEXT)];
                        // (tells are private: not their text)
                        if target.starts_with('#') {
                            debug!(%nick, %target, %text, "chat message");
                        } else {
                            debug!(%nick, %target, len = text.len(), "chat tell");
                        }
                        if let Some(a) = account
                            && crate::devcmd::is_command(text)
                        {
                            // a test command typed into a channel tab: run it in the player's
                            // game session (answers come as local chat lines), not relayed
                            let id = lmoxide_net::types::Id32::new(crate::territory::CHARACTER_TYPE, a);
                            crate::world::send_to(id, crate::world::Out::Command(text.to_string(), None));
                        } else if let Some(a) = account
                            && !target.starts_with('#')
                        {
                            tell(a, &nick, target, text);
                        } else if let Some(a) = account {
                            let line = format!(":{nick}!u@{a}.0.0 PRIVMSG {target} :{text}");
                            relay(a, target, &line);
                            if BOT_ECHO.load(std::sync::atomic::Ordering::Relaxed) {
                                let echo = format!(":Bot!u@2823.0.0 PRIVMSG {target} :you said: {text}");
                                let _ = tx.try_send(echo);
                            }
                        }
                    }
                    _ => debug!(%line, "chat command ignored"),
                }
            }
            Some(out) = rx.recv() => send(&mut wr, &out).await?,
        }
    }
    if let Some(a) = login.map(crate::sessions::character_of).or(account) {
        let mut clients = CLIENTS.lock().unwrap();
        if clients.get(&a).is_some_and(|c| c.same_channel(&tx)) {
            clients.remove(&a);
            NICKS.lock().unwrap().remove(&a);
            TEAM_CHANNELS.lock().unwrap().remove(&a);
            CHANNELS.lock().unwrap().retain(|_, members| {
                members.remove(&a);
                !members.is_empty()
            });
        }
    }
    Ok(())
}

/// The account whose cookie a `PASS` presents, from the address its game login came from or
/// the one the territory or game port last accepted the cookie from (a reconnect after the
/// player's address changed). Refused cookies count as failures of the address (as on the
/// territory and game ports), so cookies can't be guessed here faster than there.
///
/// A valid cookie from an address not seen yet waits (until `deadline`) for the territory or
/// game port to accept it from there: after the player's address changes, the client's chat
/// reconnects at once, a few seconds before the player answers "relocate to a new server?"
/// (LoginFromCrash), and it doesn't try again if refused.
async fn chat_login(cookie: u32, peer: std::net::IpAddr, deadline: tokio::time::Instant) -> Option<u32> {
    let ip_key = crate::security::ip_key(peer);
    if !crate::security::allowed(&ip_key) {
        warn!("chat login refused: too many failures from this address");
        return None;
    }
    let db = crate::state::db();
    let Some(account) = crate::state::or_log(db.game_session(cookie), "session", None) else {
        crate::security::failed(&ip_key);
        return None;
    };
    // the cookie goes to the address that logged in (universe.rs records it), or to where the
    // client took it to the territory or game server since
    let login_ip = crate::state::or_log(db.account(account), "account", None).and_then(|a| a.last_login_ip);
    if same_client(login_ip.as_deref(), peer) {
        return Some(account);
    }
    let mut waited = false;
    loop {
        let changed = crate::sessions::cookie_accepted_changed();
        tokio::pin!(changed);
        changed.as_mut().enable();
        if crate::sessions::cookie_accepted_from(account, cookie).is_some_and(|ip| same_network(ip, peer)) {
            if waited {
                info!(account, "chat login: the cookie was accepted from this address meanwhile");
            }
            return Some(account);
        }
        if !waited {
            info!(account, "chat login: waiting for the territory or game server to accept the cookie from this address");
            waited = true;
        }
        if tokio::time::timeout_at(deadline, changed).await.is_err() {
            crate::security::failed(&ip_key);
            return None;
        }
    }
}

/// Whether `peer` is the address a game login came from (`login_ip`; any if none is recorded).
fn same_client(login_ip: Option<&str>, peer: std::net::IpAddr) -> bool {
    let Some(login) = login_ip.and_then(|ip| ip.parse::<std::net::IpAddr>().ok()) else {
        return login_ip.is_none();
    };
    same_network(login, peer)
}

/// Whether `a` and `b` are the same client's address: equal, or for IPv6 in the same /64, where
/// privacy addresses change.
fn same_network(a: std::net::IpAddr, b: std::net::IpAddr) -> bool {
    use std::net::IpAddr;
    match (a.to_canonical(), b.to_canonical()) {
        (IpAddr::V6(a), IpAddr::V6(b)) => a.segments()[..4] == b.segments()[..4],
        (a, b) => a == b,
    }
}

/// A `NICK` with its whitespace runs joined by `_`: a character renamed to two words shows its
/// whole name, so its client's nick (`<name>-<PlayerID>`) may have a space, which would split
/// the prefix of every line others get from it.
fn one_word(nick: &str) -> String {
    nick.split_whitespace().collect::<Vec<_>>().join("_")
}

/// A token bucket for one connection's messages.
struct Budget {
    tokens: f32,
    at: std::time::Instant,
}

impl Budget {
    fn new() -> Self {
        Budget { tokens: MESSAGE_BURST, at: std::time::Instant::now() }
    }

    /// Takes one message's token, if there is one.
    fn take(&mut self) -> bool {
        let now = std::time::Instant::now();
        self.tokens = (self.tokens + now.duration_since(self.at).as_secs_f32() * MESSAGES_PER_SECOND).min(MESSAGE_BURST);
        self.at = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// Names only the server's own lines use (`:Server!u@...`, the echo bot): no client may take
/// them, or its lines would read as the server's.
const RESERVED_NICKS: &[&str] = &["server", "bot", "lmo", "system"];

/// The name part of a nick (`<name>-<PlayerID>`).
fn name_part(nick: &str) -> &str {
    nick.rsplit_once('-').map_or(nick, |(name, _)| name)
}

/// Unicode format characters (category Cf) that change how text around them shows: bidi
/// overrides, zero-width joiners and the like. `char::is_control` only covers Cc.
fn is_format(c: char) -> bool {
    matches!(c, '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}')
}

/// Whether a client's `NICK` can be used as it is: one IRC word (the client's is
/// `<name>-<PlayerID>`), without characters that end or restructure a line's prefix or change
/// how it shows, and not a name the server's own lines use.
fn valid_nick(nick: &str) -> bool {
    (1..=64).contains(&nick.len())
        && !nick.chars().any(|c| c.is_whitespace() || c.is_control() || is_format(c) || "!@:#,*?".contains(c))
        && !RESERVED_NICKS.iter().any(|r| r.eq_ignore_ascii_case(nick) || r.eq_ignore_ascii_case(name_part(nick)))
}

/// Whether character `c` is this connection's: the one it chats as, or one of the logged-in
/// account's (the game can pick the character after chat connected, `retarget`).
fn ours(c: u32, character: u32, login: Option<u32>) -> bool {
    c == character || login.is_some_and(|account| account == c || crate::sessions::characters_of(account).contains(&c))
}

/// Whether `nick`'s name part is the name of someone else's character online (taking it would
/// catch that player's tells and make lines read as theirs).
fn names_another(character: u32, login: Option<u32>, nick: &str) -> bool {
    crate::sessions::character_named(name_part(nick)).is_some_and(|c| !ours(c, character, login))
}

/// Whether another character's chat connection has `nick` (tells go by nick). The same
/// character reconnecting keeps its own.
fn nick_taken(account: u32, nick: &str) -> bool {
    NICKS.lock().unwrap().iter().any(|(&other, n)| other != account && n.eq_ignore_ascii_case(nick))
}

async fn join(account: u32, nick: &str, channel: &str, wr: &mut tokio::net::tcp::OwnedWriteHalf) -> std::io::Result<()> {
    if !channel.starts_with('#') {
        return Ok(());
    }
    if !add_member(account, channel) {
        warn!(account, %channel, "chat: JOIN refused, in {MAX_JOINED} channels already");
        return Ok(());
    }
    // the client treats a JOIN whose prefix nick is its own as "we joined"
    send(wr, &format!(":{nick}!u@{account}.0.0 JOIN {channel}")).await
}

/// Puts `account` in `channel`, unless that would make more than [`MAX_JOINED`] channels.
fn add_member(account: u32, channel: &str) -> bool {
    let mut channels = CHANNELS.lock().unwrap();
    let name = channel.to_ascii_lowercase();
    if channels.get(&name).is_some_and(|m| m.contains(&account)) {
        return true;
    }
    if channels.values().filter(|m| m.contains(&account)).count() >= MAX_JOINED {
        return false;
    }
    channels.entry(name).or_default().insert(account);
    true
}

fn part(account: u32, channel: &str) {
    let mut channels = CHANNELS.lock().unwrap();
    let name = channel.to_ascii_lowercase();
    if let Some(members) = channels.get_mut(&name) {
        members.remove(&account);
        if members.is_empty() {
            channels.remove(&name);
        }
    }
}

fn is_team_channel(channel: &str) -> bool {
    channel.to_ascii_lowercase().starts_with(&TEAM_CHANNEL_PREFIX.to_ascii_lowercase())
}

/// Puts `character` in its team's channel (`None`: out of any), joining and parting it on its
/// chat connection. Called when the team changes and when the character's chat logs in.
pub fn set_team(character: u32, team: Option<u32>) {
    let new = team.map(|t| format!("{TEAM_CHANNEL_PREFIX}{t}"));
    let old = {
        let mut teams = TEAM_CHANNELS.lock().unwrap();
        let old = match &new {
            Some(c) => teams.insert(character, c.clone()),
            None => teams.remove(&character),
        };
        if old == new {
            return;
        }
        old
    };
    let nick = NICKS.lock().unwrap().get(&character).cloned();
    let mut lines = Vec::new();
    {
        let mut channels = CHANNELS.lock().unwrap();
        if let Some(old) = &old {
            if let Some(members) = channels.get_mut(&old.to_ascii_lowercase()) {
                members.remove(&character);
                if members.is_empty() {
                    channels.remove(&old.to_ascii_lowercase());
                }
            }
            lines.extend(nick.as_ref().map(|n| format!(":{n}!u@{character}.0.0 PART {old}")));
        }
        if let Some(new) = &new {
            channels.entry(new.to_ascii_lowercase()).or_default().insert(character);
            lines.extend(nick.as_ref().map(|n| format!(":{n}!u@{character}.0.0 JOIN {new}")));
        }
    }
    if let Some(tx) = CLIENTS.lock().unwrap().get(&character) {
        for line in lines {
            let _ = tx.try_send(line);
        }
    }
    debug!(character, ?old, ?new, "chat: team channel");
}

/// The chat connection of `old` is `new`'s (the account now plays `new`): its channels and nick
/// move to it (the game's `rejoin` at CharInPlay then sends their JOINs). Without this, chat typed
/// after a server restart went to the account's id: test commands answered nobody and the client
/// showed no channel (the user, 2026-10-30).
pub fn retarget(old: u32, new: u32) {
    let mut clients = CLIENTS.lock().unwrap();
    if clients.contains_key(&new) {
        return;
    }
    let Some(tx) = clients.remove(&old) else { return };
    clients.insert(new, tx);
    drop(clients);
    let mut nicks = NICKS.lock().unwrap();
    if let Some(nick) = nicks.remove(&old) {
        nicks.insert(new, nick);
    }
    drop(nicks);
    let old_team = TEAM_CHANNELS.lock().unwrap().remove(&old).map(|c| c.to_ascii_lowercase());
    for (channel, members) in CHANNELS.lock().unwrap().iter_mut() {
        if members.remove(&old) && Some(channel) != old_team.as_ref() {
            members.insert(new);
        }
    }
    set_team(new, crate::community::team_of(new));
    info!(old, new, "chat: connection moved to the character played");
}

/// Whether the character's client has logged in to chat (`PASS`).
pub fn connected(character: u32) -> bool {
    CLIENTS.lock().unwrap().contains_key(&character)
}

/// Sends the JOINs of a connected character's channels again (the default ones and its team's).
pub fn rejoin(character: u32) {
    let Some(nick) = NICKS.lock().unwrap().get(&character).cloned() else { return };
    let team = TEAM_CHANNELS.lock().unwrap().get(&character).cloned();
    if let Some(tx) = CLIENTS.lock().unwrap().get(&character) {
        for channel in DEFAULT_CHANNELS.iter().copied().chain(team.as_deref()) {
            let _ = tx.try_send(format!(":{nick}!u@{character}.0.0 JOIN {channel}"));
        }
    }
}

/// A private message ("/tell"): `target` is a nick or a character name (its name now: the nick
/// keeps the name it logged in with).
fn tell(from: u32, nick: &str, target: &str, text: &str) {
    let named = crate::sessions::character_named(target);
    let found = {
        let nicks = NICKS.lock().unwrap();
        // the character with that name, else the nick, else a nick's name part: the same one
        // every time, whatever the map's order
        let by = |m: &dyn Fn(u32, &str) -> bool| nicks.iter().filter(|(a, n)| m(**a, n)).min_by_key(|(a, _)| **a).map(|(a, n)| (*a, n.clone()));
        by(&|a, _| named == Some(a))
            .or_else(|| by(&|_, n| n.eq_ignore_ascii_case(target)))
            .or_else(|| by(&|_, n| n.rsplit_once('-').map_or(n, |(name, _)| name).eq_ignore_ascii_case(target)))
    };
    match found {
        Some((to, to_nick)) => {
            if let Some(tx) = CLIENTS.lock().unwrap().get(&to) {
                let _ = tx.try_send(format!(":{nick}!u@{from}.0.0 PRIVMSG {to_nick} :{text}"));
            }
        }
        None => {
            system(from, &format!("{target} is not online."));
        }
    }
}

/// A line from "Server" to one character (a tell: command answers, kick reasons).
pub fn system(character: u32, text: &str) {
    let text = text.replace(['\r', '\n'], " ");
    if let Some(c) = CAPTURES.lock().unwrap().get_mut(&character) {
        c.lines.push(text.clone());
    }
    let Some(nick) = NICKS.lock().unwrap().get(&character).cloned() else { return };
    let line = format!(":Server!u@{}.0.0 PRIVMSG {nick} :{text}", crate::game::SERVER_INSTANCE);
    if let Some(tx) = CLIENTS.lock().unwrap().get(&character) {
        let _ = tx.try_send(line);
    }
}

/// Server lines to a character while control interface commands run for it.
#[derive(Default)]
struct Capture {
    /// captures open (commands in flight)
    open: u32,
    lines: Vec<String>,
}

static CAPTURES: LazyLock<Mutex<HashMap<u32, Capture>>> = LazyLock::new(Default::default);

/// Starts keeping the server lines `system` sends to `character` (until `end_capture`).
pub fn capture(character: u32) {
    CAPTURES.lock().unwrap().entry(character).or_default().open += 1;
}

/// The lines kept since `capture`; with several captures open, each gets the lines so far.
pub fn end_capture(character: u32) -> Vec<String> {
    let mut captures = CAPTURES.lock().unwrap();
    let Some(c) = captures.get_mut(&character) else { return Vec::new() };
    c.open -= 1;
    if c.open == 0 { captures.remove(&character).map(|c| c.lines).unwrap_or_default() } else { c.lines.clone() }
}

/// Sends `line` to the other members of `channel`, if `from` is one of them.
fn relay(from: u32, channel: &str, line: &str) {
    let members: Vec<u32> = CHANNELS
        .lock()
        .unwrap()
        .get(&channel.to_ascii_lowercase())
        .filter(|m| m.contains(&from))
        .map(|m| m.iter().copied().filter(|a| *a != from).collect())
        .unwrap_or_default();
    let clients = CLIENTS.lock().unwrap();
    for a in members {
        if let Some(tx) = clients.get(&a) {
            let _ = tx.try_send(line.to_string());
        }
    }
}

async fn send(wr: &mut tokio::net::tcp::OwnedWriteHalf, line: &str) -> std::io::Result<()> {
    debug!(%line, "->");
    wr.write_all(format!("{line}\r\n").as_bytes()).await
}

/// Shows a vicinity ("Say") line from `sender` (character instance) to `account`.
pub fn vicinity(account: u32, sender: u32, sender_name: &str, mood: i32, text: &str) {
    let name: String = sender_name.chars().filter(|c| !c.is_whitespace()).collect();
    let text = text.replace(['\r', '\n'], " ");
    let line = format!(":{name}!u@{sender}.0.0 VICINITYCHAT {name} {mood} :{text}");
    if let Some(tx) = CLIENTS.lock().unwrap().get(&account) {
        let _ = tx.try_send(line);
    }
}

/// Sends a line from "Server" to everyone connected to chat (control interface broadcasts),
/// as a message in the default "Global" channel: the client doesn't show vicinity lines from a
/// sender that isn't in the playfield. The number of players reached.
pub fn broadcast(sender: u32, text: &str) -> u32 {
    let text = text.replace(['\r', '\n'], " ");
    let channel = DEFAULT_CHANNELS[0];
    let line = format!(":Server!u@{sender}.0.0 PRIVMSG {channel} :{text}");
    let clients = CLIENTS.lock().unwrap();
    for tx in clients.values() {
        let _ = tx.try_send(line.clone());
    }
    clients.len() as u32
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_client_compares_the_login_address() {
        let ip = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
        assert!(same_client(Some("198.51.100.7"), ip("198.51.100.7")));
        assert!(same_client(Some("198.51.100.7"), ip("::ffff:198.51.100.7")));
        assert!(!same_client(Some("198.51.100.7"), ip("198.51.100.8")));
        assert!(same_client(Some("2001:db8:1:2::5"), ip("2001:db8:1:2:aaaa::9")));
        assert!(!same_client(Some("2001:db8:1:3::5"), ip("2001:db8:1:2::5")));
        // no login recorded: nothing to compare with
        assert!(same_client(None, ip("198.51.100.7")));
        assert!(!same_client(Some("garbage"), ip("198.51.100.7")));
    }

    #[tokio::test(start_paused = true)]
    async fn chat_cookies_are_bound_to_the_login_address_and_throttled() {
        crate::state::init_for_tests();
        let db = crate::state::db();
        let a = db.create_account("chat-cookie-owner", Some("password1"), 0).unwrap();
        db.record_login(a.id, "198.51.100.20").unwrap();
        let cookie = db.create_game_session(a.id, 60).unwrap();
        let home: std::net::IpAddr = "198.51.100.20".parse().unwrap();
        let other: std::net::IpAddr = "203.0.113.20".parse().unwrap();
        assert_eq!(chat_login(cookie, home, soon()).await, Some(a.id));
        // the right cookie from another address is refused, and counts as a failure
        assert_eq!(chat_login(cookie, other, soon()).await, None);
        // guesses lock the address out, after which even a valid cookie is refused
        let guesser: std::net::IpAddr = "203.0.113.21".parse().unwrap();
        db.record_login(a.id, "203.0.113.21").unwrap();
        for n in 0..10u32 {
            assert_eq!(chat_login(cookie.wrapping_add(n + 1).max(1), guesser, soon()).await, None);
        }
        assert_eq!(chat_login(cookie, guesser, soon()).await, None);
        // the usual reconnect: a stale cookie or two, then the current one, from the login address
        let b = db.create_account("chat-cookie-retry", Some("password1"), 0).unwrap();
        db.record_login(b.id, "198.51.100.30").unwrap();
        let fresh = db.create_game_session(b.id, 60).unwrap();
        let from: std::net::IpAddr = "198.51.100.30".parse().unwrap();
        for stale in [0, fresh.wrapping_add(1).max(1)] {
            assert_eq!(chat_login(stale, from, soon()).await, None);
        }
        assert_eq!(chat_login(fresh, from, soon()).await, Some(b.id));
        // an account with no recorded login address (none yet) isn't bound to one
        let c = db.create_account("chat-cookie-noip", Some("password1"), 0).unwrap();
        let cookie = db.create_game_session(c.id, 60).unwrap();
        assert_eq!(chat_login(cookie, "198.51.100.31".parse().unwrap(), soon()).await, Some(c.id));
    }

    /// A player whose address changed reconnects without restarting the client: once the
    /// territory (LoginFromCrash) or game port accepts the cookie from the new address, chat
    /// takes it from there too. Only that cookie, only from that address.
    /// A chat login's deadline in the tests (time is paused: a refusal returns at once).
    fn soon() -> tokio::time::Instant {
        tokio::time::Instant::now() + LOGIN_TIMEOUT
    }

    /// The client's chat reconnects from its new address a few seconds before the player
    /// answers "relocate" (LoginFromCrash): the login waits for the territory to accept the
    /// cookie from there, then goes through; with no reconnect it's refused at the deadline.
    #[tokio::test(start_paused = true)]
    async fn chat_waits_for_the_reconnect_from_a_new_address() {
        crate::state::init_for_tests();
        let db = crate::state::db();
        let a = db.create_account("chat-cookie-early", Some("password1"), 0).unwrap();
        db.record_login(a.id, "198.51.100.70").unwrap();
        let cookie = db.create_game_session(a.id, 60).unwrap();
        let moved: std::net::IpAddr = "203.0.113.70".parse().unwrap();
        let started = tokio::time::Instant::now();
        let login = tokio::spawn(chat_login(cookie, moved, soon()));
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        assert!(!login.is_finished(), "waits");
        // (another account's reconnect doesn't let it through)
        crate::sessions::cookie_accepted(a.id.wrapping_add(1), cookie, moved);
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        assert!(!login.is_finished());
        crate::sessions::cookie_accepted(a.id, cookie, moved);
        assert_eq!(login.await.unwrap(), Some(a.id));
        assert!(started.elapsed() < std::time::Duration::from_secs(4));
        // nobody reconnects from there: refused at the deadline, not before
        let b = db.create_account("chat-cookie-never", Some("password1"), 0).unwrap();
        db.record_login(b.id, "198.51.100.71").unwrap();
        let cb = db.create_game_session(b.id, 60).unwrap();
        let started = tokio::time::Instant::now();
        assert_eq!(chat_login(cb, "203.0.113.71".parse().unwrap(), soon()).await, None);
        assert!(started.elapsed() >= LOGIN_TIMEOUT);
        // an invalid cookie is refused at once
        let started = tokio::time::Instant::now();
        assert_eq!(chat_login(0, "203.0.113.72".parse().unwrap(), soon()).await, None);
        assert_eq!(started.elapsed(), std::time::Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn chat_follows_a_reconnect_from_a_new_address() {
        crate::state::init_for_tests();
        let db = crate::state::db();
        let a = db.create_account("chat-cookie-moved", Some("password1"), 0).unwrap();
        db.record_login(a.id, "198.51.100.60").unwrap();
        let cookie = db.create_game_session(a.id, 60).unwrap();
        let (home, moved, stranger): (std::net::IpAddr, std::net::IpAddr, std::net::IpAddr) =
            ("198.51.100.60".parse().unwrap(), "203.0.113.60".parse().unwrap(), "203.0.113.61".parse().unwrap());
        // before the reconnect: refused from the new address
        assert_eq!(chat_login(cookie, moved, soon()).await, None);
        // the territory accepted it from there (LoginFromCrash)
        crate::sessions::cookie_accepted(a.id, cookie, moved);
        assert_eq!(chat_login(cookie, moved, soon()).await, Some(a.id));
        // the login address still works, another address doesn't
        assert_eq!(chat_login(cookie, home, soon()).await, Some(a.id));
        assert_eq!(chat_login(cookie, stranger, soon()).await, None);
        // an address that only ever had another (stale) cookie accepted doesn't count
        let b = db.create_account("chat-cookie-stale", Some("password1"), 0).unwrap();
        db.record_login(b.id, "198.51.100.63").unwrap();
        let current = db.create_game_session(b.id, 60).unwrap();
        let elsewhere: std::net::IpAddr = "203.0.113.63".parse().unwrap();
        crate::sessions::cookie_accepted(b.id, current.wrapping_add(1).max(1), elsewhere);
        assert_eq!(chat_login(current, elsewhere, soon()).await, None);
        // IPv6: the accepted address's /64
        let v6 = db.create_account("chat-cookie-moved-v6", Some("password1"), 0).unwrap();
        db.record_login(v6.id, "198.51.100.62").unwrap();
        let c6 = db.create_game_session(v6.id, 60).unwrap();
        crate::sessions::cookie_accepted(v6.id, c6, "2001:db8:5:6::1".parse().unwrap());
        assert_eq!(chat_login(c6, "2001:db8:5:6:abcd::2".parse().unwrap(), soon()).await, Some(v6.id));
        assert_eq!(chat_login(c6, "2001:db8:5:7::1".parse().unwrap(), soon()).await, None);
    }

    #[test]
    fn nicks_are_one_plain_word() {
        for ok in ["Sparky-50001", "Fantastic-16780472", "O'Brick-7", "Zoë-12", "a"] {
            assert!(valid_nick(ok), "{ok:?}");
        }
        for bad in ["", "a b", "a\rb", "Server!u@1.0.0", "x:y", "#chan", "a,b", &"x".repeat(65)] {
            assert!(!valid_nick(bad), "{bad:?}");
        }
    }

    #[test]
    fn two_word_names_make_one_word_nicks() {
        assert_eq!(one_word("Grumpy Axe-9300001"), "Grumpy_Axe-9300001");
        assert_eq!(one_word("Sparky-50001"), "Sparky-50001");
        assert_eq!(one_word("a \t b"), "a_b");
        assert!(valid_nick(&one_word("Grumpy Axe-9300001")));
        // what is left after joining is still checked
        assert!(!valid_nick(&one_word("x y\u{7}z")));
        assert!(!valid_nick(&one_word("Server!u@1.0.0 x")));
    }

    #[test]
    fn messages_are_rate_limited() {
        let mut b = Budget::new();
        let sent = (0..100).filter(|_| b.take()).count();
        assert_eq!(sent, MESSAGE_BURST as usize, "a burst, then nothing until it refills");
        b.at -= std::time::Duration::from_secs(1);
        assert_eq!((0..100).filter(|_| b.take()).count(), MESSAGES_PER_SECOND as usize);
    }

    #[test]
    fn nicks_cant_pose_as_the_server_or_hide_text() {
        for ok in ["Ann-123", "Server_fan-123", "Bobby-1"] {
            assert!(valid_nick(ok), "{ok}");
        }
        for bad in ["Server", "server-5", "SERVER-9300001", "Bot", "bot-2", "lmo-1", "Ann\u{202e}-123", "Ann\u{200b}-1", "\u{feff}Ann-1"] {
            assert!(!valid_nick(bad), "{bad:?}");
        }
        assert_eq!(name_part("Ann-Marie-123"), "Ann-Marie");
        assert_eq!(name_part("plain"), "plain");
        // nobody online by that name: nobody else's
        assert!(!names_another(9_400_001, None, "Nobody_here-1"));
    }

    #[test]
    fn a_nick_belongs_to_one_character() {
        NICKS.lock().unwrap().insert(9_300_001, "Taken-9300001".into());
        assert!(nick_taken(9_300_002, "taken-9300001"));
        // the same character reconnecting, and other nicks, are fine
        assert!(!nick_taken(9_300_001, "Taken-9300001"));
        assert!(!nick_taken(9_300_002, "Other-9300002"));
        NICKS.lock().unwrap().remove(&9_300_001);
        assert!(!nick_taken(9_300_002, "Taken-9300001"));
    }

    #[test]
    fn tells_go_to_the_named_character_first() {
        NICKS.lock().unwrap().insert(9_200_002, "Tellme-9200002".into());
        NICKS.lock().unwrap().insert(9_200_001, "tellme-1".into());
        let (tx, mut rx) = mpsc::channel(MAX_QUEUED_LINES);
        CLIENTS.lock().unwrap().insert(9_200_001, tx);
        let (tx2, mut rx2) = mpsc::channel(MAX_QUEUED_LINES);
        CLIENTS.lock().unwrap().insert(9_200_002, tx2);
        // by name part, the lowest id wins every time (never whichever the map yields first)
        for _ in 0..3 {
            tell(9_200_003, "from-9200003", "tellme", "hi");
            assert!(rx.try_recv().is_ok());
            assert!(rx2.try_recv().is_err());
        }
        // an exact nick beats a name part
        tell(9_200_003, "from-9200003", "Tellme-9200002", "hi");
        assert!(rx2.try_recv().is_ok());
        for c in [9_200_001, 9_200_002] {
            CLIENTS.lock().unwrap().remove(&c);
            NICKS.lock().unwrap().remove(&c);
        }
    }

    #[test]
    fn joined_channels_are_capped_and_empty_ones_go() {
        let me = 9_100_001;
        for i in 0..MAX_JOINED {
            assert!(add_member(me, &format!("#cap-test-{i}")));
        }
        assert!(add_member(me, "#cap-test-0"), "one already joined");
        assert!(!add_member(me, "#cap-test-new"));
        assert!(!CHANNELS.lock().unwrap().contains_key("#cap-test-new"));
        part(me, "#CAP-TEST-0");
        assert!(!CHANNELS.lock().unwrap().contains_key("#cap-test-0"));
        assert!(add_member(me, "#cap-test-new"));
        for i in 1..MAX_JOINED {
            part(me, &format!("#cap-test-{i}"));
        }
        part(me, "#cap-test-new");
    }

    /// Channels work as before for clients that read: lines reach the other members, and a
    /// channel stays while anyone is left in it.
    #[test]
    fn channel_lines_still_reach_members() {
        let (a, b) = (9_100_101, 9_100_102);
        let (ta, mut ra) = mpsc::channel(MAX_QUEUED_LINES);
        let (tb, mut rb) = mpsc::channel(MAX_QUEUED_LINES);
        CLIENTS.lock().unwrap().insert(a, ta);
        CLIENTS.lock().unwrap().insert(b, tb);
        assert!(add_member(a, "#Relay-Test") && add_member(b, "#relay-test"));
        for i in 0..MAX_QUEUED_LINES {
            relay(a, "#relay-test", &format!("line {i}"));
        }
        assert_eq!(rb.try_recv().unwrap(), "line 0");
        assert!(ra.try_recv().is_err(), "not echoed to the sender");
        part(a, "#relay-test");
        assert!(CHANNELS.lock().unwrap().contains_key("#relay-test"), "b is still in it");
        part(b, "#relay-test");
        assert!(!CHANNELS.lock().unwrap().contains_key("#relay-test"));
        for c in [a, b] {
            CLIENTS.lock().unwrap().remove(&c);
        }
    }

    #[test]
    fn a_client_that_doesnt_read_gets_no_more_than_its_queue() {
        let (tx, _rx) = mpsc::channel::<String>(MAX_QUEUED_LINES);
        let sent = (0..MAX_QUEUED_LINES + 10).filter(|i| tx.try_send(i.to_string()).is_ok()).count();
        assert_eq!(sent, MAX_QUEUED_LINES);
    }

    #[test]
    fn a_chat_that_connected_first_follows_the_game_login() {
        // after a server restart the chat connected as the account (9_000_001), then the game
        // logged in its character 9_000_002: the rejoin at CharInPlay reaches its connection
        let (tx, mut rx) = mpsc::channel(MAX_QUEUED_LINES);
        CLIENTS.lock().unwrap().insert(9_000_001, tx);
        NICKS.lock().unwrap().insert(9_000_001, "host-0".into());
        CHANNELS.lock().unwrap().entry("#chatgroup_general_d1_1".into()).or_default().insert(9_000_001);
        crate::sessions::set_character(9_000_001, 9_000_002);
        assert!(!CLIENTS.lock().unwrap().contains_key(&9_000_001));
        assert!(CHANNELS.lock().unwrap()["#chatgroup_general_d1_1"].contains(&9_000_002));
        rejoin(9_000_002);
        assert_eq!(rx.try_recv().unwrap(), ":host-0!u@9000002.0.0 JOIN #ChatGroup_General_D1_1");
        // a later login of the same character changes nothing
        crate::sessions::set_character(9_000_001, 9_000_002);
        assert!(CLIENTS.lock().unwrap().contains_key(&9_000_002));
    }

    #[test]
    fn capture_keeps_server_lines_while_open() {
        // (no chat connection: the lines are kept all the same)
        let ch = 0xC0FFEE;
        system(ch, "before");
        capture(ch);
        system(ch, "one");
        capture(ch);
        system(ch, "two");
        assert_eq!(end_capture(ch), ["one", "two"]);
        system(ch, "three");
        assert_eq!(end_capture(ch), ["one", "two", "three"]);
        system(ch, "after");
        assert!(end_capture(ch).is_empty());
        assert!(!CAPTURES.lock().unwrap().contains_key(&ch));
    }
}
