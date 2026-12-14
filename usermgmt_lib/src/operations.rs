use log::info;

use crate::{
    cli::{LoginName, OnWhichSystem, UserToAdd},
    config::MgmtConfig,
    dir,
    ldap::{self, text_list_output, LdapCredential, LdapSession},
    quota, slurm,
    ssh::{SshConnection, SshCredentials},
    util::ResultAccumulator,
    AppResult, ChangesToUser, NewEntity,
};

/// # Errors
///
/// - If the attributes of the parameter `to_add` is not compatible with fields of parameter `config`. See [`NewEntity::new_user_addition_conf`].
/// - If adding a user fails. See [`perform_action_on_context`].
pub fn add_user<T, C>(
    to_add: UserToAdd,
    on_which_sys: &OnWhichSystem,
    config: &MgmtConfig,
    ldap_credentials: T,
    ssh_credentials: C,
) -> AppResult
where
    T: LdapCredential + Clone,
    C: SshCredentials + Clone,
{
    info!("Start adding user");

    let entity = NewEntity::new_user_addition_conf(to_add, config)?;

    perform_action_on_context(
        on_which_sys,
        config,
        ldap_credentials,
        &ssh_credentials,
        |session| ldap::add_ldap_user(&entity, config, session),
        |ssh_con| slurm::add_slurm_user(&entity, config, ssh_con),
        |_| dir::add_user_directories(&entity, config, &ssh_credentials),
    )?;

    info!("Finished adding user");

    Ok(())
}

/// # Errors
///
/// - When user deletion fails. See [`perform_action_on_context`].
pub fn delete_user<T, C>(
    user: &str,
    on_which_sys: &OnWhichSystem,
    config: &MgmtConfig,
    ldap_credentials: T,
    credentials: C,
) -> AppResult
where
    T: LdapCredential,
    C: SshCredentials,
{
    info!("Start deleting user {}", user);

    perform_action_on_context(
        on_which_sys,
        config,
        ldap_credentials,
        &credentials,
        |ldap_session| ldap::delete_ldap_user(user, ldap_session),
        |ssh_connection| slurm::delete_slurm_user(user, config, ssh_connection),
        |_| dir::delete_user_directories(user, config, &credentials),
    )?;

    info!("Finished deleting user {}", user);
    Ok(())
}

/// # Errors
///
/// - If changing a user fails. See [`perform_action_on_context`].
pub fn modify_user<T, C>(
    modifiable: ChangesToUser,
    on_which_sys: &OnWhichSystem,
    config: &MgmtConfig,
    ldap_credentials: T,
    credential: C,
) -> AppResult
where
    C: SshCredentials,
    T: LdapCredential,
{
    info!("Start modifying user {}", modifiable.username);

    perform_action_context_no_dirs(
        on_which_sys,
        config,
        ldap_credentials,
        &credential,
        false,
        |ldap_session| ldap::modify_ldap_user(&modifiable, ldap_session),
        |ssh_connection| slurm::modify_slurm_user(&modifiable, config, ssh_connection),
    )?;

    info!("Finished modifying user {}", modifiable.username);
    Ok(())
}

/// Report each selected source even if the account is missing from another one.
pub fn show_user(
    user: &LoginName,
    systems: &OnWhichSystem,
    config: &MgmtConfig,
    ldap_credentials: impl LdapCredential,
    ssh_credentials: &impl SshCredentials,
) -> AppResult {
    if !systems.ldap() && !systems.slurm() && !systems.dirs() {
        anyhow::bail!("Select at least one of --ldap true, --slurm true or --dirs true");
    }

    println!("User: {user}");
    let mut errors = ResultAccumulator::new(format!("Incomplete details for {user}"));
    if systems.ldap() {
        let result = LdapSession::from_ldap_readonly_config(config, ldap_credentials)
            .and_then(|mut session| ldap::show_user(user, &mut session));
        if let Err(error) = result {
            errors.add_err(format!("LDAP: {error:#}"));
        }
    }
    if systems.slurm() {
        let session = SshConnection::from_head_node(config, ssh_credentials.clone());
        if let Err(error) = slurm::show_user(user, config, &session) {
            errors.add_err(format!("Slurm: {error:#}"));
        }
    }
    if systems.dirs() {
        if let Err(error) = quota::user_quota(user, None, None, config, ssh_credentials) {
            errors.add_err(format!("Quotas: {error:#}"));
        }
    }
    errors.into()
}

