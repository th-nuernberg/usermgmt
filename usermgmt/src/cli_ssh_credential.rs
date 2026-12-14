use log::info;
use once_cell::unsync::OnceCell;
use std::rc::Rc;
use usermgmt_lib::cli::OptFilePath;
use usermgmt_lib::prelude::*;

use usermgmt_lib::ssh::SshKeyPair;
use usermgmt_lib::{
    config::MgmtConfig,
    prelude::{anyhow, AppResult},
    ssh::SshCredentials,
};

use crate::user_input;

/// Share prompts across nodes, keeping local key passphrases separate from login passwords.
#[derive(Clone)]
pub struct CliSshCredential {
    username: Rc<OnceCell<String>>,
    password: Rc<OnceCell<String>>,
    key_passphrase: Rc<OnceCell<String>>,
    ssh_key_path: Option<SshKeyPair>,
}

impl CliSshCredential {
    pub fn new(config: &MgmtConfig, on_which_sys: &OptFilePath) -> Self {
        let ssh_key_path = on_which_sys
            .as_ref()
            .cloned()
            .or_else(|| config.ssh_key_path.clone())
            .map(SshKeyPair::from_one_path);
        let username = config.default_ssh_user.trim();
        Self {
            username: Rc::new(if username.is_empty() {
                OnceCell::new()
            } else {
                OnceCell::with_value(username.to_owned())
            }),
            password: Default::default(),
            key_passphrase: Default::default(),
            ssh_key_path,
        }
    }
}

impl SshCredentials for CliSshCredential {
    fn username(&self) -> AppResult<&str> {
        self.username
            .get_or_try_init(|| {
                user_input::ask_for_line_from_user_over_term("Enter your SSH username:", None)
            })
            .map(String::as_str)
    }

    fn password(&self) -> AppResult<&str> {
        self.password
            .get_or_try_init(|| {
                user_input::cli_ask_for_password("Enter your SSH password: ")?
                    .context("No SSH password provided")
            })
            .map(String::as_str)
    }

    fn key_passphrase(&self) -> AppResult<&str> {
        self.key_passphrase
            .get_or_try_init(|| {
                rpassword::prompt_password("Enter SSH key passphrase: ")
                    .context("Could not read SSH key passphrase")
            })
            .map(String::as_str)
    }

    /// # Errors
    ///
    /// - If reading the user choice from the terminal fails. See [`user_input::line_input_from_user`].
    /// - If the user enters a selection index greater than the greatest selection index.
    fn auth_agent_resolve(
        &self,
        many_keys: Vec<usermgmt_lib::ssh::SshPublicKeySuggestion>,
    ) -> AppResult<usize> {
        let length = many_keys.len();
        let last_index = length.saturating_sub(1);
        println!("Found more than one key in SSH agent!");
        println!("Choose a key between {} and {}", 0, last_index);
        println!("===========================================");

        for (index, next) in many_keys.iter().enumerate() {
            let comment = next.comment();
            println!("{} => comment: {}", index, comment);
        }

        let user_choice: usize = user_input::line_input_from_user()?
            .ok_or_else(|| anyhow!("No valid key choice provided"))?
            .parse()?;

        if last_index < user_choice {
            Err(anyhow!("Choice should between {} and {}", 0, last_index))
        } else {
            info!("SSH key at index {} chosen", user_choice);
            Ok(user_choice)
        }
    }

    fn ssh_paths_pair_key(&self) -> Option<&SshKeyPair> {
        self.ssh_key_path.as_ref()
    }
}
