//! Access users give apps (plugins) to their files.
//!
//! Only the owner of the files gives access, never an administrator. It comes
//! in two kinds:
//!
//! - **session** — one file while it is open in the app. The client that shows
//!   the app confirms every [`KEEP_ALIVE_EVERY`]; the access ends when the app
//!   is closed (the client revokes it), after [`SESSION_IDLE`] without a
//!   confirmation, or after [`SESSION_MAX`] in any case;
//! - **standing** — a folder (or all files) until the user revokes it.
//!
//! An app never gets more than its manifest declares ([`Permissions`]) and
//! never more than the user may do: [`Files::app_may_access`] checks both.
//!
//! What the owner opens to a bot lies in the same table under the bot's id
//! (see `bots.rs`): an app working for the bot has the bot's grants, never
//! those the owner gave the app for themselves.

use std::collections::HashMap;
use std::time::Duration;

use chrono::{DateTime, Utc};
use rustcloud_auth::User;
use rustcloud_core::{audit, Error, Result};
use rustcloud_db::{app_grant, node};
use rustcloud_plugin_api::{FileScope, Permissions};
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QueryOrder, Set};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::appdata::APPDATA_FOLDER;
use crate::service::{Files, Node};

/// How often the client confirms that a session is still open.
pub const KEEP_ALIVE_EVERY: Duration = Duration::from_secs(30);
/// A session without a confirmation for this long has ended.
pub const SESSION_IDLE: Duration = Duration::from_secs(120);
/// No session lasts longer than this.
pub const SESSION_MAX: Duration = Duration::from_secs(12 * 3600);
/// How long a session lasts after its page was closed, for a service the app
/// works with to finish (an editor saving the file on close).
pub const CLOSE_GRACE: Duration = Duration::from_secs(60);

/// How long access lasts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantKind {
    /// While the file is open in the app.
    Session,
    /// Until the user revokes it.
    Standing,
}

impl GrantKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Standing => "standing",
        }
    }
}

/// Access an app has to some of the user's files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Grant {
    pub id: Uuid,
    pub app_id: String,
    /// The file or folder; access to a folder covers everything inside it.
    pub node: Node,
    pub write: bool,
    pub kind: GrantKind,
    pub created_at: DateTime<Utc>,
    pub last_seen_at: DateTime<Utc>,
}

/// What a user grants: the app, the file or folder, and how.
#[derive(Debug, Clone, Deserialize)]
pub struct NewGrant {
    pub app_id: String,
    pub node_id: Uuid,
    #[serde(default)]
    pub write: bool,
    pub kind: GrantKind,
}

impl Files {
    /// Gives an app access to one of the user's files or folders, within what
    /// the app's manifest allows (`permissions`).
    pub async fn create_grant(&self, user: &User, grant: NewGrant, permissions: &Permissions) -> Result<Grant> {
        let node = self.accessible(user, grant.node_id).await?;
        let allowed = match grant.kind {
            GrantKind::Session => permissions.files >= FileScope::Opened && !node.is_dir,
            GrantKind::Standing if node.parent_id.is_none() => permissions.files >= FileScope::All,
            GrantKind::Standing => permissions.files >= FileScope::Folder && node.is_dir,
        };
        if !allowed || (grant.write && !permissions.files_write) {
            return Err(Error::forbidden(format!("The app \"{}\" did not declare this access to files", grant.app_id))
                .with_code("PERMISSION_NOT_DECLARED"));
        }

        let grant = self.insert_grant(user.id, &grant.app_id, node, grant.write, grant.kind).await?;
        audit!(
            "grant.create",
            app = grant.app_id,
            name = grant.node.name,
            write = grant.write,
            kind = grant.kind.as_str(),
            "access given to an app"
        );
        Ok(grant)
    }

