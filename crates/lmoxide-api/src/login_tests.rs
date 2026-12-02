//! The login lockout through the whole router: wrong passwords lock the address with the
//! account, not the account for everyone.

use std::net::SocketAddr;

use axum::{
    body::Body,
    extract::ConnectInfo,
    http::{Request, StatusCode},
};
use serde_json::json;
use tower::ServiceExt;

use crate::discord_tests::Api;

async fn login(api: &Api, from: [u8; 4], username: &str, password: &str) -> StatusCode {
    let body = json!({"username": username, "password": password}).to_string();
    let mut req = Request::builder().method("POST").uri("/v1/auth/login").header("content-type", "application/json").body(Body::from(body)).unwrap();
    req.extensions_mut().insert(ConnectInfo(SocketAddr::from((from, 1234))));
    api.app.clone().oneshot(req).await.unwrap().status()
}

#[tokio::test]
async fn wrong_passwords_lock_the_address_with_the_account() {
    let api = Api::new(&[]);
    api.db.create_account("victim", Some("password1"), 0).unwrap();
    for _ in 0..10 {
        assert_eq!(login(&api, [198, 51, 100, 1], "victim", "wrong-password").await, StatusCode::UNAUTHORIZED);
    }
    assert_eq!(login(&api, [198, 51, 100, 1], "victim", "password1").await, StatusCode::TOO_MANY_REQUESTS);
    // the owner, elsewhere, still logs in
    assert_eq!(login(&api, [198, 51, 100, 2], "victim", "password1").await, StatusCode::OK);
}

#[tokio::test]
async fn unknown_and_invalid_names_count_against_the_address_only() {
    let api = Api::new(&[]);
    api.db.create_account("someone", Some("password1"), 0).unwrap();
    assert_eq!(login(&api, [198, 51, 100, 3], &"x".repeat(5000), "password1").await, StatusCode::UNAUTHORIZED);
    for _ in 0..9 {
        assert_eq!(login(&api, [198, 51, 100, 3], "nobody-here", "password1").await, StatusCode::UNAUTHORIZED);
    }
    assert_eq!(login(&api, [198, 51, 100, 3], "someone", "password1").await, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(login(&api, [198, 51, 100, 4], "someone", "password1").await, StatusCode::OK);
}

/// The usual case is untouched: a few typos, then the right password logs in, from the same
/// address, and the address's typos for the account are forgiven.
#[tokio::test]
async fn typos_then_the_right_password_log_in() {
    let api = Api::new(&[]);
    api.db.create_account("typist", Some("password1"), 0).unwrap();
    for _ in 0..3 {
        assert_eq!(login(&api, [198, 51, 100, 10], "typist", "pasword1").await, StatusCode::UNAUTHORIZED);
    }
    assert_eq!(login(&api, [198, 51, 100, 10], "TYPIST", "password1").await, StatusCode::OK);
    // forgiven: another 6 typos (9 for the address) still get an answer, not a lockout
    for _ in 0..6 {
        assert_eq!(login(&api, [198, 51, 100, 10], "typist", "pasword1").await, StatusCode::UNAUTHORIZED);
    }
    assert_eq!(login(&api, [198, 51, 100, 10], "typist", "password1").await, StatusCode::OK);
}
