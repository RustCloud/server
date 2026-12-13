//! Bots: "thin" accounts of programs a user runs (an assistant, an
//! automation), so people can tell them apart and write to them.
//!
//! A bot extends its owner: it has no storage of its own (its data lies in
//! the owner's AppData, see `rustcloud_files`), reaches whom the owner
//! reaches, and stops working when the owner's account is disabled. It never
//! logs in: its token is the secret itself, sent with each request as
//! `Authorization: Bearer rcbot_…`. The token opens only the apps the owner
//! chose; the rights belong to the bot, so a new token keeps them.

use std::net::IpAddr;

use chrono::{DateTime, Utc};
use rustcloud_core::{audit, validate, Error, ErrorKind, Result};
use rustcloud_db::{bot, user};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, IntoActiveModel, PaginatorTrait, QueryFilter, QueryOrder, Set,
    TransactionTrait,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::app_passwords::{check_scopes, parse_scopes, scopes_to_string, Access, Scope, LAST_USED_STEP};
use crate::service::{clean_display_name, too_many_attempts, Auth, User};
use crate::{secret, IP_FAILURE_FACTOR};

/// Every bot's username ends with it and no person's does, so a bot can't
/// pass for a person.
pub const BOT_SUFFIX: &str = "_bot";
/// What bot tokens start with, to tell them from other tokens.
pub const BOT_TOKEN_PREFIX: &str = "rcbot_";

/// A bot as its owner sees it (without the token).
#[derive(Debug, Clone, Serialize)]
pub struct Bot {
    pub id: Uuid,
    pub username: String,
    pub display_name: String,
    /// Switched off by an administrator.
    pub disabled: bool,
    /// The apps it may use; a new bot has none.
    pub scopes: Vec<Scope>,
    pub created_at: DateTime<Utc>,
    pub last_used_at: Option<DateTime<Utc>>,
}

/// A new bot, as its owner fills it in.
#[derive(Debug, Clone, Deserialize)]
pub struct NewBot {
    pub username: String,
    pub display_name: Option<String>,
    #[serde(default)]
    pub scopes: Vec<Scope>,
}

/// Changes to a bot. Missing fields stay as they are; the username never changes.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct BotUpdate {
    pub display_name: Option<String>,
    pub scopes: Option<Vec<Scope>>,
}

/// A bot with its new token: the only time the token is shown.
#[derive(Debug, Clone, Serialize)]
pub struct BotWithToken {
    pub token: String,
    #[serde(flatten)]
    pub bot: Bot,
}

/// The bot behind a token, with what it may use.
#[derive(Debug, Clone)]
pub struct BotUser {
    pub user: User,
    pub scopes: Vec<Scope>,
}

impl BotUser {
    /// What the bot may do in `app`; `None`: nothing.
    pub fn access(&self, app: &str) -> Option<Access> {
        self.scopes.iter().find(|scope| scope.app == app).map(|scope| scope.access)
    }
}

impl Auth {
    /// How many bots each user may have.
    pub fn max_bots(&self) -> u32 {
        self.settings.read(|s| s.max_bots)
    }

    /// The bots of a user, oldest first.
    pub async fn bots(&self, owner: &User) -> Result<Vec<Bot>> {
        let rows = user::Entity::find()
            .filter(user::Column::BotOwnerId.eq(owner.id))
            .order_by_asc(user::Column::CreatedAt)
            .all(&self.db)
            .await?;
        let mut bots = Vec::with_capacity(rows.len());
        for row in rows {
            let details = self.bot_details(row.id).await?;
            bots.push(to_bot(row, &details)?);
        }
        Ok(bots)
    }

    /// One bot of a user.
    pub async fn bot(&self, owner: &User, id: Uuid) -> Result<Bot> {
        let row = self.bot_row(owner, id).await?;
        let details = self.bot_details(id).await?;
        to_bot(row, &details)
    }

