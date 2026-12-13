//! The data of bots. A bot has no storage of its own: what it keeps lies in
//! its owner's files, in `.appdata/bots/<username of the bot>/`, with a
//! folder for each app, and counts against the owner's quota. Every AppData
//! path of a bot starts there (`Files::appdata_root`), so a bot never gets
//! to its owner's own AppData.
//!
//! Of its owner's files a bot reaches only the folders the owner opened to
//! it, each for one app ([`Files::create_bot_grant`]): that app finds them
//! when it works for the bot. Folders opened for `files` are for the bot
//! itself: it reaches them over WebDAV, next to its own folder
//! `.appdata/bots/<username>/files/`.

use rustcloud_auth::{Bot, User};
use rustcloud_core::{audit, Error, Result};
use rustcloud_db::{app_grant, node, user};
use rustcloud_plugin_api::{FileScope, Permissions};
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, IntoActiveModel, QueryFilter, Set};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::app::FILES_APP;
use crate::appdata::APPDATA_FOLDER;
use crate::grants::{to_grant, Grant, GrantKind};
use crate::service::Files;
use crate::sharing::Reach;
use crate::trash::numbered;

/// The folder of all bots in `.appdata`; no app may have this id.
pub const BOTS_FOLDER: &str = rustcloud_plugin_api::BOTS_ID;

/// What a bot keeps in its owner's files.
#[derive(Debug, Clone, Serialize)]
pub struct BotData {
    /// The folder, to open it in Files.
    pub folder_id: Uuid,
    /// Where it is in the owner's files.
    pub path: String,
    /// Size of everything in it, earlier versions not counted.
    pub size: i64,
}

/// A folder the owner opens to a bot in one app; `files`: over WebDAV.
#[derive(Debug, Clone, Deserialize)]
pub struct NewBotGrant {
    pub app_id: String,
    pub node_id: Uuid,
    #[serde(default)]
    pub write: bool,
}

impl Files {
    /// Opens a folder of `owner` to their `bot` in an app the bot may use,
    /// within what the app's manifest allows (`permissions`). Opening it
    /// again changes whether the bot may write.
    pub async fn create_bot_grant(
        &self,
        owner: &User,
        bot: &Bot,
        grant: NewBotGrant,
        permissions: &Permissions,
    ) -> Result<Grant> {
        let NewBotGrant { app_id, node_id, write } = grant;
        if !bot.scopes.iter().any(|scope| scope.app == app_id) {
            return Err(Error::forbidden("Let the bot use this app first").with_code("BOT_SCOPE"));
        }
        let folder = self.accessible(owner, node_id).await?;
        if !folder.is_dir {
            return Err(Error::bad_request("NOT_A_FOLDER", "A bot is given folders"));
        }
        if folder.parent_id.is_none() || self.reachable_path(&folder).await?.is_none() {
            return Err(Error::bad_request("NOT_FOR_BOTS", "This folder can't be opened to a bot"));
        }
        // The bot itself asks for nothing: over WebDAV its owner decides alone.
        let declared =
            app_id == FILES_APP || (permissions.files >= FileScope::Folder && (permissions.files_write || !write));
        if !declared {
            return Err(Error::forbidden(format!("The app \"{app_id}\" did not declare this access to files"))
                .with_code("PERMISSION_NOT_DECLARED"));
        }
        let rows = self.active_grant_rows(bot.id, Some(&app_id)).await?;
        let grant = match rows.into_iter().find(|row| row.node_id == folder.id) {
            Some(row) => {
                let mut row = row.into_active_model();
                row.write = Set(write);
                to_grant(row.update(&self.db).await?, folder.into())
            }
            None => self.insert_grant(bot.id, &app_id, folder, write, GrantKind::Standing).await?,
        };
        audit!(
            "bot.grant",
            account = bot.username,
            app = grant.app_id,
            name = grant.node.name,
            write,
            "folder opened to a bot"
        );
        Ok(grant)
    }

    /// The folders opened to a bot, newest first.
    pub async fn bot_grants(&self, bot: &Bot) -> Result<Vec<Grant>> {
        self.grants_of(bot.id).await
    }

    /// Closes a folder to a bot.
    pub async fn revoke_bot_grant(&self, bot: &Bot, grant_id: Uuid) -> Result<()> {
        let row = self.delete_grant(bot.id, grant_id).await?;
        audit!("bot.grant_revoke", account = bot.username, app = row.app_id, "folder closed to a bot");
        Ok(())
    }

    /// Closes the folders of the apps the bot may no longer use: an app given
    /// back later starts without any.
    pub async fn keep_bot_grants(&self, bot: &Bot) -> Result<()> {
        app_grant::Entity::delete_many()
            .filter(app_grant::Column::UserId.eq(bot.id))
            .filter(app_grant::Column::AppId.is_not_in(bot.scopes.iter().map(|scope| scope.app.as_str())))
            .exec(&self.db)
            .await?;
        Ok(())
    }

