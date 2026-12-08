//! Universe agent: the first server the client talks to. Checks the account's password and
//! redirects the client to the territory manager with a login cookie.
//!
//! The password arrives encrypted against the server's login key (see
//! `lmoxide_net::login`): clients must be patched with this server's public key (the patch
//! server does it), otherwise the answer can't be decrypted and the login fails.

use std::sync::Arc;

// `UniverseAgent` methods are numbered by declaration order rather than hashed.
use lmoxide_net::{
    Endpoint, Reader, Writer,
    login::LoginStatus,
    methods::{universe_agent as agent, universe_interface as interface},
    types::Id32,
};
use tracing::{error, info, warn};

use crate::{Config, conn::Conn, security, state};

/// Account type in the client's `ID32` scheme (from lmo-redux's captured values).
const PLAYER_ID_TYPE: u32 = 0x2712;

/// How long a login cookie stays valid (reconnects after a crash reuse it).
const SESSION_TTL: i64 = 24 * 3600;

/// A universe agent connection on the universe port of game mode `mode`: logins through it are
/// for that mode (territory.rs lists that mode's characters).
pub async fn handle(mut conn: Conn, cfg: Arc<Config>, mode: crate::instance::Mode) -> anyhow::Result<()> {
    conn.local = Endpoint::UniverseAgent;
    let mut username = String::new();
    let mut challenge = String::new();
    while let Some(rpc) = conn.recv().await? {
        let mut r = Reader::new(&rpc.args);
        match (rpc.target(), rpc.method()) {
            (Some(Endpoint::UniverseAgent), agent::INITIATE_AUTHENTICATION) => {
                username = r.string()?;
                let game_id = r.u32()?;
                info!(username = crate::conn::text_head(&username), len = username.len(), game_id, "InitiateAuthentication");
                challenge = (0..16).map(|_| format!("{:02x}", rand::random::<u8>())).collect();
                let args = Writer::new().string(&challenge).finish();
                conn.send(Endpoint::UniverseInterface, interface::CHALLENGE, args).await?;
            }
            (Some(Endpoint::UniverseAgent), agent::ANSWER_CHALLENGE) => {
                let answer = r.string()?;
                if challenge.is_empty() {
                    anyhow::bail!("AnswerChallenge before InitiateAuthentication");
                }
                let result = authenticate_off_runtime(&cfg, conn.peer.ip(), &username, &challenge, &answer).await.and_then(|(account, gm_level)| {
                    // the world editor's mode is for editors only
                    let needed = if mode.rules().editor { cfg.world_editor_gm_level } else { cfg.play_gm_level };
                    if gm_level.max(cfg.default_gm_level) < needed {
                        warn!(username = crate::conn::text_head(&username), mode = mode.id(), "login refused: this game mode needs GM level {needed}");
                        return Err(LoginStatus::AuthFailure);
                    }
                    Ok((account, gm_level))
                });
                challenge.clear();
                match result {
                    Ok((account, gm_level)) => {
                        let player = Id32::new(PLAYER_ID_TYPE, account);
                        let cookie = state::db().create_game_session_in(account, SESSION_TTL, mode.id())?;
                        info!(%username, account, gm_level, mode = mode.id(), "login accepted");
                        // The client handler (0xb4b580) treats nAuthStatus 1 as authenticated,
                        // reports any non-zero eReason as a login problem, and asserts that our
                        // caller instance equals the player instance and the cookie isn't 0.
                        let args = player
                            .write(Writer::new().i32(1))
                            .string(&cfg.public_addr(cfg.territory_port))
                            .u32(cookie)
                            .u32(LoginStatus::Ok as u32)
                            .finish();
                        conn.send_as(Some(account), Endpoint::UniverseInterface, interface::ACK_AUTHENTICATE, args)
                            .await?;
                        conn.authenticated = true;
                    }
                    Err(status) => {
                        warn!(username = crate::conn::text_head(&username), ?status, "login refused");
                        let args = Id32::new(0, 0).write(Writer::new().i32(0)).string("").u32(0).u32(status as u32).finish();
                        conn.send(Endpoint::UniverseInterface, interface::ACK_AUTHENTICATE, args).await?;
                    }
                }
            }
            (Some(Endpoint::UniverseAgent), agent::MERGE_SUBSCRIPTION) => {
                warn!("MergeSubscription not supported");
                let args = Writer::new().i32(0).finish();
                conn.send(Endpoint::UniverseInterface, interface::ACK_SUBSCRIPTION_MERGE, args).await?;
            }
            (Some(Endpoint::UniverseAgent), agent::CLIENT_DISCONNECTED) => {}
            _ => warn!(len = rpc.args.len(), args = %crate::conn::hex_head(&rpc.args), "unhandled"),
        }
    }
    Ok(())
}

