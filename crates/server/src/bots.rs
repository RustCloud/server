//! `/api/v1/bots`: the bots of a user. The rules live in `rustcloud_auth`
//! (see `Auth::create_bot`); here the apps of this server are checked and
//! the bots' data, which lies in the owner's files, is counted and removed.
//!
//! `/api/v1/bots/{id}/grants`: the owner's folders opened to a bot, each for
//! one app (`files`: over WebDAV); `rustcloud_files` has their rules.
//!
//! Only the user in the panel manages bots: no app, device or bot does.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router};
use rustcloud_auth::{Auth, Bot, BotUpdate, BotWithToken, CurrentUser, NewBot, Scope};
use rustcloud_core::{Error, Result};
use rustcloud_files::{BotData, Files, Grant, NewBotGrant};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::plugins::Plugins;
use crate::AppState;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v1/bots", get(list).post(create))
        .route("/api/v1/bots/{id}", patch(update).delete(remove))
        .route("/api/v1/bots/{id}/token", post(renew_token))
        .route("/api/v1/bots/{id}/grants", post(create_grant))
        .route("/api/v1/bots/{id}/grants/{grant_id}", delete(revoke_grant))
}

#[derive(Serialize)]
struct BotList {
    /// How many bots the user may have.
    max: u32,
    bots: Vec<BotView>,
}

#[derive(Serialize)]
struct BotView {
    #[serde(flatten)]
    bot: Bot,
    /// What it keeps in the owner's files; `null`: nothing yet.
    data: Option<BotData>,
    /// The owner's folders opened to it.
    grants: Vec<Grant>,
}

/// `GET /api/v1/bots`: the caller's bots with the size of their data and
/// the folders opened to them.
async fn list(
    State(auth): State<Arc<Auth>>,
    State(files): State<Arc<Files>>,
    current: CurrentUser,
) -> Result<Json<BotList>> {
    let mut bots = Vec::new();
    for bot in auth.bots(current.user()).await? {
        let data = files.bot_data(current.user(), &bot.username).await?;
        let grants = files.bot_grants(&bot).await?;
        bots.push(BotView { bot, data, grants });
    }
    Ok(Json(BotList { max: auth.max_bots(), bots }))
}

/// `POST /api/v1/bots`: a new bot; only this response and that of a new
/// token show the token.
async fn create(
    State(auth): State<Arc<Auth>>,
    State(plugins): State<Arc<Plugins>>,
    current: CurrentUser,
    Json(new): Json<NewBot>,
) -> Result<(StatusCode, Json<BotWithToken>)> {
    current.0.browser_only()?;
    check_apps(&plugins, &new.scopes)?;
    Ok((StatusCode::CREATED, Json(auth.create_bot(current.user(), new).await?)))
}

/// `PATCH /api/v1/bots/{id}`: its display name and the apps it may use. An
/// app taken from the bot loses the folders opened to the bot in it.
async fn update(
    State(auth): State<Arc<Auth>>,
    State(files): State<Arc<Files>>,
    State(plugins): State<Arc<Plugins>>,
    current: CurrentUser,
    Path(id): Path<Uuid>,
    Json(update): Json<BotUpdate>,
) -> Result<Json<Bot>> {
    current.0.browser_only()?;
    if let Some(scopes) = &update.scopes {
        // An app removed since may stay in the list, a new one must exist.
        let before = auth.bot(current.user(), id).await?.scopes;
        let added: Vec<Scope> =
            scopes.iter().filter(|scope| !before.iter().any(|old| old.app == scope.app)).cloned().collect();
        check_apps(&plugins, &added)?;
    }
    let bot = auth.update_bot(current.user(), id, update).await?;
    files.keep_bot_grants(&bot).await?;
    Ok(Json(bot))
}

/// `POST /api/v1/bots/{id}/grants`: opens one of the caller's folders to the
/// bot in an app it may use.
async fn create_grant(
    State(auth): State<Arc<Auth>>,
    State(files): State<Arc<Files>>,
    State(plugins): State<Arc<Plugins>>,
    current: CurrentUser,
    Path(id): Path<Uuid>,
    Json(grant): Json<NewBotGrant>,
) -> Result<(StatusCode, Json<Grant>)> {
    current.0.browser_only()?;
    let bot = auth.bot(current.user(), id).await?;
    let app = plugins
        .get(&grant.app_id)
        .ok_or_else(|| Error::not_found("APP_NOT_FOUND", format!("There is no app \"{}\"", grant.app_id)))?;
    let grant = files.create_bot_grant(current.user(), &bot, grant, &app.permissions).await?;
    Ok((StatusCode::CREATED, Json(grant)))
}

/// `DELETE /api/v1/bots/{id}/grants/{grant_id}`: closes the folder to the bot.
async fn revoke_grant(
    State(auth): State<Arc<Auth>>,
    State(files): State<Arc<Files>>,
    current: CurrentUser,
    Path((id, grant_id)): Path<(Uuid, Uuid)>,
) -> Result<StatusCode> {
    current.0.browser_only()?;
    let bot = auth.bot(current.user(), id).await?;
    files.revoke_bot_grant(&bot, grant_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/v1/bots/{id}/token`: a new token; the old one stops working.
async fn renew_token(
    State(auth): State<Arc<Auth>>,
    current: CurrentUser,
    Path(id): Path<Uuid>,
) -> Result<Json<BotWithToken>> {
    current.0.browser_only()?;
    Ok(Json(auth.renew_bot_token(current.user(), id).await?))
}

#[derive(Deserialize)]
struct Removal {
    data: DataRemoval,
}

/// What becomes of a deleted bot's data: the user says it each time.
#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum DataRemoval {
    Trash,
    Delete,
}

/// `DELETE /api/v1/bots/{id}?data=trash|delete`: the bot, and its data to
/// the owner's trash or for good.
async fn remove(
    State(auth): State<Arc<Auth>>,
    State(files): State<Arc<Files>>,
    current: CurrentUser,
    Path(id): Path<Uuid>,
    Query(removal): Query<Removal>,
) -> Result<StatusCode> {
    current.0.browser_only()?;
    let bot = auth.bot(current.user(), id).await?;
    // The bot first, so it writes nothing more.
    auth.delete_bot(current.user(), id).await?;
    let for_good = matches!(removal.data, DataRemoval::Delete);
    files.remove_bot_data(current.user(), &bot.username, for_good).await?;
    Ok(StatusCode::NO_CONTENT)
}

fn check_apps(plugins: &Plugins, scopes: &[Scope]) -> Result<()> {
    match scopes.iter().find(|scope| plugins.get(&scope.app).is_none()) {
        Some(scope) => Err(Error::not_found("APP_NOT_FOUND", format!("There is no app \"{}\"", scope.app))),
        None => Ok(()),
    }
}