/// # Errors
///
/// - When listing users fails. See [`perform_action_on_context`].
/// - When the execution of the Slurm command fails. See [`slurm::list_users`].
/// - When the execution of the LDAP command fails. See [`ldap::list_ldap_users`].
pub fn print_list_of_users_to_stdout<T, C>(
    config: &MgmtConfig,
    on_which_sys: &OnWhichSystem,
    simple_output_ldap: bool,
    ldap_credentials: T,
    credentials: C,
) -> AppResult
where
    T: LdapCredential,
    C: SshCredentials,
{
    perform_action_context_no_dirs(
        on_which_sys,
        config,
        ldap_credentials,
        &credentials,
        true,
        |ldap_session| {
            let ldap_config = ldap_session.config();
            let search_result_data = ldap::list_ldap_users(ldap_config)?;

            let output = if simple_output_ldap {
                text_list_output::ldap_simple_output(&search_result_data)
            } else {
                text_list_output::ldap_search_to_pretty_table(&search_result_data)
            };
            println!("{}", &output);
            Ok(())
        },
        |ssh_connection| {
            let output = slurm::list_users(config, ssh_connection, false)?;
            println!("{}", output);
            Ok(())
        },
    )?;

    Ok(())
}

/// Performs an action on all the three systems on the cluster.
///
/// - LDAP
/// - Slurm
/// - Directory management
///
/// # Errors
///
/// - If getting of credentials for LDAP fails. See [`LdapSession::new`]
/// - If establishing the ssh connection fails
/// - If one of three actions fails `on_ldap_action`, `on_slurm_action` or `on_dir_action`.
pub fn perform_action_on_context<T, C>(
    on_which_sys: &OnWhichSystem,
    config: &MgmtConfig,
    ldap_credentials: T,
    ssh_credentials: &C,
    on_ldap_action: impl FnOnce(&mut LdapSession<T>) -> AppResult,
    on_slurm_action: impl FnOnce(&SshConnection<C>) -> AppResult,
    mut on_dir_action: impl FnMut(&SshConnection<C>) -> AppResult,
) -> AppResult
where
    T: LdapCredential,
    C: SshCredentials,
{
    if on_which_sys.ldap() {
        let mut ldap_session = LdapSession::new(config, ldap_credentials)?;
        ldap_session.establish_connection()?;
        on_ldap_action(&mut ldap_session)?;
    }

    if on_which_sys.slurm() || on_which_sys.dirs() {
        let ssh_session = SshConnection::from_head_node(config, ssh_credentials.clone());
        ssh_session.establish_connection()?;
        if on_which_sys.slurm() {
            on_slurm_action(&ssh_session)?;
        }

        if on_which_sys.dirs() {
            on_dir_action(&ssh_session)?;
        }
    }

    Ok(())
}

/// Same as [`perform_action_on_context`] except no directory management is performed.
fn perform_action_context_no_dirs<T, C>(
    on_which_sys: &OnWhichSystem,
    config: &MgmtConfig,
    ldap_credentials: T,
    ssh_credentials: &C,
    readonly: bool,
    on_ldap_action: impl FnOnce(&mut LdapSession<T>) -> AppResult,
    on_slurm_action: impl FnOnce(&SshConnection<C>) -> AppResult,
) -> AppResult
where
    T: LdapCredential,
    C: SshCredentials,
{
    let ssh_session = SshConnection::from_head_node(config, ssh_credentials.clone());
    let ldap_session = on_which_sys
        .ldap()
        .then(|| {
            if readonly {
                LdapSession::from_ldap_readonly_config(config, ldap_credentials)
            } else {
                LdapSession::new(config, ldap_credentials)
            }
        })
        .transpose()?;

    if on_which_sys.slurm() {
        ssh_session.establish_connection()?;
    }

    if let Some(mut ldap_session) = ldap_session {
        ldap_session.establish_connection()?;
        on_ldap_action(&mut ldap_session)?;
    }

    if on_which_sys.slurm() {
        on_slurm_action(&ssh_session)?;
    }

    Ok(())
}
