//! Command line interface-related functionality.

use super::settings::Settings;
use super::{BootstrapResult, ServiceInfo};
use anyhow::anyhow;
use clap::Command;
use clap::error::ErrorKind;
use std::ffi::OsString;

pub use clap::{Arg, ArgAction, ArgMatches};

const GENERATE_CONFIG_OPT_ID: &str = "generate";
const USE_CONFIG_OPT_ID: &str = "config";
#[cfg(feature = "settings-env")]
const USE_ENV_OPT_ID: &str = "env";

/// A command line interface (CLI) helper that takes care of the command line arguments parsing
/// basics.
///
/// Foundations-based services are expected to primarily use [`Settings`] for its configuration. This
/// helper takes care of setting up CLI with the provided [`ServiceInfo`] and service configuration
/// parsing.
///
/// By default the following command line options are added:
///
/// - `-c`, `--config` - specifies an existing configuration file for the service.
/// - `-e`, `--env` - specifies the prefix of the environment variables to read the service
///   configuration from, see [`from_env`]. Can't be used together with `--config`. Requires the
///   `settings-env` feature.
/// - `-g`, `--generate` - generates a new default configuration file for the service.
/// - `-h`, `--help` - prints CLI help information and exits.
/// - `-v`, `--version` - prints the service version and exits.
///
/// Additional arguments can be added via `custom_args` argument of the [`Cli::new`] function.
///
/// [`Settings`]: crate::settings::Settings
/// [`from_env`]: https://docs.rs/foundations/latest/foundations/settings/fn.from_env.html
pub struct Cli<S: Settings> {
    /// Parsed service settings.
    pub settings: S,

    /// Parsed service arguments.
    pub arg_matches: ArgMatches,
}

impl<S: Settings> Cli<S> {
    /// Bootstraps a new command line interface (CLI) for the service.
    ///
    /// `custom_args` argument can be used to add extra service-specific arguments to the CLI.
    ///
    /// The function will implicitly print relevant information and exit the process if
    /// `--help` or `--version` command line options are specified.
    ///
    /// Any command line parsing errors are intentionally propagated as a [`BootstrapResult`],
    /// so they can be reported to a panic handler (e.g. [Sentry]) if the service uses one.
    ///
    /// [Sentry]: https://sentry.io/
    pub fn new(service_info: &ServiceInfo, custom_args: Vec<Arg>) -> BootstrapResult<Self> {
        Self::new_from_os_args(service_info, custom_args, std::env::args_os())
    }

    /// Bootstraps a new command line interface (CLI) for the service with the provided `os_args`.
    ///
    /// This method is the same as [`Cli::new`], but accepts source OS arguments instead of taking
    /// them fron [`std::env::args_os`].
    ///
    /// Useful for testing purposes.
    pub fn new_from_os_args(
        service_info: &ServiceInfo,
        custom_args: Vec<Arg>,
        os_args: impl IntoIterator<Item = impl Into<OsString> + Clone>,
    ) -> BootstrapResult<Self> {
        let mut cmd = Command::new(service_info.name)
            .version(service_info.version)
            .author(service_info.author)
            .about(service_info.description)
            .arg(
                Arg::new(USE_CONFIG_OPT_ID)
                    .required_unless_present(GENERATE_CONFIG_OPT_ID)
                    .action(ArgAction::Append)
                    .long("config")
                    .short('c')
                    .help("Specifies the config to run the service with"),
            )
            .arg(
                Arg::new(GENERATE_CONFIG_OPT_ID)
                    .action(ArgAction::Set)
                    .long("generate")
                    .short('g')
                    .help("Generates a new default config for the service"),
            );

        #[cfg(feature = "settings-env")]
        {
            cmd = cmd
                .mut_arg(USE_CONFIG_OPT_ID, |arg| {
                    arg.required_unless_present_any([GENERATE_CONFIG_OPT_ID, USE_ENV_OPT_ID])
                })
                .arg(
                    Arg::new(USE_ENV_OPT_ID)
                        .action(ArgAction::Set)
                        .long("env")
                        .short('e')
                        .value_name("PREFIX")
                        .conflicts_with(USE_CONFIG_OPT_ID)
                        .help("Reads the config from environment variables with the prefix"),
                );
        }

        for arg in custom_args {
            cmd = cmd.arg(arg);
        }

        let arg_matches = get_arg_matches(cmd, os_args)?;
        let settings = get_settings(&arg_matches)?;

        Ok(Self {
            settings,
            arg_matches,
        })
    }
}

fn get_arg_matches(
    cmd: Command,
    os_args: impl IntoIterator<Item = impl Into<OsString> + Clone>,
) -> BootstrapResult<ArgMatches> {
    cmd.try_get_matches_from(os_args).map_err(|e| {
        let kind = e.kind();

        // NOTE: print info and terminate the process
        if kind == ErrorKind::DisplayHelp || kind == ErrorKind::DisplayVersion {
            e.exit();
        }

        // NOTE: otherwise propagate as an error, so it can be captured by a panic handler
        // if necesary (e.g. Sentry).
        e.into()
    })
}

fn get_settings<S: Settings>(arg_matches: &ArgMatches) -> BootstrapResult<S> {
    if let Some(path) = arg_matches.get_one::<String>(GENERATE_CONFIG_OPT_ID) {
        let settings = S::default();

        crate::settings::to_yaml_file(&settings, path)?;

        return Ok(settings);
    }

    if let Some(paths) = arg_matches.get_many::<String>(USE_CONFIG_OPT_ID) {
        return crate::settings::from_files(paths.map(|p| p.as_str())).map_err(|e| anyhow!(e));
    }

    #[cfg(feature = "settings-env")]
    if let Some(prefix) = arg_matches.get_one::<String>(USE_ENV_OPT_ID) {
        return crate::settings::from_env(prefix);
    }

    unreachable!("clap should require config options to be present")
}
