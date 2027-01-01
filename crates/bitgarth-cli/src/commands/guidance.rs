//! Read-only suggestions after strict parsing reports a missing argument.

use std::ffi::OsString;

use clap::parser::ValueSource;
use clap::{ArgMatches, CommandFactory as _, ValueEnum as _};
use jiff::Timestamp;
use serde_json::Value;

use crate::args::{Args, GlobalArgs, SecretName, SettingKey};
use crate::context::{CliError, Context, Session, decode};
use crate::model::{Account, PriceHistory, Secrets, Wallets};
use crate::profiles::{ProfileSelectionError, ProfileStore};
use crate::ui::terminal_text;

use super::account::{is_manual_account, latest_assertions};
use super::prices::{price_times, price_window_start, quote_currency};
use super::settings::{secret_configured, setting_values};
use super::{find_account, load_wallets};

enum Choice {
    Profiles,
    Wallets,
    MoveDestination(String),
    Accounts(AccountKind),
    ManualAsset,
    BalanceDates(String),
    HeldAssets,
    PriceTimes {
        asset: String,
        currency: Option<String>,
    },
    SettingGet,
    SettingSet,
    SettingValue(SettingKey),
    SettingUnset,
    SecretSet,
    SecretDelete,
}

enum AccountKind {
    Any,
    Native,
    Manual,
    Bitcoin,
}

pub(crate) fn missing(argv: &[OsString], terminal: bool) -> Vec<String> {
    let Ok(matches) = Args::command()
        .ignore_errors(true)
        .try_get_matches_from(argv)
    else {
        return Vec::new();
    };
    let Some(choice) = classify(&matches) else {
        return Vec::new();
    };

    render(&choice, terminal, |choice| match choice {
        Choice::Profiles => Ok(profiles(&ProfileStore::load()?)),
        choice => discover(
            choice,
            &guidance_context(&matches)?.session()?,
            Timestamp::now(),
        ),
    })
}

fn classify(matches: &ArgMatches) -> Option<Choice> {
    let (group, matches) = matches.subcommand()?;
    let (command, matches) = matches.subcommand()?;
    match (group, command) {
        ("auth", "switch") if !matches.contains_id("name") => Some(Choice::Profiles),
        ("auth", "rename") if !matches.contains_id("old") => Some(Choice::Profiles),
        ("wallet", "view" | "rename" | "delete") | ("report", "wallet")
            if !matches.contains_id("wallet") =>
        {
            Some(Choice::Wallets)
        }
        ("account", "view" | "rename" | "delete" | "move" | "transactions")
            if !matches.contains_id("account") =>
        {
            Some(Choice::Accounts(AccountKind::Any))
        }
        ("account", "move") if !matches.contains_id("to") && !matches.contains_id("new_wallet") => {
            matches
                .get_one::<String>("account")
                .cloned()
                .map(Choice::MoveDestination)
        }
        ("account", "addresses") if !matches.contains_id("account") => {
            Some(Choice::Accounts(AccountKind::Native))
        }
        ("account", "set-balance" | "unset-balance") if !matches.contains_id("account") => {
            Some(Choice::Accounts(AccountKind::Manual))
        }
        ("account", "unset-balance") if !matches.contains_id("date") => matches
            .get_one::<String>("account")
            .cloned()
            .map(Choice::BalanceDates),
        ("export", "transactions") if !matches.contains_id("account") => {
            Some(Choice::Accounts(AccountKind::Bitcoin))
        }
        ("account", "add")
            if matches
                .subcommand_matches("manual")
                .is_some_and(|manual| !manual.contains_id("asset")) =>
        {
            Some(Choice::ManualAsset)
        }
        ("price", "set" | "delete") if !matches.contains_id("asset") => Some(Choice::HeldAssets),
        ("price", "delete") if !matches.contains_id("at") => Some(Choice::PriceTimes {
            asset: matches.get_one::<String>("asset")?.clone(),
            currency: matches.get_one::<String>("currency").cloned(),
        }),
        ("settings", "get") if !matches.contains_id("key") => Some(Choice::SettingGet),
        ("settings", "set") => match matches.get_one::<SettingKey>("key").copied() {
            None => Some(Choice::SettingSet),
            Some(key) if !matches.contains_id("value") && !setting_values(key).is_empty() => {
                Some(Choice::SettingValue(key))
            }
            Some(_) => None,
        },
        ("settings", "unset") if !matches.contains_id("key") => Some(Choice::SettingUnset),
        ("secret", "set") if !matches.contains_id("name") => Some(Choice::SecretSet),
        ("secret", "delete") if !matches.contains_id("name") => Some(Choice::SecretDelete),
        _ => None,
    }
}