    /// Writes down the access of `app_id` to `node` (already checked) when it
    /// works for the account `holder`: a user, or a bot of theirs.
    pub(crate) async fn insert_grant(
        &self,
        holder: Uuid,
        app_id: &str,
        node: node::Model,
        write: bool,
        kind: GrantKind,
    ) -> Result<Grant> {
        if self.active_grant_rows(holder, Some(app_id)).await?.len() >= GRANTS_PER_APP {
            return Err(Error::conflict("TOO_MANY_GRANTS", "This app has too many accesses already: end some first"));
        }
        let now = Utc::now();
        let row = app_grant::ActiveModel {
            id: Set(Uuid::new_v4()),
            user_id: Set(holder),
            app_id: Set(app_id.to_owned()),
            node_id: Set(node.id),
            write: Set(write),
            kind: Set(kind.as_str().to_owned()),
            created_at: Set(now),
            last_seen_at: Set(now),
        }
        .insert(&self.db)
        .await?;
        Ok(to_grant(row, node.into()))
    }

    /// The user's access grants that are still in force, newest first. Ended
    /// sessions are removed on the way.
    pub async fn grants(&self, user: &User) -> Result<Vec<Grant>> {
        self.grants_of(user.id).await
    }

    /// The grants in force of a user or a bot.
    pub(crate) async fn grants_of(&self, holder: Uuid) -> Result<Vec<Grant>> {
        let rows = self.active_grant_rows(holder, None).await?;
        let nodes: HashMap<Uuid, node::Model> = node::Entity::find()
            .filter(node::Column::Id.is_in(rows.iter().map(|g| g.node_id)))
            .all(&self.db)
            .await?
            .into_iter()
            .map(|n| (n.id, n))
            .collect();
        Ok(rows
            .into_iter()
            .filter_map(|row| {
                // In the trash: no access until it is restored.
                let node = nodes.get(&row.node_id).filter(|node| node.trashed_at.is_none())?.clone();
                Some(to_grant(row, node.into()))
            })
            .collect())
    }

    /// Confirms that the app still has the file open, extending the session.
    pub async fn keep_grant_alive(&self, user: &User, grant_id: Uuid) -> Result<()> {
        let row = self
            .active_grant_rows(user.id, None)
            .await?
            .into_iter()
            .find(|g| g.id == grant_id && g.kind == GrantKind::Session.as_str())
            .ok_or_else(grant_not_found)?;
        let mut row: app_grant::ActiveModel = row.into();
        row.last_seen_at = Set(Utc::now());
        row.update(&self.db).await?;
        Ok(())
    }

    /// The app's page with the file was closed: the session ends after
    /// [`CLOSE_GRACE`], unless a token of the app keeps it alive meanwhile.
    pub async fn close_grant(&self, user: &User, grant_id: Uuid) -> Result<()> {
        let row = self
            .active_grant_rows(user.id, None)
            .await?
            .into_iter()
            .find(|g| g.id == grant_id && g.kind == GrantKind::Session.as_str())
            .ok_or_else(grant_not_found)?;
        let ends = Utc::now() - chrono::Duration::from_std(SESSION_IDLE - CLOSE_GRACE).map_err(Error::internal)?;
        let mut row: app_grant::ActiveModel = row.into();
        row.last_seen_at = Set(ends.min(Utc::now()));
        row.update(&self.db).await?;
        Ok(())
    }

    /// Whether the grant `grant_id` of `app_id` is still in force and covers
    /// the file: a call with a token the app was given for it. A session it
    /// keeps alive, as the page would.
    pub async fn grant_covers(&self, user: &User, app_id: &str, grant_id: Uuid, file_id: Uuid) -> Result<bool> {
        let Some(grant) = self.active_grant_rows(user.id, Some(app_id)).await?.into_iter().find(|g| g.id == grant_id)
        else {
            return Ok(false);
        };
        let file = match self.principal_node(user, file_id).await {
            Ok(file) => file,
            Err(err) if err.code == "FILE_NOT_FOUND" => return Ok(false),
            Err(err) => return Err(err),
        };
        if !self.reachable_path(&file).await?.is_some_and(|above| above.contains(&grant.node_id)) {
            return Ok(false);
        }
        if grant.kind == GrantKind::Session.as_str() {
            let mut row: app_grant::ActiveModel = grant.into();
            row.last_seen_at = Set(Utc::now());
            row.update(&self.db).await?;
        }
        Ok(true)
    }

