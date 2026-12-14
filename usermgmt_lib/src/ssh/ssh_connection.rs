use crate::prelude::*;

use std::io::Read;
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use once_cell::unsync::OnceCell;

use log::{info, warn};
use ssh2::Session;

use crate::config::MgmtConfig;
use crate::prelude::AppResult;
use crate::ssh::{self, EntitiesAndSshAgent, SshPublicKeySuggestion};

use super::SshCredentials;

pub struct SshConnection<'a, T> {
    endpoint: &'a str,
    port: u32,
    ssh_agent: bool,
    credentials: T,
    session: OnceCell<Session>,
}

impl<'a, T> SshConnection<'a, T>
where
    T: SshCredentials,
{
    pub fn password(&self) -> AppResult<&str> {
        self.credentials.password()
    }

    pub fn username(&self) -> AppResult<&str> {
        self.credentials.username()
    }

    pub fn new(endpoint: &'a str, config: &MgmtConfig, credentials: T) -> Self {
        Self {
            endpoint,
            port: config.ssh_port,
            ssh_agent: config.ssh_agent,
            credentials,
            session: OnceCell::new(),
        }
    }

    pub fn from_head_node(config: &'a MgmtConfig, credentials: T) -> Self {
        Self::new(&config.head_node, config, credentials)
    }

    /// Tries to execute a given command on a remote machine over ssh
    ///
    /// # Error
    ///
    /// - If connection over tcp to endpoint failed.
    /// - If Authentication failed.
    /// - If remote command could not be executed.
    /// - If output or exit code of executed remote command could not be retrieved.
    ///
    pub fn exec(&self, cmd: &str) -> AppResult<(String, i32)> {
        let session = self
            .session
            .get_or_try_init(|| -> AppResult<Session> { self.establish_connection() })?;

        let mut channel = session
            .channel_session()
            .context("Unable to create channel for SSH session")?;

        channel
            .exec(cmd)
            .context("Execution of command on remote machine over SSH has failed.")?;

        let mut output = String::new();
        channel
            .read_to_string(&mut output)
            .context("Could not read output of executed command over SSH channel")?;
        channel
            .wait_close()
            .context("SSH channel closed before the command completed")?;
        let exit_status = channel
            .exit_status()
            .context("Could not retrieve exit code of executed command over SSH")?;

        Ok((output, exit_status))
    }

    pub(crate) fn exec_sudo(&self, cmd: &str) -> AppResult<(i32, String)> {
        let (status, output) = ssh::run_remote_command(self, &format!("sudo -n -- {cmd} 2>&1"))?;
        if status != 0 && output.trim_start().starts_with("sudo:") {
            bail!("sudo failed on {}: {}", self.endpoint, output.trim());
        }
        Ok((status, output))
    }

    pub fn establish_connection(&self) -> AppResult<Session> {
        info!("Connecting to host {}", self.endpoint);

        let mut sess = Session::new().context("Unable to build SSH session")?;
        let timeout = constants::SSH_TIME_OUT_MILL_SECS;
        let endpoint = format!("{}:{}", self.endpoint, self.port);
        let addresses = endpoint
            .to_socket_addrs()
            .with_context(|| format!("Unable to resolve SSH host {endpoint}"))?;
        sess.set_timeout(timeout);

        let mut connection = Err(anyhow!("No addresses for SSH host {endpoint}"));
        for address in addresses {
            connection =
                TcpStream::connect_timeout(&address, Duration::from_millis(timeout.into()))
                    .with_context(|| format!("Unable to connect to {endpoint} ({address})"));
            if connection.is_ok() {
                break;
            }
        }
        sess.set_tcp_stream(connection?);

        sess.handshake()
            .context("Unable to perform SSH handshake")?;

        let username = self.username()?;
        if self.ssh_agent {
            match try_authenticate_via_ssh_agent(&mut sess, &self.credentials, username) {
                Ok(()) => return Ok(sess),
                Err(err) => warn!("SSH agent authentication failed for {username}: {err}"),
            }
        }

        if let Some(pair) = self.credentials.ssh_paths_pair_key() {
            let public = pair.pub_key().is_file().then_some(pair.pub_key());
            let try_key = |passphrase| {
                sess.userauth_pubkey_file(username, public, pair.private_key(), passphrase)
            };
            let mut result = try_key(None);
            // libssh2 reports local signing/decryption failures as PUBLICKEY_UNVERIFIED
            // or KEYFILE_AUTH_FAILED. A rejected public key needs no passphrase.
            if let Err(err) = &result {
                if matches!(err.code(), ssh2::ErrorCode::Session(-19 | -48))
                    && pair.private_key().is_file()
                {
                    let passphrase = self.credentials.key_passphrase()?;
                    if !passphrase.is_empty() {
                        result = try_key(Some(passphrase));
                    }
                }
            }
            match result {
                Ok(()) => return Ok(sess),
                Err(err) => warn!("SSH key authentication failed for {username}: {err}"),
            }
        }

        if !sess
            .auth_methods(username)?
            .split(',')
            .any(|method| method == "password")
        {
            bail!(
                "No usable SSH key for {username}@{} and password login is disabled",
                self.endpoint
            );
        }
        sess.userauth_password(username, self.password()?)
            .context("SSH password authentication failed")?;
        Ok(sess)
    }
}

/// Tries to authenticate a user via an active SSH agent.
/// If more than one key is registered in the SSH agent, user is asked which one to use via prompt in the
/// terminal.
///
/// # Errors
///
/// - If no SSH agent is accessible.
/// - If no key is registered within SSH agent
/// - If the selection from user is not within the available range of SSH keys registered within
///  SSH agent.
fn try_authenticate_via_ssh_agent(
    session: &mut Session,
    credentials: &impl SshCredentials,
    username: &str,
) -> AppResult<()> {
    let keys = ssh::get_agent_with_all_entities(session)?;

    let (agent, chosen_key) = match keys {
        EntitiesAndSshAgent::None => bail!("No keys found in SSH agent session."),
        EntitiesAndSshAgent::One(agent, only_key) => (agent, only_key),
        EntitiesAndSshAgent::Many(agent, to_choose_from) => {
            let choice: Vec<SshPublicKeySuggestion> = to_choose_from
                .iter()
                .map(SshPublicKeySuggestion::from)
                .collect();

            let user_choice = credentials.auth_agent_resolve(choice)?;
            (
                agent,
                to_choose_from.into_iter().nth(user_choice).expect(
                    "Function for retrieving entities guarantees that we have elements at this point.",
                ),
            )
        }
    };

    info!("Using SSH key '{}' from SSH agent", chosen_key.comment());

    agent.userauth(username, &chosen_key)?;
    Ok(())
}
