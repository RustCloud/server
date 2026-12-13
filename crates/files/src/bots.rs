//! The data of bots. A bot has no storage of its own: what it keeps lies in
//! its owner's files, in `.appdata/bots/<username of the bot>/`, with a
//! folder for each app, and counts against the owner's quota. Every AppData
//! path of a bot starts there (`Files::appdata_root`), so a bot never gets
//! to its owner's own AppData.

use rustcloud_auth::User;
use rustcloud_core::{audit, Error, Result};
use rustcloud_db::{node, user};
use sea_orm::EntityTrait;
use serde::Serialize;
use uuid::Uuid;

use crate::appdata::APPDATA_FOLDER;
use crate::service::Files;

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

impl Files {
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
