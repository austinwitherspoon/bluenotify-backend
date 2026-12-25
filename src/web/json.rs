use crate::db::models::NotificationType;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct UserSettings {
    pub fcm_token: String,
    pub device_uuid: Option<String>, // <-- add this line
    pub accounts: Vec<Account>,
    pub notification_settings: Vec<NotificationSetting>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Account {
    pub account_did: String,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct NotificationSetting {
    pub user_account_did: String,
    pub following_did: String,
    pub post_type: Vec<NotificationType>,
    pub word_allow_list: Option<Vec<String>>,
    pub word_block_list: Option<Vec<String>>,
}