    /// Creates a bot of `owner`. The caller checks that the scoped apps exist.
    pub async fn create_bot(&self, owner: &User, new: NewBot) -> Result<BotWithToken> {
        if owner.bot_owner.is_some() {
            return Err(Error::forbidden("A bot can't have bots"));
        }
        let username = validate::username(&new.username)?;
        if !is_bot_name(&username) {
            return Err(Error::bad_request("INVALID_BOT_NAME", format!("A bot's username must end with {BOT_SUFFIX}")));
        }
        check_scopes(&new.scopes)?;
        let display_name = clean_display_name(new.display_name.as_deref())?.unwrap_or_else(|| username.clone());

        // One at a time, so nobody gets past the limit with parallel requests.
        let _guard = self.registration.lock().await;
        let limit = self.max_bots();
        let count = user::Entity::find().filter(user::Column::BotOwnerId.eq(owner.id)).count(&self.db).await?;
        if count >= u64::from(limit) {
            return Err(Error::forbidden(format!("You may have at most {limit} bots")).with_code("TOO_MANY_BOTS"));
        }

        let token = new_bot_token();
        let txn = self.db.begin().await?;
        let row = user::ActiveModel {
            id: Set(Uuid::new_v4()),
            username: Set(username),
            display_name: Set(display_name),
            email: Set(None),
            email_verified: Set(false),
            is_admin: Set(false),
            disabled: Set(false),
            // It stores nothing of its own: its owner's quota counts.
            quota_bytes: Set(Some(0)),
            created_at: Set(Utc::now()),
            bot_owner_id: Set(Some(owner.id)),
        }
        .insert(&txn)
        .await
        .map_err(|err| match Error::from(err) {
            e if e.kind == ErrorKind::Conflict => Error::conflict("USERNAME_TAKEN", "This username is taken"),
            e => e,
        })?;
        let details = bot::ActiveModel {
            user_id: Set(row.id),
            token_hash: Set(secret::hash_token(&token)),
            scopes: Set(scopes_to_string(&new.scopes)),
            last_used_at: Set(None),
        }
        .insert(&txn)
        .await?;
        txn.commit().await?;
        audit!("bot.create", account = row.username, scopes = details.scopes, "bot created");
        Ok(BotWithToken { token, bot: to_bot(row, &details)? })
    }

    /// Changes a bot of `owner`. The caller checks that the scoped apps exist.
    pub async fn update_bot(&self, owner: &User, id: Uuid, update: BotUpdate) -> Result<Bot> {
        let mut row = self.bot_row(owner, id).await?;
        let mut details = self.bot_details(id).await?;
        let display_name = clean_display_name(update.display_name.as_deref())?;
        if let Some(scopes) = &update.scopes {
            check_scopes(scopes)?;
        }

        let txn = self.db.begin().await?;
        if let Some(name) = display_name {
            let mut change = row.into_active_model();
            change.display_name = Set(name);
            row = change.update(&txn).await?;
        }
        if let Some(scopes) = update.scopes {
            let mut change = details.into_active_model();
            change.scopes = Set(scopes_to_string(&scopes));
            details = change.update(&txn).await?;
        }
        txn.commit().await?;
        audit!("bot.update", account = row.username, scopes = details.scopes, "bot changed");
        to_bot(row, &details)
    }

    /// Gives a bot of `owner` a new token; the old one stops working at once.
    pub async fn renew_bot_token(&self, owner: &User, id: Uuid) -> Result<BotWithToken> {
        let row = self.bot_row(owner, id).await?;
        let token = new_bot_token();
        let mut details = self.bot_details(id).await?.into_active_model();
        details.token_hash = Set(secret::hash_token(&token));
        details.last_used_at = Set(None);
        let details = details.update(&self.db).await?;
        audit!("bot.token", account = row.username, "new token of a bot");
        Ok(BotWithToken { token, bot: to_bot(row, &details)? })
    }