fn hint(choice: &Choice) -> &'static str {
    match choice {
        Choice::Profiles => "List saved profiles with `bitgarth auth status`.",
        Choice::Wallets => "List wallets with `bitgarth wallet list`.",
        Choice::MoveDestination(_) => {
            "List wallets with `bitgarth wallet list`. Create a wallet with `--new-wallet <NAME>`."
        }
        Choice::Accounts(_) => "List accounts with `bitgarth account list`.",
        Choice::ManualAsset => "Find an asset with `bitgarth asset search <QUERY>`.",
        Choice::BalanceDates(_) => {
            "List dates with `bitgarth account transactions <ACCOUNT>`. Use `--page`, `--from` or `--to` to find older dates."
        }
        Choice::HeldAssets => "List held assets with `bitgarth price history --json`.",
        Choice::PriceTimes { .. } => {
            "For held assets in your reporting currency, use `bitgarth price history <ASSET> --source yours --from <YYYY-MM-DD>`."
        }
        Choice::SettingGet => "See `bitgarth settings get --help`.",
        Choice::SettingSet | Choice::SettingValue(_) => "See `bitgarth settings set --help`.",
        Choice::SettingUnset => "See `bitgarth settings unset --help`.",
        Choice::SecretSet => "See `bitgarth secret set --help`.",
        Choice::SecretDelete => "List configured secrets with `bitgarth secret list`.",
    }
}

fn render(
    choice: &Choice,
    terminal: bool,
    personal: impl FnOnce(&Choice) -> Result<Vec<String>, CliError>,
) -> Vec<String> {
    let mut lines = match choice {
        Choice::ManualAsset => Vec::new(),
        Choice::SettingGet | Choice::SettingSet | Choice::SettingUnset => {
            let names = SettingKey::value_variants()
                .iter()
                .copied()
                .filter(|key| !matches!(choice, Choice::SettingUnset) || key.can_unset())
                .map(SettingKey::api_name);
            options("Settings", names)
        }
        Choice::SettingValue(key) => options("Values", setting_values(*key).iter().copied()),
        Choice::SecretSet => options(
            "Secrets",
            SecretName::value_variants()
                .iter()
                .copied()
                .map(SecretName::api_name),
        ),
        _ if terminal => personal(choice).unwrap_or_else(|error| {
            let mut lines = vec![safe_reason(&error).to_owned()];
            if matches!(
                error,
                CliError::Unmatched { .. } | CliError::Ambiguous { .. }
            ) {
                lines.extend(error.choices().iter().map(|line| format!("  {line}")));
                lines.extend(error.hint());
            }
            lines
        }),
        _ => Vec::new(),
    };
    lines.push(hint(choice).to_owned());
    if matches!(choice, Choice::PriceTimes { .. }) {
        lines.push("For other assets, currencies or dates, use `bitgarth api 'prices/overrides?asset=<ID>&currency=<CODE>&from=<UTC>&to=<UTC>' -q '.[].price_time_utc'`.".to_owned());
    }
    lines
}

fn options(title: &str, values: impl Iterator<Item = &'static str>) -> Vec<String> {
    let values = values.collect::<Vec<_>>().join(", ");
    vec![format!("{title}: {values}")]
}

fn profiles(store: &ProfileStore) -> Vec<String> {
    let names = store.choice_lines();
    if names.is_empty() {
        return vec!["No saved profiles.".to_owned()];
    }
    std::iter::once("Saved profiles".to_owned())
        .chain(names.into_iter().map(|name| format!("  {name}")))
        .collect()
}

fn guidance_context(matches: &ArgMatches) -> Result<Context, CliError> {
    let source = matches.value_source("profile");
    let profile = matches.get_one::<OsString>("profile");
    let invalid = || CliError::ProfileSelection {
        reason: ProfileSelectionError::Unknown,
        selector: None,
        choices: Vec::new(),
        logout: false,
    };
    match (source, profile) {
        (None, None) | (Some(ValueSource::CommandLine | ValueSource::EnvVariable), Some(_)) => {}
        _ => return Err(invalid()),
    }
    let global = GlobalArgs::from_raw(profile.map(OsString::as_os_str), matches.get_flag("json"))
        .map_err(|_| invalid())?;
    Ok(Context::new(
        global,
        source == Some(ValueSource::CommandLine),
        true,
    ))
}

fn discover(choice: &Choice, session: &Session, now: Timestamp) -> Result<Vec<String>, CliError> {
    match choice {
        Choice::Wallets | Choice::MoveDestination(_) | Choice::Accounts(_) => {
            let (_, wallets) = load_wallets(session)?;
            resource_lines(choice, &wallets)
        }
        Choice::SecretDelete => configured_secrets(session),
        Choice::BalanceDates(account) => balance_dates(session, account),
        Choice::HeldAssets => held_assets(session),
        Choice::PriceTimes { asset, currency } => {
            price_time_lines(session, asset, currency.clone(), now)
        }
        _ => Ok(Vec::new()),
    }
}

fn balance_dates(session: &Session, account: &str) -> Result<Vec<String>, CliError> {
    let table = latest_assertions(session, account)?;
    if table.rows.is_empty() {
        return Ok(vec!["No recorded balance dates.".to_owned()]);
    }
    let mut lines = vec!["Recorded balance dates".to_owned()];
    lines.extend(
        table
            .rows
            .iter()
            .map(|row| format!("  {}", terminal_text(&row.asserted_on))),
    );
    if table.end < table.total {
        lines.push(
            "More recorded dates are available. Add `--page 2` to the transactions command."
                .to_owned(),
        );
    }
    Ok(lines)
}

