use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::http::{HeaderMap, StatusCode, Uri};
use axum::routing::{get, post};
use axum::{Json, Router, extract::Path};
use qb_schema::{Actor, CreateHypothesisRequest, Hypothesis, HypothesisStatus};
use qb_store::Store;
use serde_json::{Value, json};

struct Workspace(PathBuf);

impl Workspace {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = env::temp_dir().join(format!(
            "qb-hypothesis-cli-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&path).unwrap();
        let workspace = Self(path.canonicalize().unwrap());
        fs::write(
            workspace.0.join("quant-bench.toml"),
            "[workspace]\nname = 'Test'\n[storage]\nstate_dir = 'state'\n",
        )
        .unwrap();
        workspace
    }

    fn store(&self) -> Store {
        Store::open(&self.0.join("state")).unwrap()
    }

    fn point_at(&self, port: u16) {
        let state = self.0.join("state");
        fs::create_dir_all(&state).unwrap();
        fs::write(state.join("daemon.json"), json!({"port": port}).to_string()).unwrap();
    }

    fn qb(&self, args: &[&str]) -> Command {
        let mut child = Command::new(env!("CARGO_BIN_EXE_qb"));
        child
            .env_clear()
            .env("PATH", env::var_os("PATH").unwrap())
            .env("HOME", &self.0)
            .env("CFFIXED_USER_HOME", &self.0)
            .env("QB_REGISTRY", self.0.join("registry.toml"))
            .env("QB_READ_CACHE_DIR", self.0.join("reads"))
            .env("QB_TRUSTED_WORKSPACES", self.0.join("trust.json"))
            .current_dir(&self.0)
            .stdin(Stdio::null())
            .arg("hypothesis")
            .args(args);
        child
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn create(store: &Store, id: &str, title: &str) -> Hypothesis {
    store
        .create_hypothesis(
            CreateHypothesisRequest {
                id: Some(id.into()),
                title: title.into(),
                statement: "Test statement".into(),
                family: None,
                created_by: None,
            },
            Actor::Human,
        )
        .unwrap()
}

fn stdout(output: Output) -> String {
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn check_error(output: &Output, expected: &str) {
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(expected), "{stderr}");
}

#[test]
fn offline_lists_and_grants_using_the_workspace_store() {
    let workspace = Workspace::new();
    let store = workspace.store();
    let current = create(&store, "h1", "Short-term reversal");
    create(&store, "old", "Archived research");
    let archived = store.archive_hypothesis("old").unwrap();
    assert_eq!(archived.status, HypothesisStatus::Archived);

    let locked = workspace.qb(&["list"]).output().unwrap();
    check_error(&locked, "is in use by another Orrery process");
    drop(store);

    let listing = stdout(
        workspace
            .qb(&["list", "--workspace", "."])
            .output()
            .unwrap(),
    );
    assert!(
        listing.contains("h1\tdraft\t0/1\tShort-term reversal"),
        "{listing}"
    );
    assert!(
        listing.contains("old\tarchived\t0/1\tArchived research"),
        "{listing}"
    );
    let raw = workspace.qb(&["list", "--json"]).output().unwrap();
    let listed: Vec<Value> = serde_json::from_str(&stdout(raw)).unwrap();
    assert_eq!(listed.len(), 2);
    for hypothesis in [current, archived] {
        assert!(listed.contains(&serde_json::to_value(hypothesis).unwrap()));
    }

    let grant = workspace
        .qb(&[
            "grant-oos",
            "h1",
            "--reason",
            "approved",
            "--yes",
            "--workspace",
            ".",
        ])
        .output()
        .unwrap();
    assert!(stdout(grant).contains("Short-term reversal (h1)\n额度 1 → 2"));
    let detail = workspace.store().hypothesis_detail("h1").unwrap();
    assert_eq!(detail.hypothesis.oos_budget, 2);
    assert_eq!(detail.oos_grants.len(), 1);
    let grant = &detail.oos_grants[0];
    assert_eq!(grant.delta, 1);
    assert_eq!(grant.reason, "approved");
    assert_eq!(grant.granted_by, "cli");
}

#[test]
fn invalid_or_unconfirmed_grants_leave_the_budget_and_ledger_unchanged() {
    let workspace = Workspace::new();
    create(&workspace.store(), "h1", "Short-term reversal");
    for (options, expected) in [
        (
            &["--reason", "approved", "--delta", "0", "--yes"][..],
            "delta must be positive",
        ),
        (
            &["--reason", " \t\n ", "--yes"][..],
            "reason must be nonempty",
        ),
        (&["--yes"][..], "--reason"),
        (
            &[
                "--reason",
                "approved",
                "--delta",
                "18446744073709551615",
                "--yes",
            ][..],
            "exceed SQLite's integer range",
        ),
        (
            &[
                "--reason",
                "approved",
                "--delta",
                "9223372036854775807",
                "--yes",
            ][..],
            "exceed SQLite's integer range",
        ),
    ] {
        let denied = workspace
            .qb(&["grant-oos", "h1"])
            .args(options)
            .output()
            .unwrap();
        check_error(&denied, expected);
    }

    let denied = workspace
        .qb(&["grant-oos", "h1", "--reason", "approved"])
        .output()
        .unwrap();
    check_error(&denied, "terminal confirmation or --yes");
    assert!(
        String::from_utf8(denied.stdout)
            .unwrap()
            .contains("Short-term reversal (h1)\n额度 1 → 2")
    );
    let detail = workspace.store().hypothesis_detail("h1").unwrap();
    assert_eq!(detail.hypothesis.oos_budget, 1);
    assert!(detail.oos_grants.is_empty());
}

#[tokio::test]
async fn running_engine_receives_only_the_confirmed_human_request() {
    let workspace = Workspace::new();
    let other = Workspace::new();
    let id = "path/子?#%2F";
    let hypothesis = create(&workspace.store(), id, "HTTP research");
    let other_hypothesis = create(&other.store(), "other", "Other workspace");
    let engine_root = workspace.0.clone();
    let listings = Arc::new(AtomicUsize::new(0));
    let grants = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route("/api/v1/workspace", get(move |headers: HeaderMap| async move {
            assert!(!headers.contains_key("x-qb-actor"));
            Json(json!({"root_dir": engine_root}))
        }))
        .route("/api/v1/hypotheses", get({
            let listings = listings.clone();
            let hypothesis = hypothesis.clone();
            move |headers: HeaderMap| async move {
                assert!(!headers.contains_key("x-qb-actor"));
                if listings.fetch_add(1, Ordering::Relaxed) == 4 {
                    return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error": "list unavailable"})));
                }
                (StatusCode::OK, Json(json!([hypothesis])))
            }
        }))
        .route("/api/v1/hypotheses/{id}/oos-grants", post({
            let grants = grants.clone();
            move |Path(received_id): Path<String>, uri: Uri, headers: HeaderMap, Json(body): Json<Value>| async move {
                assert_eq!(received_id, id);
                assert_eq!(uri.path(), "/api/v1/hypotheses/path%2F%E5%AD%90%3F%23%252F/oos-grants");
                assert!(uri.query().is_none());
                assert!(!headers.contains_key("x-qb-actor"));
                assert_eq!(headers["content-type"], "application/json");
                assert_eq!(body, json!({"delta": 2, "reason": "boundary reviewed", "granted_by": "cli"}));
                if grants.fetch_add(1, Ordering::Relaxed) == 0 {
                    return (StatusCode::CONFLICT, Json(json!({"error": "grant rejected"})));
                }
                (StatusCode::CREATED, Json(json!({
                    "id": "grant_1", "hypothesis_id": id, "delta": 2, "reason": "boundary reviewed",
                    "granted_by": "cli", "created_at": "2026-01-01T00:00:00Z", "new_budget": 3,
                })))
            }
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    workspace.point_at(port);
    other.point_at(port);

    let run = |workspace: &Workspace, args: &[&str]| {
        tokio::process::Command::from(workspace.qb(args))
            .kill_on_drop(true)
            .output()
    };
    let mismatched = run(&other, &["list", "--json"]).await.unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&stdout(mismatched)).unwrap(),
        json!([other_hypothesis])
    );
    assert_eq!(listings.load(Ordering::Relaxed), 0);

    let listed = run(&workspace, &["list", "--json"]).await.unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&stdout(listed)).unwrap(),
        json!([hypothesis])
    );

    let declined = run(
        &workspace,
        &[
            "grant-oos",
            id,
            "--reason",
            "boundary reviewed",
            "--delta",
            "2",
        ],
    )
    .await
    .unwrap();
    check_error(&declined, "terminal confirmation or --yes");
    assert_eq!(grants.load(Ordering::Relaxed), 0);

    let args = [
        "grant-oos",
        id,
        "--reason",
        "boundary reviewed",
        "--delta",
        "2",
        "--yes",
    ];
    let rejected = run(&workspace, &args).await.unwrap();
    check_error(
        &rejected,
        "HTTP 409 Conflict from the local daemon: grant rejected",
    );
    let granted = run(&workspace, &args).await.unwrap();
    assert!(stdout(granted).contains("额度 1 → 3"));
    let unavailable = run(&workspace, &["list", "--json"]).await.unwrap();
    check_error(
        &unavailable,
        "HTTP 503 Service Unavailable from the local daemon: list unavailable",
    );
    assert!(unavailable.stdout.is_empty());

    assert_eq!(listings.load(Ordering::Relaxed), 5);
    assert_eq!(grants.load(Ordering::Relaxed), 2);
    let local = workspace.store().hypothesis_detail(id).unwrap();
    assert_eq!(local.hypothesis.oos_budget, 1);
    assert!(local.oos_grants.is_empty());
    server.abort();
}
