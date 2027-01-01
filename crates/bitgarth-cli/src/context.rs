//! Shared command context: the selected login, API calls, and CLI errors.

use std::fmt;

use reqwest::Method;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::args::GlobalArgs;
use crate::client::{BitGarthClient, ClientError, ServerOrigin};
use crate::profiles::{Profile, ProfileError, ProfileSelectionError, ProfileStore};

pub(crate) struct Context {
    global: GlobalArgs,
    explicit_profile: bool,
    terminal: bool,
}

impl Context {
    pub(crate) fn new(global: GlobalArgs, explicit_profile: bool, terminal: bool) -> Self {
        Self {
            global,
            explicit_profile,
            terminal,
        }
    }

    pub(crate) fn json(&self) -> bool {
        self.global.json
    }

    pub(crate) fn profile_name(&self) -> Option<&str> {
        self.global.profile.as_deref()
    }

    /// Connect using the selected saved login.
    pub(crate) fn session(&self) -> Result<Session, CliError> {
        self.selected_session(false)
    }

    /// Require an explicit logout target when more than one profile is saved.
    pub(crate) fn logout_session(&self) -> Result<Session, CliError> {
        self.selected_session(true)
    }

    fn selected_session(&self, logout: bool) -> Result<Session, CliError> {
        let store = ProfileStore::load()?;
        if logout && !self.explicit_profile && store.profiles().len() > 1 {
            return Err(self.selection_error(&store, ProfileSelectionError::Multiple, logout));
        }
        let profile = store
            .into_selected(self.profile_name())
            .map_err(|(reason, store)| self.selection_error(&store, reason, logout))?;
        Session::connect(profile)
    }

    fn selection_error(
        &self,
        store: &ProfileStore,
        reason: ProfileSelectionError,
        logout: bool,
    ) -> CliError {
        let selector = if reason == ProfileSelectionError::Unknown
            && (self.terminal || self.explicit_profile)
        {
            self.global.profile.clone()
        } else {
            None
        };
        let choices = if self.terminal {
            store.choice_lines()
        } else {
            Vec::new()
        };
        CliError::ProfileSelection {
            reason,
            selector,
            choices,
            logout,
        }
    }

    /// Print a JSON value to stdout, pretty and newline-terminated.
    pub(crate) fn print_json(&self, value: &Value) -> Result<(), CliError> {
        let text = serde_json::to_string_pretty(value)
            .map_err(|_| CliError::Failed("could not encode JSON output".to_owned()))?;
        println!("{text}");
        Ok(())
    }
}

pub(crate) struct Session {
    pub(crate) profile: Profile,
    client: BitGarthClient,
}

impl Session {
    pub(crate) fn connect(profile: Profile) -> Result<Self, CliError> {
        let origin = ServerOrigin::parse(
            profile.canonical_origin().as_str(),
            profile.allows_insecure_http(),
        )?;
        let client = BitGarthClient::new(origin)?;
        Ok(Self { profile, client })
    }

    pub(crate) fn call(
        &self,
        method: Method,
        path: &[&str],
        query: &[(&str, String)],
        body: Option<&Value>,
    ) -> Result<Value, CliError> {
        self.client
            .request(self.profile.client_key(), method, path, query, body)
            .map_err(|error| self.explain(error))
    }

    pub(crate) fn get(&self, path: &[&str], query: &[(&str, String)]) -> Result<Value, CliError> {
        self.call(Method::GET, path, query, None)
    }

    pub(crate) fn send(
        &self,
        method: Method,
        path: &[&str],
        body: &Value,
    ) -> Result<Value, CliError> {
        self.call(method, path, &[], Some(body))
    }

    pub(crate) fn delete(&self, path: &[&str]) -> Result<Value, CliError> {
        self.call(Method::DELETE, path, &[], None)
    }

    pub(crate) fn origin(&self) -> &str {
        self.profile.canonical_origin().as_str()
    }

    fn explain(&self, error: ClientError) -> CliError {
        let name = self.profile.name().to_owned();
        match error.status() {
            Some(401) => CliError::Unauthorized { profile: name },
            Some(403) => CliError::Denied {
                message: error.to_string(),
                read_only: self.profile.permission() != "full",
                profile: name,
                origin: self.origin().to_owned(),
            },
            Some(_) => CliError::Api {
                message: error.to_string(),
                details: error.field_messages(),
                status: error.status(),
            },
            None => CliError::Failed(error.to_string()),
        }
    }
}

/// Decode a JSON value into a typed view, explaining version skew on failure.
pub(crate) fn decode<T: DeserializeOwned>(value: Value) -> Result<T, CliError> {
    serde_json::from_value(value).map_err(|error| {
        CliError::Failed(format!(
            "unexpected response from the server ({error}); the server and CLI versions may differ"
        ))
    })
}

#[derive(Debug)]
pub(crate) enum CliError {
    /// Invalid arguments or input; exit code 2.
    Usage(String),
    Unmatched {
        selector: String,
        noun: &'static str,
        list_command: &'static str,
    },
    Ambiguous {
        selector: String,
        noun: &'static str,
        choices: Vec<String>,
        list_command: &'static str,
    },
    /// No usable saved login, or a required logout selector was omitted.
    ProfileSelection {
        reason: ProfileSelectionError,
        selector: Option<String>,
        choices: Vec<String>,
        logout: bool,
    },
    /// The server rejected the Client Key; exit code 4.
    Unauthorized {
        profile: String,
    },
    /// The login lacks permission for this action; exit code 4.
    Denied {
        message: String,
        read_only: bool,
        profile: String,
        origin: String,
    },
    /// The server refused the request; exit code 1.
    Api {
        message: String,
        details: Vec<String>,
        status: Option<u16>,
    },
    /// Anything else that went wrong; exit code 1.
    Failed(String),
    Cancelled,
}

