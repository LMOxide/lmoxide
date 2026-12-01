//! The survey, editor and content pass-throughs: a path can't leave its area of the control
//! interface.

use axum::http::StatusCode;
use lmoxide_db::Scope;

use crate::discord_tests::Api;

#[tokio::test]
async fn dot_segments_are_refused_before_the_game_server() {
    // nothing listens on port 9: a path that gets through is "unreachable" (502)
    let token = "t".repeat(32);
    let api = Api::new(&[
        "--control-url",
        "http://127.0.0.1:9",
        "--control-token",
        &token,
    ]);
    let (_, admin) = api.db.create_api_key("admin", Scope::Admin).unwrap();
    for path in [
        "/v1/editor/%2e%2e/players/1/command",
        "/v1/editor/.%2E/maintenance",
        "/v1/survey/a/%2E%2E/%2e%2e/broadcast",
        "/v1/content/%2e%2e/maintenance",
        "/v1/editor/a%5c..%5cb",
    ] {
        let (s, e) = api.call("POST", path, Some(&admin), None).await;
        assert_eq!(
            (s, &e["error"]["code"]),
            (StatusCode::BAD_REQUEST, &serde_json::json!("bad_path")),
            "{path}"
        );
    }
    let (s, _) = api
        .call("GET", "/v1/editor/records?kind=spawn", Some(&admin), None)
        .await;
    assert_eq!(s, StatusCode::BAD_GATEWAY);
}