    /// The grant of `app_id` through which it reaches the file: a session for
    /// it, or a folder above it. For a token the app gives another server.
    pub async fn grant_for(&self, user: &User, app_id: &str, file_id: Uuid, write: bool) -> Result<Option<Uuid>> {
        let file = self.principal_node(user, file_id).await?;
        let Some(above) = self.reachable_path(&file).await? else {
            return Ok(None);
        };
        let grants = self.active_grant_rows(user.id, Some(app_id)).await?;
        Ok(grants.iter().find(|grant| (grant.write || !write) && above.contains(&grant.node_id)).map(|grant| grant.id))
    }

    /// Whether the user has a file open in `app_id` now (a session in force):
    /// only then does the user reach the service the app shows (`[[proxy]]`).
    pub async fn has_open_file(&self, user: &User, app_id: &str) -> Result<bool> {
        let rows = self.active_grant_rows(user.id, Some(app_id)).await?;
        Ok(rows.iter().any(|grant| grant.kind == GrantKind::Session.as_str()))
    }

    /// Ends an access grant: the user revokes it, or the app was closed.
    pub async fn revoke_grant(&self, user: &User, grant_id: Uuid) -> Result<()> {
        let row = self.delete_grant(user.id, grant_id).await?;
        audit!("grant.revoke", app = row.app_id, kind = row.kind, "access of an app ended");
        Ok(())
    }

    pub(crate) async fn delete_grant(&self, holder: Uuid, grant_id: Uuid) -> Result<app_grant::Model> {
        let row = app_grant::Entity::find_by_id(grant_id)
            .filter(app_grant::Column::UserId.eq(holder))
            .one(&self.db)
            .await?
            .ok_or_else(grant_not_found)?;
        app_grant::Entity::delete_by_id(row.id).exec(&self.db).await?;
        Ok(row)
    }

    /// Loads a node of the files apps work with for `user`: the user's own;
    /// for a bot, its owner's. What of it an app reaches, grants decide.
    pub(crate) async fn principal_node(&self, user: &User, id: Uuid) -> Result<node::Model> {
        let node = self.row(id).await?;
        if node.owner_id != user.principal() {
            return Err(Error::not_found("FILE_NOT_FOUND", "File or folder not found"));
        }
        Ok(node)
    }

    /// Whether `app_id`, acting for `user`, may read (or with `write`, change)
    /// the node: the user may, and the user gave the app access to the node or
    /// a folder above it.
    pub async fn app_may_access(&self, user: &User, app_id: &str, node_id: Uuid, write: bool) -> Result<bool> {
        Ok(match self.app_reach(user, app_id, node_id).await? {
            Reach::Write => true,
            Reach::Read => !write,
            Reach::None => false,
        })
    }

    /// How far `app_id`, acting for `user`, may go with the node: the user
    /// may, and the user gave the app access to the node or a folder above
    /// it (one walk up the tree, whatever the number of grants).
    pub(crate) async fn app_reach(&self, user: &User, app_id: &str, node_id: Uuid) -> Result<Reach> {
        let node = match self.principal_node(user, node_id).await {
            Ok(node) => node,
            Err(err) if err.code == "FILE_NOT_FOUND" => return Ok(Reach::None),
            Err(err) => return Err(err),
        };
        let Some(above) = self.reachable_path(&node).await? else {
            return Ok(Reach::None);
        };
        let mut reach = Reach::None;
        for grant in self.active_grant_rows(user.id, Some(app_id)).await? {
            if above.contains(&grant.node_id) {
                reach = reach.max(if grant.write { Reach::Write } else { Reach::Read });
            }
        }
        Ok(reach)
    }

