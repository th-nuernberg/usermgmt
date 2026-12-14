#![deny(clippy::unwrap_used)]
#![forbid(unsafe_code)]

use clap::Parser;
use cli_ssh_credential::CliSshCredential;
use ldap_cli_credential::LdapCliCredential;
use log::error;
use std::process::ExitCode;
use usermgmt_lib::cli::{self, Commands, GeneralArgs, OnWhichSystem};
use usermgmt_lib::config::{self};
use usermgmt_lib::{operations, prelude::*, quota, ChangesToUser, Entity};

mod admin_passwords;
mod cli_ssh_credential;
mod cli_user_input;
mod ldap_cli_credential;
mod user_input;
fn main() -> ExitCode {
    usermgmt_lib::app_panic_hook::set_app_panic_hook();
    // Logger handler in variable so background thread for file logging is not stopped until the
    // application terminates.
    let _keep_logger_handler = usermgmt_lib::logging::set_up_logging(env!("CARGO_PKG_NAME"))
        .expect("Failed to initialize logger");

    if let Err(error) = execute_command() {
        error!("Error: {:?}", error);
        return ExitCode::FAILURE;
    };

    ExitCode::SUCCESS
}

fn execute_command() -> AppResult {
    let args = GeneralArgs::parse();
    if matches!(args.command, Commands::Quota { .. } | Commands::Show { .. })
        && std::env::var_os("RUST_LOG").is_none()
    {
        log::set_max_level(log::LevelFilter::Error);
    }
    run_mgmt(args)
}

/// Main function that handles user management
///
/// # Errors
///
/// - When LDAP or SSH session could not be established due to connection problems or invalid
///  credentials.
/// - When some arguments in CLI, parameter `args`, for action are not valid.
pub fn run_mgmt(args: cli::GeneralArgs) -> AppResult {
    match args.command {
        Commands::GenerateConfig => {
            // Print config to stdout.
            println!("{}", config::config_for_save())
        }
        Commands::Add {
            to_add,
            on_which_sys,
        } => {
            let (config, ldap_password) = admin_passwords::load_config(args.config_file)?;
            let ldap_credential = LdapCliCredential::new(&config, ldap_password);
            let on_which_sys = &OnWhichSystem::from_config_for_all(&config, &on_which_sys);
            let cli_ssh_credential = CliSshCredential::new(&config, on_which_sys.ssh_path());
            operations::add_user(
                to_add,
                on_which_sys,
                &config,
                ldap_credential,
                cli_ssh_credential,
            )?
        }
        Commands::Modify { data, on_which_sys } => {
            let (config, ldap_password) = admin_passwords::load_config(args.config_file)?;
            let ldap_credential = LdapCliCredential::new(&config, ldap_password);
            let on_which_sys = &OnWhichSystem::from_config_for_slurm_ldap(&config, &on_which_sys);
            let cli_ssh_credential = CliSshCredential::new(&config, on_which_sys.ssh_path());
            let data = Entity::new_modifiable_conf(data, &config)?;
            let data = ChangesToUser::try_new(data)?;
            operations::modify_user(
                data,
                on_which_sys,
                &config,
                ldap_credential,
                cli_ssh_credential,
            )?
        }
        Commands::Delete { user, on_which_sys } => {
            let (config, ldap_password) = admin_passwords::load_config(args.config_file)?;
            let ldap_credential = LdapCliCredential::new(&config, ldap_password);
            let on_which_sys = &OnWhichSystem::from_config_for_all(&config, &on_which_sys);
            let cli_ssh_credential = CliSshCredential::new(&config, on_which_sys.ssh_path());
            operations::delete_user(
                user.as_ref(),
                on_which_sys,
                &config,
                ldap_credential,
                cli_ssh_credential,
            )?;
        }
        Commands::Show { user, on_which_sys } => {
            let config = config::load_config(args.config_file)?.config;
            let systems = OnWhichSystem::from_config_for_all(&config, &on_which_sys);
            operations::show_user(
                &user,
                &systems,
                &config,
                LdapCliCredential::new(&config, None),
                &CliSshCredential::new(&config, systems.ssh_path()),
            )?;
        }
        Commands::Quota {
            user,
            target,
            soft,
            hard,
            ssh_path,
        } => {
            let config = config::load_config(args.config_file)?.config;
            quota::user_quota(
                &user,
                target.as_ref().map(|name| name.as_ref().as_str()),
                soft.zip(hard),
                &config,
                &CliSshCredential::new(&config, &ssh_path),
            )?;
        }
        Commands::List {
            on_which_sys,
            simple_output_for_ldap,
        } => {
            let config = config::load_config(args.config_file)?.config;
            let ldap_credential = LdapCliCredential::new(&config, None);
            let on_which_sys = &OnWhichSystem::from_config_for_slurm_ldap(&config, &on_which_sys);
            let cli_ssh_credential = CliSshCredential::new(&config, on_which_sys.ssh_path());
            operations::print_list_of_users_to_stdout(
                &config,
                on_which_sys,
                simple_output_for_ldap.unwrap_or(false),
                ldap_credential,
                cli_ssh_credential,
            )?
        }
    };

    Ok(())
}
