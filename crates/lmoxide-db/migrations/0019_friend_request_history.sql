-- Friend requests asked lately, by pair, kept after a request is withdrawn or turned down: the
-- Discord bot doesn't DM a target about the same requester again within a day, and an account
-- asks only so many new accounts an hour (account_friends.rs). Rows older than a day are
-- deleted as new requests come.
CREATE TABLE friend_request_history (
    requester     INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    target        INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    requested_at  INTEGER NOT NULL,
    -- when the bot last DMed the target about it
    notified_at   INTEGER,
    PRIMARY KEY (requester, target)
);
CREATE INDEX friend_request_history_requested ON friend_request_history(requester, requested_at);
