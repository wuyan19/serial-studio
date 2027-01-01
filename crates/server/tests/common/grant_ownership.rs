use super::mcp_client::*;
use serde_json::{json, Value};
use ss_server::{
    access::{AccessConfig, AccessScope, AccessTarget},
    AppState,
};

pub async fn check(mut state: AppState, auth: bool) {
    state.access = Default::default();
    state
        .access
        .configure(AccessConfig {
            enabled: true,
            allow_http: true,
            scope: AccessScope::Selected,
            targets: vec![AccessTarget::Serial {
                id: "unrelated".into(),
            }],
            ..Default::default()
        })
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    // Exercise the secure listener middleware over an isolated loopback fixture.
    let router = ss_server::mark_secure(ss_server::create_router(state.clone()))
        .into_make_service_with_connect_info::<std::net::SocketAddr>();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let grant = || {
        format!(
            "Bearer {}",
            state
                .access
                .verify(&state.access.status().code.unwrap(), addr.ip(), true)
                .unwrap()
        )
    };
    let x = grant();
    let y = grant();
    let a = session_id_of(&initialize(addr).await.1);
    let b = session_id_of(&initialize(addr).await.1);
    let invoke = |session: &String, grant: &String, name: &'static str, args: Value| {
        let session = session.clone();
        let grant = grant.clone();
        async move {
            let msg = json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":name,"arguments":args}});
            let body = post_mcp(
                addr,
                &[("Mcp-Session-Id", &session), ("Authorization", &grant)],
                &msg.to_string(),
            )
            .await
            .2;
            let result = first_message(&body);
            serde_json::from_str::<Value>(result["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap()
        }
    };
    let (run, status, args, pending) = if auth {
        (
            "auth_run",
            "auth_status",
            json!({"port":"device::shell","action":"sudo_check"}),
            "approval_required",
        )
    } else {
        (
            "credential_request",
            "credential_status",
            json!({"port":"MOCK"}),
            "pending",
        )
    };
    let mut spoof = args.clone();
    spoof["token"] = json!(b);
    assert_eq!(invoke(&a, &x, run, spoof).await["status"], "invalid_action");
    assert_eq!(
        invoke(&a, &"Bearer invalid".to_owned(), run, args.clone()).await["status"],
        "denied"
    );
    assert!(ss_server::auth::pending(&state).is_empty());
    let reply = invoke(&a, &x, run, args).await;
    assert_eq!(reply["status"], pending, "{reply}");
    let query = json!({"request_id":reply["request_id"]});
    for (h, g) in [(&a, &y), (&b, &x)] {
        assert_eq!(
            invoke(h, g, status, query.clone()).await["status"],
            "not_found"
        );
        if !auth {
            assert_eq!(
                invoke(h, g, "credential_cancel", query.clone()).await["status"],
                "not_found"
            );
        }
    }
    assert_eq!(invoke(&a, &x, status, query).await["status"], pending);
    assert!(request_mcp("DELETE", addr, &[("Mcp-Session-Id", &a)], "")
        .await
        .0
        .contains("202"));
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while !ss_server::auth::pending(&state).is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    server.abort();
}