/// The lockout keys of a login attempt from `ip` as `username`: the address, the address with
/// the account, and the account from everywhere.
struct LoginKeys {
    ip: String,
    pair: String,
    user: String,
}

impl LoginKeys {
    fn new(ip: std::net::IpAddr, username: &str) -> Self {
        let name = username.to_ascii_lowercase();
        let ip = crate::security::ip_key(ip);
        LoginKeys { pair: format!("user:{}:{name}", &ip[3..]), ip, user: format!("user:{name}") }
    }

    /// Whether this attempt may go on: the address and the pair under the usual limit, the
    /// account under its much higher one, so others can't lock a player out.
    fn allowed(&self) -> bool {
        security::allowed(&self.ip) && security::allowed(&self.pair) && security::allowed_n(&self.user, security::MAX_ACCOUNT_FAILURES)
    }

    /// A failure that says nothing about the account's password (an answer that doesn't
    /// decrypt or match, an unknown account): the address only.
    fn failed(&self) {
        security::failed(&self.ip);
    }

    /// A wrong password for a real account: also the account, from this address and overall.
    fn wrong_password(&self) {
        security::failed(&self.ip);
        security::failed(&self.pair);
        security::failed(&self.user);
    }

    /// A good password: this address's failures for the account are forgiven. The address's
    /// own count and the account's overall count expire on their own, so logging in to an
    /// account of one's own doesn't reset guessing at others.
    fn succeeded(&self) {
        security::succeeded(&self.pair);
    }
}

/// Checks a login; the account id and GM level, or why it was refused.
/// Password checks (Argon2) running at once, at most: each takes tens of ms of CPU and ~19 MiB.
const PASSWORD_CHECKS: usize = 4;
/// How long a login waits for a free password check before it's refused.
const PASSWORD_CHECK_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// [`authenticate`] on a blocking thread, at most [`PASSWORD_CHECKS`] at once: Argon2 on the
/// runtime's workers stalled the game for everyone under a flood of logins.
async fn authenticate_off_runtime(cfg: &Arc<Config>, ip: std::net::IpAddr, username: &str, challenge: &str, answer: &str) -> Result<(u32, u32), LoginStatus> {
    static CHECKS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(PASSWORD_CHECKS);
    let Ok(Ok(_permit)) = tokio::time::timeout(PASSWORD_CHECK_WAIT, CHECKS.acquire()).await else {
        warn!("login refused: too many logins at once");
        return Err(LoginStatus::SystemError);
    };
    let (cfg, username, challenge, answer) = (cfg.clone(), username.to_string(), challenge.to_string(), answer.to_string());
    // (its log lines stay in the connection's span)
    let span = tracing::Span::current();
    tokio::task::spawn_blocking(move || span.in_scope(|| authenticate(&cfg, ip, &username, &challenge, &answer))).await.unwrap_or(Err(LoginStatus::SystemError))
}

