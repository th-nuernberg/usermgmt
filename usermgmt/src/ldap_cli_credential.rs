use once_cell::unsync::OnceCell;
use usermgmt_lib::{config::MgmtConfig, ldap::LdapCredential, prelude::AppResult};

use crate::cli_user_input;

#[derive(Clone)]
pub struct LdapCliCredential {
    default_username: Option<String>,
    username: OnceCell<String>,
    password: OnceCell<String>,
}

impl LdapCliCredential {
    pub fn new(conf: &MgmtConfig, password: Option<String>) -> Self {
        let mut default_username = conf.ldap_default_user.clone();
        let username = if password.is_some() {
            default_username
                .take()
                .map(OnceCell::with_value)
                .unwrap_or_default()
        } else {
            OnceCell::new()
        };
        Self {
            default_username,
            username,
            password: password.map(OnceCell::with_value).unwrap_or_default(),
        }
    }
}

impl LdapCredential for LdapCliCredential {
    fn username(&self) -> AppResult<&str> {
        self.username
            .get_or_try_init(|| cli_user_input::ask_cli_username(self.default_username.as_deref()))
            .map(|string| string.as_str())
    }

    fn password(&self) -> AppResult<&str> {
        self.password
            .get_or_try_init(cli_user_input::ask_cli_password)
            .map(|string| string.as_str())
    }

    fn set_password(&mut self, new: String) {
        self.password = OnceCell::new();
        self.password
            .set(new)
            .expect("Once cell is cleared the line above");
    }
}
