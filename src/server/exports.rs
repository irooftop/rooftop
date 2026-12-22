//! Imported exports: details, deletion and the media library's descriptions.

use super::{ApiError, ApiResult, S, bad};
use crate::media::{describe, frames};
use crate::state::AppState;
use crate::store::ExportRecord;
use crate::util::one_line;
use axum::Json;
use axum::extract::{Path, State};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;

pub(super) async fn get_export(State(st): S, Path(id): Path<String>) -> ApiResult {
    let rec = st.export(&id).await?;
    let mut v = rec.summary();
    // Without ffmpeg, GIFs and videos can be described only from a thumbnail.
    v["ffmpeg"] = json!(frames::ffmpeg().is_some());
    let dir = st.paths.export_files(&id);
    v["library_items"] = tokio::task::spawn_blocking(move || {
        let items: Vec<Value> = rec
            .export
            .library
            .iter()
            .map(|i| {
                let mut item = json!(i);
                item["describable"] = json!(describe::can_describe(&dir, i));
                item
            })
            .collect();
        json!(items)
    })
    .await?;
    Ok(Json(v))
}

pub(super) async fn delete_export(State(st): S, Path(id): Path<String>) -> ApiResult {
    let chats = st.db.write().await.remove_export(&st.paths, &id)?;
    Ok(Json(json!({"ok": true, "deleted_chats": chats})))
}

#[derive(Deserialize, Default)]
pub(super) struct DescribeReq {
    #[serde(default)]
    ids: Vec<String>,
    #[serde(default)]
    force: bool,
}

/// Changes library descriptions of an export (`None` clears one) and saves them.
async fn set_descriptions(st: &AppState, id: &str, updates: &HashMap<String, Option<String>>) -> Result<(), ApiError> {
    // Merge into the current record (it may have changed meanwhile).
    let mut db = st.db.write().await;
    let mut rec = ExportRecord::clone(db.export(id)?);
    for item in rec.export.library.iter_mut() {
        if let Some(description) = updates.get(&item.id) {
            item.description = description.clone();
        }
    }
    st.paths.save_descriptions(&rec)?;
    db.exports.insert(id.to_string(), Arc::new(rec));
    Ok(())
}

pub(super) async fn describe_export(State(st): S, Path(id): Path<String>, body: Option<Json<DescribeReq>>) -> ApiResult {
    let req = body.map(|Json(b)| b).unwrap_or_default();
    let rec = st.export(&id).await?;
    let cfg = st.media_llm_config().await;
    let sel = describe::Selection { ids: req.ids, force: req.force };
    let (described, failed) = describe::describe_library(&st.llm, &cfg, &st.paths.export_files(&id), &rec.export, &sel).await;
    if !described.is_empty() {
        let updates = described.iter().map(|(id, d)| (id.clone(), Some(d.clone()))).collect();
        set_descriptions(&st, &id, &updates).await?;
    }
    let items: serde_json::Map<String, Value> = described.iter().map(|(i, d)| (i.clone(), json!(d))).collect();
    Ok(Json(json!({"described": described.len(), "items": items, "failed": failed})))
}

#[derive(Deserialize)]
pub(super) struct DescriptionPatch {
    description: Option<String>,
}

/// Manual edit of one library description (empty clears it).
pub(super) async fn patch_library_item(
    State(st): S,
    Path((id, item)): Path<(String, String)>,
    Json(p): Json<DescriptionPatch>,
) -> ApiResult {
    if st.export(&id).await?.export.library_item(&item).is_none() {
        return Err(bad("unknown library item"));
    }
    let d = p.description.map(|d| one_line(&d)).filter(|d| !d.is_empty());
    if d.as_ref().is_some_and(|d| d.chars().count() > 1000) {
        return Err(bad("description is longer than 1000 characters"));
    }
    set_descriptions(&st, &id, &HashMap::from([(item.clone(), d.clone())])).await?;
    Ok(Json(json!({"id": item, "description": d})))
}