impl CliError {
    pub(crate) fn exit_code(&self) -> i32 {
        match self {
            Self::Usage(_)
            | Self::Unmatched { .. }
            | Self::Ambiguous { .. }
            | Self::ProfileSelection {
                reason: ProfileSelectionError::Multiple,
                logout: true,
                ..
            } => 2,
            Self::ProfileSelection { .. } | Self::Unauthorized { .. } | Self::Denied { .. } => 4,
            Self::Api { .. } | Self::Failed(_) | Self::Cancelled => 1,
        }
    }

    pub(crate) fn details(&self) -> &[String] {
        match self {
            Self::Api { details, .. } => details,
            _ => &[],
        }
    }

    pub(crate) fn choices(&self) -> &[String] {
        match self {
            Self::ProfileSelection { choices, .. } | Self::Ambiguous { choices, .. } => choices,
            _ => &[],
        }
    }

    pub(crate) fn usage(&self) -> Option<&'static str> {
        match self {
            Self::ProfileSelection {
                reason: ProfileSelectionError::Empty,
                ..
            } => None,
            Self::ProfileSelection { logout: true, .. } => {
                Some("bitgarth auth logout --profile <NAME>")
            }
            Self::ProfileSelection { .. } => Some("bitgarth --profile <NAME> <COMMAND>"),
            _ => None,
        }
    }

    pub(crate) fn hint(&self) -> Option<String> {
        match self {
            Self::ProfileSelection { reason: ProfileSelectionError::Empty, .. } => {
                Some("Pair this computer with `bitgarth auth login <URL>`; see `bitgarth auth login --help`.".to_owned())
            }
            Self::ProfileSelection { .. } => Some("List saved profiles with `bitgarth auth status`.".to_owned()),
            Self::Unmatched { list_command, .. } => Some(format!("See `{list_command}`.")),
            Self::Ambiguous { list_command, .. } => Some(format!("Use the ID from `{list_command}`.")),
            Self::Unauthorized { profile } => Some(format!(
                "Log in again with `bitgarth auth logout --local-only --profile {profile}` followed by `bitgarth auth login`."
            )),
            Self::Denied {
                read_only: true,
                profile,
                origin,
                ..
            } => {
                let insecure = if origin.starts_with("http://") {
                    " --allow-insecure-http"
                } else {
                    ""
                };
                Some(format!(
                    "Profile {profile} is read-only. Run `bitgarth auth logout --profile {profile}`, then `bitgarth auth login {origin} --profile {profile}{insecure}` to pair with full access."
                ))
            }
            Self::Api {
                status: Some(404), ..
            } => Some("List what exists with `bitgarth wallet list` or `bitgarth account list`.".to_owned()),
            _ => None,
        }
    }

    pub(crate) fn is_status(&self, code: u16) -> bool {
        matches!(self, Self::Api { status: Some(status), .. } if *status == code)
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(message) | Self::Failed(message) => formatter.write_str(message),
            Self::Unmatched { selector, noun, .. } => {
                write!(formatter, "no {noun} matches \"{selector}\"")
            }
            Self::Ambiguous { selector, noun, .. } => {
                write!(formatter, "\"{selector}\" matches several {noun}s")
            }
            Self::ProfileSelection {
                reason, selector, ..
            } => match selector {
                Some(selector) => write!(formatter, "{reason}: {selector}"),
                None => reason.fmt(formatter),
            },
            Self::Unauthorized { profile } => write!(
                formatter,
                "The server no longer accepts profile {profile}: it was revoked, expired, or its account was deleted."
            ),
            Self::Denied { message, .. } | Self::Api { message, .. } => {
                formatter.write_str(message)
            }
            Self::Cancelled => formatter.write_str("Cancelled."),
        }
    }
}

impl From<ClientError> for CliError {
    fn from(error: ClientError) -> Self {
        Self::Failed(error.to_string())
    }
}

impl From<ProfileError> for CliError {
    fn from(error: ProfileError) -> Self {
        Self::Failed(error.to_string())
    }
}

impl From<std::io::Error> for CliError {
    fn from(error: std::io::Error) -> Self {
        Self::Failed(format!("terminal I/O failed: {error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::{Context, GlobalArgs, ProfileSelectionError, ProfileStore};
    use crate::profiles::{Profile, SecretClientKey};

    #[test]
    fn logout_selection_only_shows_profile_choices_on_terminal_stderr()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut store = ProfileStore::empty();
        for name in ["work", "home"] {
            store.insert(Profile::new(
                name.to_owned(),
                url::Url::parse("https://example.com/")?,
                name.to_owned(),
                SecretClientKey::from_bytes(&[0; 32]),
                "full",
                false,
            )?)?;
        }
        assert!(store.set_default("home"));
        for terminal in [false, true] {
            let context = Context::new(
                GlobalArgs {
                    json: true,
                    profile: None,
                },
                false,
                terminal,
            );
            let error = context.selection_error(&store, ProfileSelectionError::Multiple, true);
            if terminal {
                assert_eq!(error.choices(), ["home (default)", "work"]);
            } else {
                assert!(error.choices().is_empty());
            }
        }
        Ok(())
    }
}