fn held_assets(session: &Session) -> Result<Vec<String>, CliError> {
    let history: PriceHistory = decode(session.get(&["prices", "history"], &[])?)?;
    if history.assets.is_empty() {
        return Ok(vec!["No held asset suggestions.".to_owned()]);
    }
    let mut ids: Vec<_> = history
        .assets
        .iter()
        .map(|asset| asset.key.as_str())
        .collect();
    ids.sort_unstable();
    let mut lines = vec!["Held asset suggestions".to_owned()];
    lines.extend(ids.into_iter().map(|id| format!("  {}", terminal_text(id))));
    Ok(lines)
}

fn price_time_lines(
    session: &Session,
    asset: &str,
    currency: Option<String>,
    now: Timestamp,
) -> Result<Vec<String>, CliError> {
    const LIMIT: usize = 10;
    let currency = quote_currency(session, currency)?;
    let times = price_times(session, asset, &currency, now)?;
    let currency = terminal_text(&currency);
    let from = price_window_start(now);
    if times.is_empty() {
        return Ok(vec![format!(
            "No personal prices in {currency} from {from} to {now}."
        )]);
    }
    let mut lines = vec![format!(
        "Personal price timestamps in {currency} from {from} to {now}"
    )];
    lines.extend(times.iter().take(LIMIT).map(|time| format!("  {time}")));
    if times.len() > LIMIT {
        lines.push(format!("{} more in this interval.", times.len() - LIMIT));
    }
    Ok(lines)
}

fn resource_lines(choice: &Choice, wallets: &Wallets) -> Result<Vec<String>, CliError> {
    let exclude_wallet = match choice {
        Choice::MoveDestination(query) => Some(find_account(wallets, query)?.0.id.as_str()),
        _ => None,
    };
    if let Choice::Accounts(kind) = choice {
        let mut accounts: Vec<_> = wallets
            .wallets
            .iter()
            .flat_map(|wallet| wallet.accounts.iter().map(move |account| (wallet, account)))
            .collect();
        let all: Vec<_> = accounts
            .iter()
            .map(|&(_, account)| (account.id(), account.label()))
            .collect();
        accounts.retain(|&(_, account)| match kind {
            AccountKind::Any => true,
            AccountKind::Native => matches!(account, Account::Native(_)),
            AccountKind::Manual => is_manual_account(account),
            AccountKind::Bitcoin => {
                matches!(account, Account::Native(native) if native.asset == "bitcoin")
            }
        });
        if accounts.is_empty() {
            return Ok(vec!["No eligible accounts.".to_owned()]);
        }
        accounts.sort_unstable_by_key(|&(wallet, account)| {
            (account.label(), wallet.label.as_str(), account.id())
        });
        let bitcoin = matches!(kind, AccountKind::Bitcoin);
        let title = if bitcoin {
            "Available on-chain Bitcoin accounts"
        } else {
            "Accounts"
        };
        let mut lines = vec![title.to_owned()];
        let mut example = None;
        for (wallet, account) in accounts {
            let id = prefix(account.id(), &all);
            lines.push(format!(
                "  {} ({}, wallet {})",
                terminal_text(account.label()),
                terminal_text(id),
                terminal_text(&wallet.label)
            ));
            if bitcoin && example.is_none() && safe_example_id(id) {
                example = Some(id);
            }
        }
        if let Some(id) = example {
            lines.push(format!("Example: `bitgarth export transactions {id}`."));
        }
        return Ok(lines);
    }
    if !matches!(choice, Choice::Wallets | Choice::MoveDestination(_)) {
        return Ok(Vec::new());
    }

    let all: Vec<_> = wallets
        .wallets
        .iter()
        .map(|wallet| (wallet.id.as_str(), wallet.label.as_str()))
        .collect();
    let mut eligible: Vec<_> = wallets
        .wallets
        .iter()
        .filter(|wallet| exclude_wallet != Some(wallet.id.as_str()))
        .collect();
    eligible.sort_unstable_by_key(|wallet| (wallet.label.as_str(), wallet.id.as_str()));
    if eligible.is_empty() {
        return Ok(vec![if exclude_wallet.is_some() {
            "No other wallets.".to_owned()
        } else {
            "No wallets.".to_owned()
        }]);
    }
    let title = if exclude_wallet.is_some() {
        "Destination wallets"
    } else {
        "Wallets"
    };
    Ok(std::iter::once(title.to_owned())
        .chain(eligible.into_iter().map(|wallet| {
            let id = prefix(&wallet.id, &all);
            let hint = if exclude_wallet.is_some() && safe_example_id(id) {
                "--to "
            } else {
                ""
            };
            format!(
                "  {} ({hint}{})",
                terminal_text(&wallet.label),
                terminal_text(id)
            )
        }))
        .collect())
}

fn prefix<'a>(id: &'a str, all: &[(&str, &str)]) -> &'a str {
    // The resolver tries exact labels ahead of prefixes and full IDs ahead of both.
    id.char_indices()
        .skip(4)
        .map(|(end, _)| &id[..end])
        .find(|candidate| {
            let lower = candidate.to_lowercase();
            !all.iter().any(|&(other_id, label)| {
                other_id != id
                    && (other_id.to_lowercase().starts_with(&lower)
                        || label.to_lowercase() == lower)
            })
        })
        .unwrap_or(id)
}