    /// Deletes a bot of `owner`. Its data is the caller's: see `Files::remove_bot_data`.
    pub async fn delete_bot(&self, owner: &User, id: Uuid) -> Result<()> {
        let row = self.bot_row(owner, id).await?;
        user::Entity::delete_by_id(row.id).exec(&self.db).await?;
        audit!("bot.delete", account = row.username, "bot deleted");
        Ok(())
    }

    /// The bot of a token. `None`: no such token, or the bot or its owner is
    /// disabled. Wrong tokens count as failed logins of the address.
    pub async fn bot_by_token(&self, token: &str, ip: Option<IpAddr>) -> Result<Option<BotUser>> {
        let max_failures = self.settings.read(|s| s.max_login_failures);
        let ip_key = ip.map(|ip| format!("ip:{ip}"));
        if let Some(key) = &ip_key {
            if !self.limiter.is_allowed(key, max_failures.saturating_mul(IP_FAILURE_FACTOR)) {
                return Err(too_many_attempts("Too many failed logins, try again later"));
            }
        }
        let details =
            bot::Entity::find().filter(bot::Column::TokenHash.eq(secret::hash_token(token))).one(&self.db).await?;
        let Some(details) = details.filter(|_| is_bot_token(token)) else {
            let ip = ip.map(|ip| ip.to_string());
            audit!(warn, "auth.login_failed", ip, method = "bot-token", "failed login");
            if let Some(key) = &ip_key {
                self.limiter.record_failure(key);
            }
            return Ok(None);
        };
        // `find_user` counts the owner's account too.
        let user = self.find_user(details.user_id).await?;
        if user.disabled {
            return Ok(None);
        }
        let scopes = parse_scopes(&details.scopes)?;
        if details.last_used_at.is_none_or(|at| Utc::now() - at > LAST_USED_STEP) {
            let mut details = details.into_active_model();
            details.last_used_at = Set(Some(Utc::now()));
            details.update(&self.db).await?;
        }
        Ok(Some(BotUser { user, scopes }))
    }

    /// What a bot may do in `app`; `None`: nothing, or it is no bot.
    pub async fn bot_access(&self, id: Uuid, app: &str) -> Result<Option<Access>> {
        let Some(details) = bot::Entity::find_by_id(id).one(&self.db).await? else {
            return Ok(None);
        };
        Ok(parse_scopes(&details.scopes)?.into_iter().find(|scope| scope.app == app).map(|scope| scope.access))
    }

    /// Whether `id` is the account of a bot.
    pub async fn is_bot(&self, id: Uuid) -> Result<bool> {
        Ok(user::Entity::find_by_id(id).one(&self.db).await?.is_some_and(|row| row.bot_owner_id.is_some()))
    }

    async fn bot_row(&self, owner: &User, id: Uuid) -> Result<user::Model> {
        user::Entity::find_by_id(id)
            .filter(user::Column::BotOwnerId.eq(owner.id))
            .one(&self.db)
            .await?
            .ok_or_else(|| Error::not_found("BOT_NOT_FOUND", "Bot not found"))
    }

    async fn bot_details(&self, id: Uuid) -> Result<bot::Model> {
        bot::Entity::find_by_id(id)
            .one(&self.db)
            .await?
            .ok_or_else(|| Error::internal(format!("bot {id} has no token row")))
    }
}

/// Whether a username is one only bots may have.
pub(crate) fn is_bot_name(username: &str) -> bool {
    username.ends_with(BOT_SUFFIX)
}

/// Whether a bearer token looks like a bot's.
pub fn is_bot_token(token: &str) -> bool {
    token.starts_with(BOT_TOKEN_PREFIX)
}

fn new_bot_token() -> String {
    format!("{BOT_TOKEN_PREFIX}{}", secret::new_token())
}

fn to_bot(row: user::Model, details: &bot::Model) -> Result<Bot> {
    Ok(Bot {
        id: row.id,
        username: row.username,
        display_name: row.display_name,
        disabled: row.disabled,
        scopes: parse_scopes(&details.scopes)?,
        created_at: row.created_at,
        last_used_at: details.last_used_at,
    })
}
