//! Library descriptions: small edits saved next to the export, which stays as imported.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use rooftop::config::Config;
use rooftop::model::{ChatExport, LibraryItem};
use rooftop::server::{self, ServerOptions};
use rooftop::state::AppState;
use rooftop::store::{ExportRecord, Paths};
use serde_json::{Value, json};
use tower::ServiceExt;

#[tokio::test]
async fn descriptions_survive_a_restart_and_leave_the_export_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf());
    let item = |id: &str| -> LibraryItem {
        serde_json::from_value(
            json!({"id": id, "kind": "sticker", "available": true, "uses": [], "senders": {}, "description": "imported"}),
        )
        .unwrap()
    };
    let export = ChatExport { title: "Ann".into(), library: vec![item("st_1"), item("st_2"), item("st_3")], ..Default::default() };
    let rec = ExportRecord::new("fp".into(), export);
    paths.save_export(&rec).unwrap();
    let file = paths.export_dir(&rec.id).join("export.json");
    let imported = std::fs::read(&file).unwrap();

    let state = AppState::new(paths.clone(), paths.load().unwrap(), Config::default());
    let app = server::router(state, ServerOptions::default());
    let patch = async |item: &str, body: Value| {
        let req = Request::patch(format!("/api/exports/{}/library/{item}", rec.id)).header(header::CONTENT_TYPE, "application/json");
        app.clone().oneshot(req.body(Body::from(body.to_string())).unwrap()).await.unwrap().status()
    };
    assert_eq!(patch("st_1", json!({"description": "  a cat \n waves "})).await, StatusCode::OK);
    assert_eq!(patch("st_2", json!({"description": ""})).await, StatusCode::OK);
    assert_eq!(patch("st_9", json!({"description": "x"})).await, StatusCode::BAD_REQUEST);

    let library = &paths.load().unwrap().exports[&rec.id].export.library;
    let descriptions: Vec<Option<&str>> = library.iter().map(|i| i.description.as_deref()).collect();
    assert_eq!(descriptions, [Some("a cat waves"), None, Some("imported")]);
    assert_eq!(std::fs::read(&file).unwrap(), imported, "the export itself isn't rewritten");
}
