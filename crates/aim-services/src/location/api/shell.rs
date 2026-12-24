//! `cmd location` (`LocationShellCommand`): the commands call the service
//! as the caller of the shell command, in the name of the system.

use super::*;
use crate::java;
use crate::shell::ShellCommand;

/// `DEFAULT_TEST_LOCATION_ACCURACY`.
const DEFAULT_TEST_LOCATION_ACCURACY: f32 = 100.0;
/// `UserHandle.USER_CURRENT_OR_SELF`.
const USER_CURRENT_OR_SELF: i32 = -3;

/// What a command threw, as `toString` prints it.
type Thrown = String;

fn illegal_argument(message: String) -> Thrown {
    format!("java.lang.IllegalArgumentException: {message}")
}

fn thrown(e: Exception) -> Thrown {
    java::exception(&e)
}

impl LocationManagerService {
    pub(super) fn shell_command(&self, caller: Caller, mut c: ShellCommand) {
        let result = self.on_command(caller, &mut c).unwrap_or_else(|e| {
            c.exception(&e);
            -1
        });
        c.finish(result);
    }

    fn on_command(&self, caller: Caller, c: &mut ShellCommand) -> std::result::Result<i32, Thrown> {
        match c.command().map(str::to_string).as_deref() {
            Some("is-location-enabled") => {
                let user = user_option(c)?;
                let enabled = self
                    .location_enabled_for_user(caller, user)
                    .map_err(thrown)?;
                c.println(&enabled.to_string());
            }
            Some("set-location-enabled") => {
                let enabled = boolean(c)?;
                let user = user_option(c)?;
                self.set_location_enabled_for_user(caller, enabled, user)
                    .map_err(thrown)?;
            }
            Some(
                "is-adas-gnss-location-enabled"
                | "set-adas-gnss-location-enabled"
                | "set-automotive-gnss-suspended"
                | "is-automotive-gnss-suspended",
            ) => {
                return Err(
                    "java.lang.IllegalStateException: command only recognized on automotive \
                     devices"
                        .into(),
                );
            }
            Some("providers") => {
                let command = c.next_arg_required()?;
                match command.as_str() {
                    "add-test-provider" => self.shell_add_test_provider(caller, c)?,
                    "remove-test-provider" => self
                        .remove_test_provider(
                            caller,
                            ilm::RemoveTestProvider {
                                provider: Some(c.next_arg_required()?),
                                package_name: package(),
                                attribution_tag: tag(),
                            },
                        )
                        .map_err(thrown)?,
                    "set-test-provider-enabled" => self
                        .set_test_provider_enabled(
                            caller,
                            ilm::SetTestProviderEnabled {
                                provider: Some(c.next_arg_required()?),
                                enabled: boolean(c)?,
                                package_name: package(),
                                attribution_tag: tag(),
                            },
                        )
                        .map_err(thrown)?,
                    "set-test-provider-location" => self.shell_set_location(caller, c)?,
                    "send-extra-command" => {
                        c.next_arg_required()?; // the provider
                        c.next_arg_required()?; // the command
                        self.check_extra_command(caller).map_err(thrown)?;
                    }
                    other => return Ok(c.default_command(Some(other), HELP)),
                }
            }
            other => return Ok(c.default_command(other, HELP)),
        }
        Ok(0)
    }

    fn shell_add_test_provider(
        &self,
        caller: Caller,
        c: &mut ShellCommand,
    ) -> std::result::Result<(), Thrown> {
        let name = c.next_arg_required()?;
        let mut p = ProviderProperties::with(parcels::POWER_USAGE_LOW, parcels::ACCURACY_FINE);
        let mut tags = Vec::new();
        while let Some(option) = c.next_option()? {
            match option.as_str() {
                "--requiresNetwork" => p.has_network_requirement = true,
                "--requiresSatellite" => p.has_satellite_requirement = true,
                "--requiresCell" => p.has_cell_requirement = true,
                "--hasMonetaryCost" => p.has_monetary_cost = true,
                "--supportsAltitude" => p.has_altitude_support = true,
                "--supportsSpeed" => p.has_speed_support = true,
                "--supportsBearing" => p.has_bearing_support = true,
                "--powerRequirement" => {
                    p.power_usage = java::parse_int(&c.next_arg_required()?)?;
                }
                "--accuracy" => p.accuracy = java::parse_int(&c.next_arg_required()?)?,
                "--extraAttributionTags" => {
                    tags = env::java_split(&c.next_arg_required()?, ',')
                        .into_iter()
                        .map(|t| Some(t.to_string()))
                        .collect();
                }
                _ => {
                    return Err(illegal_argument(format!(
                        "Received unexpected option: {option}"
                    )));
                }
            }
        }
        for (what, value, last) in [
            ("powerUsage", p.power_usage, 3),
            ("accuracy", p.accuracy, 2),
        ] {
            if !(1..=last).contains(&value) {
                return Err(illegal_argument(format!(
                    "{what} is out of range of [1, {last}] (too {})",
                    if value < 1 { "low" } else { "high" }
                )));
            }
        }
        self.add_test_provider(
            caller,
            ilm::AddTestProvider {
                name: Some(name),
                properties: Some(p),
                location_tags: Some(tags),
                package_name: package(),
                attribution_tag: tag(),
            },
        )
        .map_err(thrown)
    }