fn authenticate(cfg: &Config, ip: std::net::IpAddr, username: &str, challenge: &str, answer: &str) -> Result<(u32, u32), LoginStatus> {
    let keys = LoginKeys::new(ip, username);
    if !security::allowed(&keys.ip) {
        warn!("too many failed logins from this address, try again later");
        return Err(LoginStatus::AuthFailure);
    }
    // a name no account can have: the address only (and no lockout entry per name sent)
    if lmoxide_db::validate_username(username).is_err() {
        warn!(len = username.len(), "login failed: not a valid username");
        keys.failed();
        return Err(LoginStatus::AuthFailure);
    }
    if !keys.allowed() {
        warn!(%username, "too many failed logins, try again later");
        return Err(LoginStatus::AuthFailure);
    }
    let fail = |why: &str| {
        warn!(%username, "login failed: {why}");
        keys.failed();
        LoginStatus::AuthFailure
    };
    let decrypted = match state::login_key().decrypt_answer(answer) {
        Ok(a) => a,
        Err(e) => {
            return Err(fail(&format!(
                "{e}; is the client patched with this server's login key? (lmoxide-server login-key)"
            )));
        }
    };
    if decrypted.challenge != challenge || !decrypted.username.eq_ignore_ascii_case(username) {
        return Err(fail("answer doesn't match the challenge"));
    }
    let password = decrypted.password;
    let db = state::db();
    let internal = |e: lmoxide_db::Error| {
        error!("database: login: {e}");
        LoginStatus::SystemError
    };
    let account = match db.account_by_name(username).map_err(internal)? {
        Some(a) if a.has_password => {
            if !db.verify_password(a.id, &password).map_err(internal)? {
                keys.wrong_password();
                warn!(%username, "login failed: wrong password");
                return Err(LoginStatus::AuthFailure);
            }
            a
        }
        // accounts created without a password: the first login sets it
        Some(a) if cfg.auto_register => {
            db.set_password(a.id, Some(&password)).map_err(|e| fail(&e.to_string()))?;
            db.audit_account("login", "set-first-password", &a, None).map_err(internal)?;
            a
        }
        Some(_) => {
            lmoxide_db::burn_password_check(&password);
            return Err(fail("the account has no password yet (lmoxide-server account passwd)"));
        }
        None if cfg.auto_register => {
            let a = db.create_account(username, Some(&password), 0).map_err(|e| fail(&e.to_string()))?;
            db.audit_account("login", "auto-register", &a, None).map_err(internal)?;
            info!(%username, account = a.id, "account registered on first login");
            a
        }
        None => {
            lmoxide_db::burn_password_check(&password);
            return Err(fail("no such account"));
        }
    };
    keys.succeeded();
    if let Some(ban) = account.active_ban() {
        warn!(%username, ?ban, "banned account");
        return Err(LoginStatus::Banned);
    }
    let gm_level = account.gm_level.max(cfg.default_gm_level);
    if state::maintenance().is_some() && gm_level == 0 {
        return Err(LoginStatus::MaintenanceMode);
    }
    db.record_login(account.id, &ip.to_string()).map_err(internal)?;
    Ok((account.id, gm_level))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> std::net::IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn junk_answers_count_against_the_address_only() {
        let a = LoginKeys::new(ip("198.51.100.30"), "lockout-junk");
        for _ in 0..20 {
            a.failed();
        }
        assert!(!a.allowed());
        // the account still logs in from elsewhere
        assert!(LoginKeys::new(ip("198.51.100.31"), "lockout-junk").allowed());
    }

    #[test]
    fn wrong_passwords_lock_the_pair_then_the_account() {
        let a = LoginKeys::new(ip("198.51.100.40"), "Lockout-Pw");
        for _ in 0..10 {
            a.wrong_password();
        }
        assert!(!security::allowed(&a.pair));
        assert!(LoginKeys::new(ip("198.51.100.41"), "lockout-pw").allowed());
        // from many addresses: the account's own ceiling
        for n in 0..security::MAX_ACCOUNT_FAILURES as u8 {
            LoginKeys::new(std::net::IpAddr::from([203, 0, 113, n]), "lockout-pw").wrong_password();
        }
        assert!(!LoginKeys::new(ip("198.51.100.42"), "lockout-pw").allowed());
    }

    #[test]
    fn a_login_doesnt_forgive_the_address() {
        let k = LoginKeys::new(ip("198.51.100.50"), "lockout-own");
        for _ in 0..9 {
            k.failed();
        }
        k.succeeded();
        k.failed();
        assert!(!security::allowed(&k.ip));
    }
}