    /// How a bot itself reaches the last node of `chain` (the root folder of
    /// its owner first): in its own folder, or in one opened to it for
    /// `files`. `None` also for users.
    pub(crate) async fn bot_reach(&self, bot: &User, chain: &[node::Model]) -> Result<Option<Reach>> {
        if bot.bot_owner.is_none() {
            return Ok(None);
        }
        let own = [APPDATA_FOLDER, BOTS_FOLDER, bot.username.as_str(), FILES_APP];
        if let Some(folders) = chain.get(1..=own.len()) {
            if folders.iter().map(|folder| folder.name.as_str()).eq(own) {
                return Ok(Some(Reach::Shared { write: true, top: folders[own.len() - 1].id }));
            }
        }
        if chain.get(1).is_some_and(|top| top.name == APPDATA_FOLDER) {
            return Ok(None);
        }
        let grants = self.active_grant_rows(bot.id, Some(FILES_APP)).await?;
        let highest = |write: bool| {
            chain.iter().find(|folder| grants.iter().any(|g| g.node_id == folder.id && (g.write || !write)))
        };
        // A folder opened for changes inside one for reading: that one is the
        // top, which the bot can't rename or delete.
        let reach = match (highest(true), highest(false)) {
            (Some(top), _) => Some(Reach::Shared { write: true, top: top.id }),
            (None, Some(top)) => Some(Reach::Shared { write: false, top: top.id }),
            (None, None) => None,
        };
        Ok(reach)
    }

    /// The root folder a bot sees over WebDAV. No folder of its owner's
    /// answers to it: it holds only [`Self::bot_folders`].
    pub(crate) async fn bot_root(&self, bot: &User) -> Result<node::Model> {
        let own = self.bot_files(bot).await?;
        let folder = self.row(own.parent_id.ok_or_else(|| Error::internal("a bot's folder has no parent"))?).await?;
        Ok(node::Model { parent_id: None, name: String::new(), ..folder })
    }

    /// What lies in [`Self::bot_root`]: the bot's own folder `files`, and the
    /// folders opened to it. Of several with one name the oldest keeps it and
    /// the others get numbers. One in the trash is not there, but its name
    /// stays taken: a path never leads to another folder meanwhile.
    pub(crate) async fn bot_folders(&self, bot: &User) -> Result<Vec<node::Model>> {
        let mut folders = vec![self.bot_files(bot).await?];
        let mut names = vec![FILES_APP.to_owned()];
        // Newest first.
        for grant in self.active_grant_rows(bot.id, Some(FILES_APP)).await?.into_iter().rev() {
            let Ok(mut folder) = self.principal_node(bot, grant.node_id).await else { continue };
            let mut number = 1;
            let name = folder.name.clone();
            while names.contains(&folder.name) {
                number += 1;
                folder.name = numbered(&name, true, number);
            }
            names.push(folder.name.clone());
            if self.reachable_path(&folder).await?.is_some() {
                folders.push(folder);
            }
        }
        Ok(folders)
    }

    /// The bot's own folder, created on first use.
    async fn bot_files(&self, bot: &User) -> Result<node::Model> {
        self.appdata_root(bot, FILES_APP, true).await?.ok_or_else(|| Error::internal("a bot's folder is missing"))
    }

    /// The owner of a bot; the user themselves for people.
    pub(crate) async fn data_owner(&self, user: &User) -> Result<User> {
        match user.bot_owner {
            None => Ok(user.clone()),
            Some(owner) => user::Entity::find_by_id(owner)
                .one(&self.db)
                .await?
                .map(User::from)
                .ok_or_else(|| Error::not_found("USER_NOT_FOUND", "The owner of this bot is gone")),
        }
    }

    /// What the bot `username` of `owner` keeps; `None`: nothing yet.
    pub async fn bot_data(&self, owner: &User, username: &str) -> Result<Option<BotData>> {
        let Some(folder) = self.bot_folder(owner, username).await? else {
            return Ok(None);
        };
        let size = self.subtree(&folder).await?.iter().map(|node| node.size).sum();
        let path = format!("{APPDATA_FOLDER}/{BOTS_FOLDER}/{username}");
        Ok(Some(BotData { folder_id: folder.id, path, size }))
    }

    /// Removes what the bot `username` of `owner` keeps: to the owner's
    /// trash, or for good.
    pub async fn remove_bot_data(&self, owner: &User, username: &str, for_good: bool) -> Result<()> {
        let _moving = self.moving.lock().await;
        let Some(folder) = self.bot_folder(owner, username).await? else {
            return Ok(());
        };
        if for_good {
            self.remove(&folder).await?;
            audit!("file.delete", name = folder.name, folder = true, "data of a bot deleted for good");
        } else {
            self.move_to_trash(&folder).await?;
            audit!("file.trash", name = folder.name, folder = true, "data of a bot moved to the trash");
        }
        Ok(())
    }

    async fn bot_folder(&self, owner: &User, username: &str) -> Result<Option<node::Model>> {
        let Some(mut folder) = self.find_root(owner.id).await? else {
            return Ok(None);
        };
        for name in [APPDATA_FOLDER, BOTS_FOLDER, username] {
            match self.child_by_name(folder.id, name).await?.filter(|node| node.is_dir) {
                Some(child) => folder = child,
                None => return Ok(None),
            }
        }
        Ok(Some(folder))
    }
}