    fn shell_set_location(
        &self,
        caller: Caller,
        c: &mut ShellCommand,
    ) -> std::result::Result<(), Thrown> {
        let provider = c.next_arg_required()?;
        let mut l = Location {
            provider: Some(provider.clone()),
            fields: parcels::HAS_HORIZONTAL_ACCURACY,
            accuracy: DEFAULT_TEST_LOCATION_ACCURACY,
            time_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as i64),
            elapsed_realtime_ns: now_ns(),
            ..Location::default()
        };
        let mut placed = false;
        while let Some(option) = c.next_option()? {
            let argument = match option.as_str() {
                "--location" | "--accuracy" | "--time" => c.next_arg_required()?,
                _ => return Err(illegal_argument(format!("Unknown option: {option}"))),
            };
            match option.as_str() {
                "--location" => {
                    let parts = env::java_split(&argument, ',');
                    let [latitude, longitude] = parts[..] else {
                        return Err(illegal_argument(format!(
                            "Location argument must be in the form of \
                             \"<LATITUDE>,<LONGITUDE>\", not [{}]",
                            parts.join(", ")
                        )));
                    };
                    l.latitude = java::parse_float(latitude)?;
                    l.longitude = java::parse_float(longitude)?;
                    placed = true;
                }
                "--accuracy" => l.accuracy = java::parse_float(&argument)?,
                _ => l.time_ms = java::parse_int(&argument)?,
            }
        }
        if !placed {
            return Err(illegal_argument("Option \"--location\" is required".into()));
        }
        self.set_test_provider_location(
            caller,
            ilm::SetTestProviderLocation {
                provider: Some(provider),
                location: Some(l),
                package_name: package(),
                attribution_tag: tag(),
            },
        )
        .map_err(thrown)
    }
}

/// `mContext.getOpPackageName()`.
fn package() -> Option<String> {
    Some("android".into())
}

/// `mContext.getAttributionTag()`.
fn tag() -> Option<String> {
    Some(ATTRIBUTION_TAG.into())
}

/// `Boolean.parseBoolean(getNextArgRequired())`.
fn boolean(c: &mut ShellCommand) -> std::result::Result<bool, Thrown> {
    Ok(c.next_arg_required()?.eq_ignore_ascii_case("true"))
}

/// The options of a command that takes `--user`.
fn user_option(c: &mut ShellCommand) -> std::result::Result<i32, Thrown> {
    let mut user = USER_CURRENT_OR_SELF;
    while let Some(option) = c.next_option()? {
        if option != "--user" {
            return Err(illegal_argument(format!("Unknown option: {option}")));
        }
        let argument = c.next_arg_required()?;
        // `UserHandle.parseUserArg`.
        user = match argument.as_str() {
            "all" => env::USER_ALL,
            "current" | "cur" => env::USER_CURRENT,
            _ => argument
                .parse()
                .map_err(|_| illegal_argument(format!("Bad user number: {argument}")))?,
        };
    }
    Ok(user)
}

/// `LocationShellCommand.onHelp`, without the automotive commands.
const HELP: &str = "\
Location service commands:
  help or -h
    Print this help text.
  is-location-enabled [--user <USER_ID>]
    Gets the master location switch enabled state. If no user is specified,
    the current user is assumed.
  set-location-enabled true|false [--user <USER_ID>]
    Sets the master location switch enabled state. If no user is specified,
    the current user is assumed.
  providers
    The providers command is followed by a subcommand, as listed below:

    add-test-provider <PROVIDER> [--requiresNetwork] [--requiresSatellite]
      [--requiresCell] [--hasMonetaryCost] [--supportsAltitude]
      [--supportsSpeed] [--supportsBearing]
      [--powerRequirement <POWER_REQUIREMENT>]
      [--extraAttributionTags <TAG>,<TAG>,...]
      Add the given test provider. Requires MOCK_LOCATION permissions which
      can be enabled by running \"adb shell appops set <uid>
      android:mock_location allow\". There are optional flags that can be
      used to configure the provider properties and additional arguments. If
      no flags are included, then default values will be used.
    remove-test-provider <PROVIDER>
      Remove the given test provider.
    set-test-provider-enabled <PROVIDER> true|false
      Sets the given test provider enabled state.
    set-test-provider-location <PROVIDER> --location <LATITUDE>,<LONGITUDE>
      [--accuracy <ACCURACY>] [--time <TIME>]
      Set location for given test provider. Accuracy and time are optional.
    send-extra-command <PROVIDER> <COMMAND>
      Sends the given extra command to the given provider.

      Common commands that may be supported by the gps provider, depending on
      hardware and software configurations:
        delete_aiding_data - requests deletion of any predictive aiding data
        force_time_injection - requests NTP time injection
        force_psds_injection - requests predictive aiding data injection
        request_power_stats - requests GNSS power stats update
";