    /// The node and the folders above it, if apps may reach it at all: never
    /// the trash, nor the apps' data in `.appdata` (each app reaches its own
    /// through the AppData API), even with all files given.
    pub(crate) async fn reachable_path(&self, node: &node::Model) -> Result<Option<Vec<Uuid>>> {
        if self.in_trash(node).await? {
            return Ok(None);
        }
        let chain = self.ancestor_rows(node).await?;
        // The folder right below the root on the way down, or the node itself.
        let top = chain.get(1).unwrap_or(node);
        if top.parent_id.is_some() && top.is_dir && top.name == APPDATA_FOLDER {
            return Ok(None);
        }
        Ok(Some(chain.iter().map(|folder| folder.id).chain([node.id]).collect()))
    }

    /// Grants of a user or a bot (of one app, if given) that are in force;
    /// deletes ended sessions.
    pub(crate) async fn active_grant_rows(&self, holder: Uuid, app_id: Option<&str>) -> Result<Vec<app_grant::Model>> {
        let mut query = app_grant::Entity::find().filter(app_grant::Column::UserId.eq(holder));
        if let Some(app_id) = app_id {
            query = query.filter(app_grant::Column::AppId.eq(app_id));
        }
        let rows = query.order_by_desc(app_grant::Column::CreatedAt).all(&self.db).await?;

        let now = Utc::now();
        let (active, ended): (Vec<_>, Vec<_>) = rows.into_iter().partition(|row| is_active(row, now));
        if !ended.is_empty() {
            app_grant::Entity::delete_many()
                .filter(app_grant::Column::Id.is_in(ended.iter().map(|g| g.id)))
                .exec(&self.db)
                .await?;
        }
        Ok(active)
    }
}

/// Accesses one user may give one app at once (open files and folders).
const GRANTS_PER_APP: usize = 1000;

/// What an app may do with a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Reach {
    None,
    Read,
    Write,
}

/// Standing grants last until revoked; sessions end when idle or too old.
fn is_active(row: &app_grant::Model, now: DateTime<Utc>) -> bool {
    if row.kind != GrantKind::Session.as_str() {
        return true;
    }
    let idle = now.signed_duration_since(row.last_seen_at).to_std().unwrap_or_default();
    let age = now.signed_duration_since(row.created_at).to_std().unwrap_or_default();
    idle < SESSION_IDLE && age < SESSION_MAX
}

pub(crate) fn to_grant(row: app_grant::Model, node: Node) -> Grant {
    let kind = if row.kind == GrantKind::Session.as_str() { GrantKind::Session } else { GrantKind::Standing };
    Grant {
        id: row.id,
        app_id: row.app_id,
        node,
        write: row.write,
        kind,
        created_at: row.created_at,
        last_seen_at: row.last_seen_at,
    }
}

fn grant_not_found() -> Error {
    Error::not_found("GRANT_NOT_FOUND", "This access does not exist or has ended")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(kind: GrantKind, created_ago: u64, seen_ago: u64) -> app_grant::Model {
        let now = Utc::now();
        app_grant::Model {
            id: Uuid::new_v4(),
            user_id: Uuid::new_v4(),
            app_id: "notes".to_owned(),
            node_id: Uuid::new_v4(),
            write: false,
            kind: kind.as_str().to_owned(),
            created_at: now - Duration::from_secs(created_ago),
            last_seen_at: now - Duration::from_secs(seen_ago),
        }
    }

    #[test]
    fn sessions_end_when_idle_or_too_old_standing_grants_do_not() {
        let now = Utc::now();
        assert!(is_active(&row(GrantKind::Session, 60, 10), now));
        assert!(!is_active(&row(GrantKind::Session, 600, 300), now), "no confirmation for 5 minutes");
        assert!(!is_active(&row(GrantKind::Session, 13 * 3600, 5), now), "older than 12 hours");
        assert!(is_active(&row(GrantKind::Standing, 400 * 24 * 3600, 400 * 24 * 3600), now));
    }
}