fn safe_example_id(id: &str) -> bool {
    id.len() >= 4 && id.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn configured_secrets(session: &Session) -> Result<Vec<String>, CliError> {
    let mut settings = session.get(&["settings"], &[])?;
    let flags = settings
        .get_mut("secrets")
        .map(Value::take)
        .unwrap_or_default();
    let secrets: Secrets = decode(flags)?;
    let mut names = SecretName::value_variants()
        .iter()
        .copied()
        .filter(|&name| secret_configured(&secrets, name))
        .map(SecretName::api_name)
        .peekable();
    if names.peek().is_none() {
        return Ok(vec!["No configured secrets.".to_owned()]);
    }
    Ok(options("Configured secrets", names))
}

fn safe_reason(error: &CliError) -> &'static str {
    match error {
        CliError::ProfileSelection {
            reason: ProfileSelectionError::Empty,
            ..
        } => "No saved profile is available for this lookup.",
        CliError::ProfileSelection {
            reason: ProfileSelectionError::Multiple,
            ..
        } => "Choose a saved profile with --profile <NAME> to look up choices.",
        CliError::ProfileSelection {
            reason: ProfileSelectionError::Unknown,
            ..
        } => "Could not determine which profile to use for this lookup.",
        CliError::Unmatched { .. } => "The selected account or wallet was not found.",
        CliError::Ambiguous { .. } => "The selector matches more than one account or wallet.",
        CliError::Unauthorized { .. } => "The selected profile is no longer authorized.",
        CliError::Denied { .. } => "The selected profile does not have permission for this lookup.",
        _ => "Could not look up choices.",
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::net::TcpListener;
    use std::thread;
    use std::time::{Duration, Instant};

    use clap::error::ErrorKind;
    use serde_json::json;

    use super::*;
    use crate::profiles::{Profile, SecretClientKey};

    fn resource_fixture() -> Value {
        let native = |id, asset| {
            json!({
                "kind": "native", "account_id": id, "native_account_id": id,
                "asset": asset, "account_state": "active", "scheme": "single_address",
                "label": "Savings", "account_mode": "transactions",
                "account_reference_kind": "single_address", "account_reference": "private-address",
                "balance": {
                    "unit_code": "BTC", "balance_reliability": {"kind": "final"},
                    "balance_state": {"kind": "known", "amount": {"formatted_value": "123.456"}},
                    "current_value": {"price": "60000", "converted_value": "74070.004", "currency": "EUR"}
                },
                "transaction_counts": {"total": 123}
            })
        };
        json!({
            "wallets": [
                {"id": "01WFXXAAAA", "label": "01WV", "accounts": [
                    native("01JD9ZBBBB", "ethereum"),
                    native("01JC2XAAAA", "bitcoin"),
                    {"kind": "custom", "account_id": "01JE2YBBBB", "label": "Cash\u{1b}",
                     "unit_code": "USD", "balance_state": {"kind": "unknown"}},
                    {"kind": "manual", "account_id": "01JC2YBBBB", "label": "01jc2x",
                     "account_state": "active", "asset_instance_id": {"asset_id": "xau", "network_id": "manual"},
                     "unit_code": "XAU", "asset_name": "Gold", "balance_state": {"kind": "unknown"}}
                ]},
                {"id": "01WVXBBBBB", "label": "Cold\nStorage", "accounts": []}
            ],
            "account_limit": {"summary": "4 of 5 accounts"}
        })
    }

    #[test]
    fn resource_choices_matrix() -> Result<(), Box<dyn std::error::Error>> {
        let all = [("01JC2XAAAA", "Savings"), ("01JC2YBBBB", "01JC2X")];
        assert_eq!(prefix(all[0].0, &all), "01JC2XA");

        let fixture = resource_fixture();
        let wallets: Wallets = decode(fixture.clone()).map_err(|error| error.to_string())?;
        let wallet_rows = ["Wallets", "  01WV (01WF)", r"  Cold\nStorage (01WVX)"];
        let bitcoin = "  Savings (01JC2XA, wallet 01WV)";
        let ethereum = "  Savings (01JD, wallet 01WV)";
        let manual = "  01jc2x (01JC2Y, wallet 01WV)";
        let custom = r"  Cash\u{1b} (01JE, wallet 01WV)";
        let account_rows = ["Accounts", manual, custom, bitcoin, ethereum];
        let move_rows = ["Destination wallets", r"  Cold\nStorage (--to 01WVX)"];
        for (args, expected) in [
            (&["wallet", "view"][..], &wallet_rows[..]),
            (&["wallet", "rename"], &wallet_rows),
            (&["wallet", "delete"], &wallet_rows),
            (&["wallet", "rm", "--yes"], &wallet_rows),
            (&["report", "wallet"], &wallet_rows),
            (&["account", "view"], &account_rows),
            (&["account", "rename"], &account_rows),
            (&["account", "delete"], &account_rows),
            (&["account", "rm", "--yes"], &account_rows),
            (&["account", "move"], &account_rows),
            (&["account", "move", "01JC2XA"], &move_rows),
            (&["account", "transactions"], &account_rows),
            (&["account", "tx"], &account_rows),
            (&["account", "txs"], &account_rows),
            (&["account", "addresses"], &["Accounts", bitcoin, ethereum]),
            (&["account", "set-balance"], &["Accounts", manual, custom]),
            (&["account", "unset-balance"], &["Accounts", manual, custom]),
            (
                &["export", "transactions", "--overwrite"],
                &[
                    "Available on-chain Bitcoin accounts",
                    bitcoin,
                    "Example: `bitgarth export transactions 01JC2XA`.",
                ],
            ),
        ] {
            let argv = argv(args);
            assert_eq!(
                Args::command()
                    .try_get_matches_from(&argv)
                    .err()
                    .map(|error| error.kind()),
                Some(ErrorKind::MissingRequiredArgument),
                "{args:?}",
            );
            let matches = Args::command()
                .ignore_errors(true)
                .try_get_matches_from(&argv)?;
            let choice = classify(&matches).ok_or_else(|| format!("no choice for {args:?}"))?;
            let lines = render(&choice, true, |choice| resource_lines(choice, &wallets));
            assert_eq!(lines[..lines.len() - 1], *expected, "{args:?}");
            assert_eq!(lines.last().map(String::as_str), Some(hint(&choice)));
        }

        for (selector, id) in [
            ("01JC2XA", "01JC2XAAAA"),
            ("01JD", "01JD9ZBBBB"),
            ("01JC2Y", "01JC2YBBBB"),
            ("01JE", "01JE2YBBBB"),
        ] {
            assert_eq!(
                find_account(&wallets, selector)
                    .map(|(_, account)| account.id())
                    .ok(),
                Some(id)
            );
        }
        assert_eq!(
            super::super::find_wallet(&wallets, "01WVX")
                .map(|wallet| wallet.id.as_str())
                .ok(),
            Some("01WVXBBBBB")
        );

        let mut single = fixture.clone();
        single["wallets"]
            .as_array_mut()
            .ok_or("wallet fixture")?
            .truncate(1);
        let single = decode(single).map_err(|error| error.to_string())?;
        let choice = Choice::MoveDestination("01JC2XA".to_owned());
        assert_eq!(
            render(&choice, true, |choice| resource_lines(choice, &single)),
            ["No other wallets.", hint(&choice)]
        );
        for (selector, reason) in [
            ("Missing", "The selected account or wallet was not found."),
            (
                "Savings",
                "The selector matches more than one account or wallet.",
            ),
        ] {
            let choice = Choice::MoveDestination(selector.to_owned());
            let lines = render(&choice, true, |choice| resource_lines(choice, &wallets));
            assert_eq!(lines.first().map(String::as_str), Some(reason));
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains("bitgarth account list"))
            );
            assert!(lines.iter().all(|line| !line.contains("Cold")));
            assert_eq!(lines.last().map(String::as_str), Some(hint(&choice)));
        }
        let mut empty = fixture;
        empty["wallets"] = json!([]);
        let empty = decode(empty).map_err(|error| error.to_string())?;
        assert_eq!(
            resource_lines(&Choice::Wallets, &empty).map_err(|error| error.to_string())?,
            ["No wallets."]
        );
        assert_eq!(
            resource_lines(&Choice::Accounts(AccountKind::Bitcoin), &empty)
                .map_err(|error| error.to_string())?,
            ["No eligible accounts."]
        );
        Ok(())
    }

    #[test]
    fn resource_choices_export_example_requires_safe_id() -> Result<(), Box<dyn std::error::Error>>
    {
        let mut fixture = resource_fixture();
        fixture["wallets"][0]["accounts"][1]["account_id"] = "$(x)AAA".into();
        let wallets = decode(fixture).map_err(|error| error.to_string())?;
        let lines = resource_lines(&Choice::Accounts(AccountKind::Bitcoin), &wallets)
            .map_err(|error| error.to_string())?;
        assert_eq!(
            lines,
            [
                "Available on-chain Bitcoin accounts",
                "  Savings ($(x), wallet 01WV)"
            ]
        );
        Ok(())
    }

    #[test]
    fn resource_choices_terminal_discovery_only_reads_wallets()
    -> Result<(), Box<dyn std::error::Error>> {
        for (args, expected) in [
            (&["wallet", "rm", "--yes"][..], "01WVX"),
            (&["account", "rm", "--yes"], "01JC2XA"),
            (
                &["export", "transactions", "--overwrite", "--json"],
                "01JC2XA",
            ),
            (&["account", "move", "01JC2XA"], "--to 01WVX"),
        ] {
            let matches = Args::command()
                .ignore_errors(true)
                .try_get_matches_from(argv(args))?;
            let choice = classify(&matches).ok_or("missing resource choice")?;
            let (lines, requests) =
                discover_from_fixture(&choice, vec![(200, resource_fixture().to_string())])?;
            assert!(
                lines.iter().any(|line| line.contains(expected)),
                "{lines:?}"
            );
            assert_eq!(requests, ["GET /api/v1/wallets HTTP/1.1\r\n"]);
        }
        Ok(())
    }

    #[test]
    fn missing_guidance_routing() {
        for (args, expected) in [
            (&["auth", "switch"][..], &["bitgarth auth status"][..]),
            (&["auth", "rename"], &["bitgarth auth status"]),
            (&["auth", "rename", "old"], &[]),
            (
                &["settings", "get"],
                &["bitgarth settings get --help", "mempool-url", "currency"],
            ),
            (
                &["settings", "set"],
                &["bitgarth settings set --help", "mempool-url", "currency"],
            ),
            (&["settings", "set", "price-fetching"], &["on, off"]),
            (
                &["settings", "set", "number-format"],
                &["dot_comma, comma_dot, comma_space"],
            ),
            (
                &["settings", "set", "date-format"],
                &["ymd_24, dmy_24, mdy_12"],
            ),
            (&["settings", "set", "timezone"], &[]),
            (
                &["settings", "unset"],
                &[
                    "bitgarth settings unset --help",
                    "mempool-url, etherscan-url, hledger-prefix",
                ],
            ),
            (
                &["secret", "set"],
                &[
                    "bitgarth secret set --help",
                    "etherscan-api-key",
                    "coingecko-api-key",
                ],
            ),
            (&["secret", "delete"], &["bitgarth secret list"]),
            (&["secret", "rm"], &["bitgarth secret list"]),
            (
                &["account", "add", "manual"],
                &["bitgarth asset search <QUERY>"],
            ),
            (&["account", "add", "bitcoin"], &[]),
        ] {
            let argv = argv(args);
            let error = Args::command().try_get_matches_from(&argv).err();
            assert_eq!(
                error.map(|error| error.kind()),
                Some(ErrorKind::MissingRequiredArgument),
                "{args:?}"
            );
            let lines = missing(&argv, false);
            assert_eq!(lines.is_empty(), expected.is_empty(), "{args:?} {lines:?}");
            for entry in expected {
                assert!(
                    lines.iter().any(|line| line.contains(entry)),
                    "{args:?} {lines:?}"
                );
            }
            if args == ["settings", "unset"] {
                assert!(!lines.iter().any(|line| line.contains("currency")));
            }
        }
    }

    #[test]
    fn missing_guidance_recovers_global_profile_and_alias() -> Result<(), clap::Error> {
        for args in [
            ["--profile", "chosen", "secret", "rm", "--json"],
            ["secret", "rm", "--profile", "chosen", "--json"],
        ] {
            let matches = Args::command()
                .ignore_errors(true)
                .try_get_matches_from(argv(&args))?;
            assert!(matches!(classify(&matches), Some(Choice::SecretDelete)));
            assert_eq!(
                matches.value_source("profile"),
                Some(ValueSource::CommandLine)
            );
            assert!(guidance_context(&matches).is_ok_and(|context| context.profile_name() == Some("chosen") && context.json()));
        }
        let matches = Args::command()
            .ignore_errors(true)
            .try_get_matches_from(argv(&["--profile", " invalid profile", "secret", "delete"]))?;
        assert!(guidance_context(&matches).is_err());

        let matches = Args::command()
            .ignore_errors(true)
            .try_get_matches_from(argv(&[
                "settings",
                "set",
                "date-format",
                "--profile",
                "chosen",
            ]))?;
        assert!(matches!(
            classify(&matches),
            Some(Choice::SettingValue(SettingKey::DateFormat))
        ));
        assert_eq!(
            matches.value_source("profile"),
            Some(ValueSource::CommandLine)
        );
        Ok(())
    }

    #[test]
    fn missing_guidance_local_profiles_only_on_terminal() -> Result<(), Box<dyn std::error::Error>>
    {
        let choice = Choice::Profiles;
        let store = ProfileStore::empty();
        assert_eq!(profiles(&store), ["No saved profiles."]);

        let mut store = ProfileStore::empty();
        for name in ["zulu", "alpha"] {
            store.insert(Profile::new(
                name.to_owned(),
                url::Url::parse("https://example.com/")?,
                name.to_owned(),
                SecretClientKey::from_bytes(&[0; 32]),
                "full",
                false,
            )?)?;
        }
        assert!(store.set_default("zulu"));
        for terminal in [false, true] {
            let loaded = Cell::new(false);
            let lines = render(&choice, terminal, |_| {
                loaded.set(true);
                Ok(profiles(&store))
            });
            assert_eq!(loaded.get(), terminal);
            if terminal {
                assert_eq!(
                    lines,
                    [
                        "Saved profiles",
                        "  alpha",
                        "  zulu (default)",
                        hint(&choice)
                    ]
                );
            } else {
                assert_eq!(lines, [hint(&choice)]);
            }
        }
        Ok(())
    }

    #[test]
    fn missing_guidance_secret_discovery_uses_only_configured_flags()
    -> Result<(), Box<dyn std::error::Error>> {
        for (status, body, expected) in [
            (
                200,
                r#"{"secrets":{"etherscan_api_key":true,"coingecko_api_key":false,"private-token":"untrusted"},"username":"private-user"}"#,
                "Configured secrets: etherscan-api-key",
            ),
            (
                200,
                r#"{"secrets":{"etherscan_api_key":false,"coingecko_api_key":false}}"#,
                "No configured secrets.",
            ),
            (200, r#"["private-token"]"#, "Could not look up choices."),
            (
                403,
                r#"{"error":"private-token"}"#,
                "The selected profile does not have permission for this lookup.",
            ),
            (
                503,
                r#"{"error":"private-token"}"#,
                "Could not look up choices.",
            ),
        ] {
            let choice = Choice::SecretDelete;
            let (lines, requests) =
                discover_from_fixture(&choice, vec![(status, body.to_owned())])?;
            assert_eq!(lines, [expected, hint(&choice)]);
            assert_eq!(requests, ["GET /api/v1/settings HTTP/1.1\r\n"]);
        }
        Ok(())
    }

    #[test]
    fn dated_choices_balance_page() -> Result<(), Box<dyn std::error::Error>> {
        for (selector, account_id) in [("01JC2Y", "01JC2YBBBB"), ("01JE", "01JE2YBBBB")] {
            let choice = required_choice(&["account", "unset-balance", selector])?;
            let history = json!({
                "kind": "custom", "wallet_label": "private-wallet", "unit_code": "XAU",
                "assertions": {"page": 1, "total": 51, "start": 1, "end": 50,
                    "rows": [
                        {"assertion_id": "private-row", "asserted_on": "2026-12-31",
                        "asserted_balance": {"formatted_value": "61250.00"}, "note": "PRIVATE_NOTE"},
                        {"assertion_id": "private-row", "asserted_on": "2026-12-25",
                        "asserted_balance": {"formatted_value": "61250.00"}, "note": "PRIVATE_NOTE"}
                    ]
                }
            });
            let (lines, requests) = discover_from_fixture(
                &choice,
                vec![
                    (200, resource_fixture().to_string()),
                    (200, history.to_string()),
                ],
            )?;
            assert_eq!(
                requests,
                [
                    "GET /api/v1/wallets HTTP/1.1\r\n".to_owned(),
                    format!(
                        "GET /api/v1/accounts/{account_id}/transactions?confirmed_page=1&sort=desc HTTP/1.1\r\n"
                    ),
                ]
            );
            assert_eq!(&lines[1..3], ["  2026-12-31", "  2026-12-25"]);
            let text = lines.join("\n");
            for expected in ["More recorded dates", "--page 2", "--from", "--to"] {
                assert!(text.contains(expected), "{text}");
            }
            for private in ["PRIVATE_NOTE", "61250.00", "private-wallet", "private-row"] {
                assert!(!text.contains(private), "{text}");
            }
        }
        Ok(())
    }

    #[test]
    fn dated_choices_price_window() -> Result<(), Box<dyn std::error::Error>> {
        let rows =
            |times: &[&str]| {
                let rows: Vec<_> = times.iter().map(|time| json!({
                "price_time_utc": time, "price": "61250.00", "source_note": "PRIVATE_NOTE"
            })).collect();
                json!(rows).to_string()
            };
        let times = [
            "2026-08-01T00:00:00Z",
            "2026-05-01T00:00:00Z",
            "2026-07-01T00:00:00Z",
            "2026-10-01T00:00:00Z",
            "2026-04-01T00:00:00Z",
            "2026-01-02T00:00:00Z",
            "2026-12-31T23:59:00Z",
            "2026-06-01T00:00:00Z",
            "2026-09-01T00:00:00Z",
            "2026-03-01T00:00:00Z",
            "2026-11-01T00:00:00Z",
        ];
        let settings = json!({
            "currency": "CHF", "price_fetching": false, "default_hledger_prefix": "Assets",
            "secrets": {"etherscan_api_key": true, "coingecko_api_key": false}
        });
        for (options, currency, responses) in [
            (
                &["--currency", " eur "][..],
                "EUR",
                vec![(200, rows(&times))],
            ),
            (
                &[][..],
                "CHF",
                vec![
                    (200, settings.to_string()),
                    (200, rows(&["2025-12-31T23:59:00Z"])),
                ],
            ),
        ] {
            let mut args = vec!["price", "rm", "formerly-held"];
            args.extend_from_slice(options);
            let choice = required_choice(&args)?;
            let (lines, requests) = discover_from_fixture(&choice, responses)?;
            let text = lines.join("\n");
            let (request, first_requests) =
                requests.split_last().ok_or("missing overrides request")?;
            if options.is_empty() {
                assert_eq!(first_requests, ["GET /api/v1/settings HTTP/1.1\r\n"]);
            } else {
                assert!(first_requests.is_empty(), "{requests:?}");
            }
            let target = request
                .strip_prefix("GET ")
                .and_then(|line| line.strip_suffix(" HTTP/1.1\r\n"))
                .ok_or("expected one read request for personal prices")?;
            let url = url::Url::parse(&format!("http://localhost{target}"))?;
            assert_eq!(url.path(), "/api/v1/prices/overrides");
            let query: std::collections::BTreeMap<_, _> = url.query_pairs().collect();
            assert_eq!(query.len(), 4);
            assert_eq!(query["asset"], "formerly-held");
            assert_eq!(query["currency"], currency);
            let from = &query["from"];
            let to = &query["to"];
            assert_eq!(from, "2026-01-01T00:00:00Z");
            assert_eq!(to, "2027-01-01T00:00:00Z");
            let shown: Vec<_> = lines
                .iter()
                .filter_map(|line| line.strip_prefix("  "))
                .collect();
            assert!(
                text.contains(currency)
                    && text.contains(from.as_ref())
                    && text.contains(to.as_ref()),
                "{text}"
            );
            assert!(!text.contains("PRIVATE_NOTE") && !text.contains("61250.00"));
            if options.is_empty() {
                assert!(
                    shown.is_empty() && text.contains("No personal prices in CHF"),
                    "{text}"
                );
                assert!(!text.contains("2025-12-31T23:59:00Z"), "{text}");
            } else {
                assert_eq!(shown.len(), 10);
                assert_eq!(shown[0], "2026-12-31T23:59:00Z");
                assert!(shown.windows(2).all(|pair| pair[0] > pair[1]));
                assert!(text.contains("1 more"), "{text}");
            }
        }
        let choice = required_choice(&["price", "delete", "formerly-held", "--currency", "EUR"])?;
        let (lines, _) = discover_from_fixture(
            &choice,
            vec![(503, r#"{"error":"PRIVATE_NOTE"}"#.to_owned())],
        )?;
        assert_eq!(lines[0], "Could not look up choices.");
        assert!(!lines.join("\n").contains("PRIVATE_NOTE"));
        Ok(())
    }

    #[test]
    fn dated_choices_held_assets() -> Result<(), Box<dyn std::error::Error>> {
        let history = json!({
            "prices_enabled": false, "assets": [{"key": "bitcoin", "name": "private-name"},
                {"key": "some\nasset", "name": "private-name"}], "selected": "bitcoin",
            "currency": "EUR", "resolved_from": "2026-01-01", "resolved_to": "2026-12-31",
            "entries": [{"YourPrice": {"at": "2026-01-01T00:00:00Z", "price": "61250.00",
                "note": "PRIVATE_NOTE"}}], "page": 1, "total_entries": 1
        });
        for command in ["set", "delete"] {
            let choice = required_choice(&["price", command])?;
            let (lines, requests) =
                discover_from_fixture(&choice, vec![(200, history.to_string())])?;
            assert_eq!(requests, ["GET /api/v1/prices/history HTTP/1.1\r\n"]);
            assert_eq!(
                lines[..3],
                ["Held asset suggestions", "  bitcoin", r"  some\nasset"]
            );
            let text = lines.join("\n");
            for private in [
                "private-name",
                "PRIVATE_NOTE",
                "61250.00",
                "2026-01-01T00:00:00Z",
            ] {
                assert!(!text.contains(private), "{text}");
            }
        }
        Ok(())
    }

    fn required_choice(args: &[&str]) -> Result<Choice, Box<dyn std::error::Error>> {
        let argv = argv(args);
        assert_eq!(
            Args::command()
                .try_get_matches_from(&argv)
                .err()
                .map(|error| error.kind()),
            Some(ErrorKind::MissingRequiredArgument)
        );
        let matches = Args::command()
            .ignore_errors(true)
            .try_get_matches_from(&argv)?;
        classify(&matches).ok_or_else(|| format!("no choices for {args:?}").into())
    }

    fn discover_from_fixture(
        choice: &Choice,
        responses: Vec<(u16, String)>,
    ) -> Result<(Vec<String>, Vec<String>), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        let session = Session::connect(Profile::new(
            "private-profile".to_owned(),
            url::Url::parse(&format!("http://{address}/"))?,
            "private-user".to_owned(),
            SecretClientKey::from_bytes(&[0; 32]),
            "full",
            true,
        )?)
        .map_err(|error| error.to_string())?;
        listener.set_nonblocking(true)?;
        let server = thread::spawn(move || -> std::io::Result<Vec<String>> {
            let mut requests = Vec::new();
            for (status, body) in responses {
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            if Instant::now() >= deadline {
                                return Err(std::io::Error::new(
                                    std::io::ErrorKind::TimedOut,
                                    "discovery fixture received no request",
                                ));
                            }
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(error) => return Err(error),
                    }
                };
                stream.set_nonblocking(false)?;
                stream.set_read_timeout(Some(Duration::from_secs(5)))?;
                stream.set_write_timeout(Some(Duration::from_secs(5)))?;
                let mut reader = BufReader::new(&mut stream);
                let mut request = String::new();
                reader.read_line(&mut request)?;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line)? == 0 || line == "\r\n" {
                        break;
                    }
                }
                write!(
                    stream,
                    "HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )?;
                requests.push(request);
            }
            Ok(requests)
        });
        let now = "2027-01-01T00:00:00Z".parse()?;
        let lines = render(choice, true, |choice| discover(choice, &session, now));
        let requests = server.join().map_err(|_| "discovery fixture panicked")??;
        Ok((lines, requests))
    }

    fn argv(args: &[&str]) -> Vec<OsString> {
        std::iter::once("bitgarth")
            .chain(args.iter().copied())
            .map(OsString::from)
            .collect()
    }
}
