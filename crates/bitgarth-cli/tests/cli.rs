#![cfg(unix)]

use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::net::TcpListener;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

const CLIENT_KEY: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
const WORK_CLIENT_KEY: &str = "QAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
static NEXT_TEST_DIRECTORY: AtomicU64 = AtomicU64::new(0);

const WALLETS: &str = r#"{
  "wallets": [
    {
      "id": "01JC2XAAAAAAAAAAAAAAAAAAAA",
      "label": "Cold storage",
      "accounts": [
        {
          "kind": "native",
          "account_id": "01JC2XBBBBBBBBBBBBBBBBBBBB",
          "native_account_id": "01JC2XBBBBBBBBBBBBBBBBBBBB",
          "account_state": "active",
          "asset": "bitcoin",
          "scheme": "native_segwit",
          "label": "Savings",
          "account_reference_kind": "single_address",
          "account_reference": "bc1qexample",
          "balance": {
            "unit_code": "BTC",
            "balance_reliability": {"kind": "final"},
            "balance_state": {"kind": "known", "amount": {"raw_value": "123450000", "formatted_value": "1.2345"}},
            "current_value": {"price": "60000", "converted_value": "74070.004", "currency": "EUR"}
          },
          "transaction_counts": {"pending": 0, "confirmed": 3, "dropped": 0, "failed": 0, "total": 3},
          "account_mode": "transactions",
          "future_field": true
        }
      ],
      "value_summary": {"priced_total": "74070.004", "currency": "EUR", "priced_asset_count": 1, "total_asset_count": 1}
    }
  ],
  "value_summary": {"priced_total": "74070.004", "currency": "EUR", "priced_asset_count": 1, "total_asset_count": 1, "priced_wallet_count": 1, "total_wallet_count": 1},
  "account_limit": {"active_count": 1, "inactive_count": 0, "active_limit": 5, "hard_cap": 50, "summary": "1 of 5 accounts"},
  "sync_capacity": {}
}"#;

#[test]
fn usage_and_login_problems_have_distinct_exit_codes() {
    let root = TestRoot::new();
    let missing_url = run_cli(&["auth", "login"], Some(&root));
    assert_eq!(missing_url.status.code(), Some(2));
    assert!(stderr(&missing_url).contains("bitgarth auth login <URL>"));

    let missing_http_consent = run_cli(
        &["auth", "login", "http://127.0.0.1:8080/path"],
        Some(&root),
    );
    assert_eq!(missing_http_consent.status.code(), Some(2));
    assert!(stderr(&missing_http_consent).contains("--allow-insecure-http"));

    let not_logged_in = run_cli(&["balance"], Some(&root));
    assert_eq!(not_logged_in.status.code(), Some(4));
    assert!(stderr(&not_logged_in).contains("not logged in"));
    assert!(stderr(&not_logged_in).contains("bitgarth auth login"));

    let origin = "http://127.0.0.1:9/";
    root.write_profiles(&[("zulu", origin, "user-z"), ("alpha", origin, "user-a")]);
    let ambiguous = run_cli(&["balance"], Some(&root));
    assert_eq!(ambiguous.status.code(), Some(4));
    let message = stderr(&ambiguous);
    assert!(message.contains("auth status") && message.contains("--profile"));
    assert!(!message.contains("alpha") && !message.contains("zulu"));
    assert!(!message.contains("auth login"));

    let unknown = run_cli(&["--profile", "missing", "balance"], Some(&root));
    assert_eq!(unknown.status.code(), Some(4));
    assert!(stderr(&unknown).contains("unknown profile: missing"));

    let inherited = cli_command(&["balance"], Some(&root))
        .env("BITGARTH_PROFILE", "inherited-private-name")
        .output()
        .unwrap_or_else(|_| std::process::abort());
    assert_eq!(inherited.status.code(), Some(4));
    let message = stderr(&inherited);
    assert!(message.contains("auth status"));
    assert!(!message.contains("inherited-private-name"));
    assert!(!message.contains("alpha") && !message.contains("zulu"));
}

#[test]
fn missing_guidance_piped_output_does_not_discover_personal_choices() -> io::Result<()> {
    let root = TestRoot::new();
    let (listener, origin) = unused_origin()?;
    root.write_store(
        &[("private-profile", &origin, "private-user")],
        "full",
        Some("private-profile"),
    );
    let original_store = fs::read(root.profiles_path())?;

    for (argv, hint) in [
        (&["auth", "switch"][..], "bitgarth auth status"),
        (&["auth", "rename"], "bitgarth auth status"),
        (&["secret", "delete", "--json"], "bitgarth secret list"),
        (&["secret", "rm", "--json"], "bitgarth secret list"),
    ] {
        let piped = run_cli(argv, Some(&root));
        assert_eq!(piped.status.code(), Some(2));
        let message = stderr(&piped);
        assert!(
            piped.stdout.is_empty() && message.contains(hint),
            "{message}"
        );
        assert_eq!(message.matches("Usage:").count(), 1, "{message}");
        for private in [
            "private-profile",
            "private-user",
            "etherscan-api-key",
            "coingecko-api-key",
            &origin,
        ] {
            assert!(!message.contains(private), "{message}");
        }
    }

    for args in [
        ["secret", "rm", "--unknown-flag"],
        ["secret", "rm", "--profile"],
        ["secret", "rm", "unsupported-name"],
    ] {
        let output = run_cli(&args, Some(&root));
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        assert!(!stderr(&output).contains("bitgarth secret list"));
    }
    let help = run_cli(&["secret", "rm", "--help"], Some(&root));
    assert_eq!(help.status.code(), Some(0));
    let message = stdout(&help);
    assert!(message.contains("Remove a stored secret") && message.contains("<NAME>"));
    assert!(help.stderr.is_empty());

    assert_eq!(
        listener.accept().err().map(|error| error.kind()),
        Some(io::ErrorKind::WouldBlock)
    );
    assert_eq!(fs::read(root.profiles_path())?, original_store);
    Ok(())
}

#[test]
fn resource_choices_piped() -> io::Result<()> {
    let root = TestRoot::new();
    let (listener, origin) = unused_origin()?;
    root.write_profiles(&[("private-profile", &origin, "private-user")]);

    for (argv, hint) in [
        (&["wallet", "view"][..], "bitgarth wallet list"),
        (&["wallet", "rm", "--yes"], "bitgarth wallet list"),
        (&["report", "wallet"], "bitgarth wallet list"),
        (&["account", "rm", "--yes"], "bitgarth account list"),
        (&["account", "addresses"], "bitgarth account list"),
        (&["account", "set-balance"], "bitgarth account list"),
        (&["account", "unset-balance"], "bitgarth account list"),
        (&["account", "tx"], "bitgarth account list"),
        (&["account", "txs", "--json"], "bitgarth account list"),
        (&["account", "move", "Savings"], "bitgarth wallet list"),
        (
            &["export", "transactions", "--overwrite"],
            "bitgarth account list",
        ),
    ] {
        let output = run_cli(argv, Some(&root));
        let message = stderr(&output);
        assert_eq!(output.status.code(), Some(2), "{argv:?}: {message}");
        assert!(output.stdout.is_empty(), "{argv:?}");
        assert_eq!(message.matches("Usage:").count(), 1, "{message}");
        assert!(message.contains(hint), "{argv:?}: {message}");
        for private in ["private-profile", "private-user", &origin] {
            assert!(!message.contains(private), "{message}");
        }
        if argv.starts_with(&["account", "move"]) {
            assert!(message.contains("--new-wallet <NAME>"), "{message}");
        }
    }

    for argv in [
        ["wallet", "rename", "Cold storage"],
        ["account", "rename", "Savings"],
        ["account", "set-balance", "Savings"],
    ] {
        let output = run_cli(&argv, Some(&root));
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        assert!(!stderr(&output).contains("list"), "{argv:?}");
    }
    assert_eq!(
        listener.accept().err().map(|error| error.kind()),
        Some(io::ErrorKind::WouldBlock)
    );
    Ok(())
}

#[test]
fn dated_choices_piped() -> io::Result<()> {
    let root = TestRoot::new();
    let (listener, origin) = unused_origin()?;
    root.write_profiles(&[("private-profile", &origin, "private-user")]);

    for (argv, hint) in [
        (
            &["account", "unset-balance", "Cash"][..],
            "bitgarth account transactions <ACCOUNT>",
        ),
        (&["price", "set"], "bitgarth price history --json"),
        (&["price", "delete"], "bitgarth price history --json"),
        (
            &[
                "price",
                "rm",
                "formerly-held",
                "--currency",
                "EUR",
                "--json",
            ],
            "bitgarth price history <ASSET> --source yours --from <YYYY-MM-DD>",
        ),
    ] {
        let output = run_cli(argv, Some(&root));
        let message = stderr(&output);
        assert_eq!(output.status.code(), Some(2), "{argv:?}: {message}");
        assert!(output.stdout.is_empty(), "{argv:?}");
        assert_eq!(message.matches("Usage:").count(), 1, "{message}");
        assert!(message.contains(hint), "{message}");
        for private in ["private-profile", "private-user", &origin] {
            assert!(!message.contains(private), "{message}");
        }
        if argv.contains(&"formerly-held") {
            assert!(message.contains("bitgarth api 'prices/overrides?asset=<ID>&currency=<CODE>&from=<UTC>&to=<UTC>' -q '.[].price_time_utc'"), "{message}");
        }
    }
    assert_eq!(
        listener.accept().err().map(|error| error.kind()),
        Some(io::ErrorKind::WouldBlock)
    );
    Ok(())
}

#[test]
fn dated_choices_explicit_deletion_outside_window() -> Result<(), Box<dyn std::error::Error>> {
    let (origin, server) = serve(vec![(200, "{}".to_owned())]);
    let root = TestRoot::new();
    root.write_profiles(&[("mine", &origin, "private-user")]);
    let output = run_cli(
        &[
            "price",
            "delete",
            "formerly-held",
            "--currency",
            "EUR",
            "--at",
            "2020-06-01T00:00:00Z",
            "--json",
        ],
        Some(&root),
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let requests = server.join().map_err(|_| "test server stopped")?;
    assert_eq!(requests.len(), 1);
    assert!(requests[0].starts_with("DELETE /api/v1/prices/overrides "));
    let (_, body) = requests[0]
        .split_once("\r\n\r\n")
        .ok_or("missing request body")?;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(body)?,
        serde_json::json!({
            "subject": {"kind": "catalog_asset", "id": "formerly-held"},
            "quote_currency": "EUR", "price_time_local": "2020-06-01T00:00:00Z",
        })
    );
    Ok(())
}

#[test]
fn resource_choices_piped_wallet_ambiguity() -> Result<(), Box<dyn std::error::Error>> {
    let mut wallets: serde_json::Value = serde_json::from_str(WALLETS)?;
    let other = "01JC2XCCCCCCCCCCCCCCCCCCCC";
    wallets["wallets"]
        .as_array_mut()
        .ok_or("wallet fixture")?
        .push(serde_json::json!({
            "id": other, "label": "Private wallet", "accounts": []
        }));
    let (origin, server) = serve(vec![(200, wallets.to_string())]);
    let root = TestRoot::new();
    root.write_profiles(&[("personal", &origin, "user")]);
    let output = run_cli(&["wallet", "rm", "01JC2X", "--yes", "--json"], Some(&root));
    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(2), "{message}");
    assert!(output.stdout.is_empty());
    assert!(message.contains("matches several wallets"));
    assert!(
        message.contains("Usage: bitgarth wallet delete [OPTIONS] <WALLET>"),
        "{message}"
    );
    assert!(message.contains("bitgarth wallet list"));
    for private in [
        "Cold storage",
        "Private wallet",
        "01JC2XAAAAAAAAAAAAAAAAAAAA",
        other,
    ] {
        assert!(!message.contains(private), "{message}");
    }
    let requests = server.join().map_err(|_| "test server stopped")?;
    assert_eq!(requests.len(), 1);
    assert!(requests[0].starts_with("GET /api/v1/wallets "));
    Ok(())
}

#[test]
fn closed_stderr_preserves_refusal_status() -> io::Result<()> {
    let root = TestRoot::new();
    for (args, code) in [
        (["settings", "unset"].as_slice(), 2),
        (["auth", "logout"].as_slice(), 4),
        (["api", "wallets", "-q", ".wallets[x]"].as_slice(), 2),
    ] {
        let output = cli_command(args, Some(&root))
            .stderr(closed_stderr()?)
            .output()?;
        assert_eq!(output.status.code(), Some(code), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
    }
    Ok(())
}

#[test]
fn closed_stderr_preserves_api_file_summary() -> io::Result<()> {
    let response = "{\n  \"private\": \"SYNTHETIC_RESPONSE\"\n}\n";
    let (origin, server) = serve(vec![(200, response.to_owned())]);
    let root = TestRoot::new();
    root.write_profiles(&[("synthetic", &origin, "fixture-user")]);
    let file = "response.json";
    let output = cli_command(&["api", "wallets", "-o", file, "--json"], Some(&root))
        .current_dir(&root.home)
        .stderr(closed_stderr()?)
        .output()?;
    assert_eq!(fs::read(root.home.join(file))?, response.as_bytes());
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output.stdout)?,
        serde_json::json!({"file":file})
    );
    assert!(server.join().is_ok());
    Ok(())
}

#[test]
fn closed_stderr_preserves_archive_file_summary() -> Result<(), Box<dyn std::error::Error>> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    let password = "synthetic archive password";
    let bytes = wallet_archive_fixture(Some(password))?;
    let summary = serde_json::json!({"encrypted":true});
    let response = serde_json::json!({"zip_base64":STANDARD.encode(&bytes),"summary":summary});
    let (origin, server) = serve(vec![(200, response.to_string())]);
    let root = TestRoot::new();
    root.write_profiles(&[("synthetic", &origin, "fixture-user")]);
    let file = "wallet.zip";
    let mut command = cli_command(
        &["export", "wallet-data", "-o", file, "--json"],
        Some(&root),
    );
    command.current_dir(&root.home).stderr(closed_stderr()?);
    let output = command_output_with_input(command, password);
    assert_eq!(fs::read(root.home.join(file))?, bytes);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output.stdout)?,
        serde_json::json!({"file":file,"summary":summary})
    );
    assert!(server.join().is_ok());
    Ok(())
}

fn closed_stderr() -> io::Result<io::PipeWriter> {
    let (reader, writer) = io::pipe()?;
    drop(reader);
    Ok(writer)
}

#[test]
fn logout_selection_requires_flag() -> io::Result<()> {
    let (home, home_origin) = unused_origin()?;
    let (work, work_origin) = unused_origin()?;
    let profiles = [
        ("work", work_origin.as_str(), "user-w", WORK_CLIENT_KEY),
        ("home", home_origin.as_str(), "user-h", CLIENT_KEY),
    ];
    for (default, inherited, extra) in [
        (Some("home"), Some("home"), ["--local-only"].as_slice()),
        (Some("home"), Some("home"), [].as_slice()),
        (Some("home"), Some("work"), ["--json"].as_slice()),
        (None, Some("work"), ["--local-only", "--json"].as_slice()),
        (None, None, [].as_slice()),
    ] {
        let root = TestRoot::new();
        root.write_keyed_store(&profiles, "full", default);
        let before = fs::read(root.profiles_path())?;
        let args = [&["auth", "logout"], extra].concat();
        let mut command = cli_command(&args, Some(&root));
        if let Some(inherited) = inherited {
            command.env("BITGARTH_PROFILE", inherited);
        }
        let output = command.output()?;
        let message = stderr(&output);
        assert_eq!(output.status.code(), Some(2), "{message}");
        assert!(output.stdout.is_empty());
        assert!(message.contains("Usage: bitgarth auth logout --profile <NAME>"));
        assert!(message.contains("auth status") && !message.contains("auth switch"));
        assert!(!message.contains("home") && !message.contains("work"));
        assert_eq!(fs::read(root.profiles_path())?, before);
        assert!(matches!(home.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock));
        assert!(matches!(work.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock));
    }
    Ok(())
}

#[test]
fn logout_selection_empty_and_unknown_targets() -> io::Result<()> {
    let root = TestRoot::new();
    let empty = run_cli(&["auth", "logout"], Some(&root));
    assert_eq!(empty.status.code(), Some(4));
    assert!(stderr(&empty).contains("auth login"));
    assert!(!root.profiles_path().exists());

    let (listener, origin) = unused_origin()?;
    root.write_profiles(&[("home", &origin, "user-h")]);
    let before = fs::read(root.profiles_path())?;
    let inherited = cli_command(&["auth", "logout"], Some(&root))
        .env("BITGARTH_PROFILE", "inherited-private-name")
        .output()?;
    let explicit = run_cli(&["auth", "logout", "--profile", "typed-name"], Some(&root));
    for (output, selector, show_selector) in [
        (inherited, "inherited-private-name", false),
        (explicit, "typed-name", true),
    ] {
        let message = stderr(&output);
        assert_eq!(output.status.code(), Some(4), "{message}");
        assert!(output.stdout.is_empty());
        assert_eq!(message.contains(selector), show_selector);
        assert!(message.contains("Usage: bitgarth auth logout --profile <NAME>"));
        assert!(message.contains("auth status"));
        assert!(!message.contains("home"));
        assert!(!message.contains("auth switch") && !message.contains("auth login"));
        assert_eq!(fs::read(root.profiles_path())?, before);
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
        );
    }
    Ok(())
}

#[test]
fn logout_selection_revokes_only_the_target() -> io::Result<()> {
    for (args, inherited, status, sole) in [
        (["auth", "logout"].as_slice(), None, 200, true),
        (
            ["--profile", "work", "auth", "logout"].as_slice(),
            None,
            200,
            false,
        ),
        (
            ["auth", "logout", "--profile", "work"].as_slice(),
            None,
            401,
            false,
        ),
        (
            ["auth", "logout", "--profile=work"].as_slice(),
            Some("home"),
            200,
            false,
        ),
        (
            ["auth", "logout", "--profile=work"].as_slice(),
            Some("home"),
            500,
            false,
        ),
    ] {
        let (origin, server) = serve(vec![(status, r#"{"status":"revoked"}"#.to_owned())]);
        let (home, home_origin) = unused_origin()?;
        let root = TestRoot::new();
        let profiles = [
            ("work", origin.as_str(), "user-w", WORK_CLIENT_KEY),
            ("home", home_origin.as_str(), "user-h", CLIENT_KEY),
        ];
        root.write_keyed_store(
            if sole { &profiles[..1] } else { &profiles },
            "full",
            (!sole).then_some("home"),
        );
        let before = fs::read(root.profiles_path())?;
        let mut command = cli_command(args, Some(&root));
        if let Some(inherited) = inherited {
            command.env("BITGARTH_PROFILE", inherited);
        }
        let output = command.output()?;
        let message = stderr(&output);
        assert_eq!(
            output.status.code(),
            Some(i32::from(status == 500)),
            "{message}"
        );
        if status == 500 {
            assert!(message.contains("logout incomplete"));
            assert_eq!(fs::read(root.profiles_path())?, before);
        } else {
            if status == 401 {
                assert!(message.contains("already revoked"));
            }
            assert!(message.contains("Removed profile work"));
            let saved = fs::read_to_string(root.profiles_path())?;
            assert!(!saved.contains("work") && !saved.contains(WORK_CLIENT_KEY));
            assert_eq!(saved.contains("home"), !sole);
            assert_eq!(saved.contains(CLIENT_KEY), !sole);
            if !sole {
                let store: serde_json::Value = serde_json::from_str(&saved)?;
                assert_eq!(store["default"], "home");
            }
        }
        assert!(matches!(home.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock));
        let requests = server.join().unwrap_or_default();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].starts_with("DELETE /api/v1/clients/self "));
        assert!(requests[0].contains(&format!("authorization: Bearer {WORK_CLIENT_KEY}")));
    }
    Ok(())
}

#[test]
fn logout_selection_local_only_does_not_contact_either_origin() -> io::Result<()> {
    let (home, home_origin) = unused_origin()?;
    let (work, work_origin) = unused_origin()?;
    let root = TestRoot::new();
    root.write_keyed_store(
        &[
            ("work", work_origin.as_str(), "user-w", WORK_CLIENT_KEY),
            ("home", home_origin.as_str(), "user-h", CLIENT_KEY),
        ],
        "full",
        Some("home"),
    );
    let output = cli_command(
        &["auth", "logout", "--json", "--local-only", "--profile=work"],
        Some(&root),
    )
    .env("BITGARTH_PROFILE", "home")
    .output()?;
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stderr(&output).contains("until you revoke it in the web app"));
    let result: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(
        result,
        serde_json::json!({"profile": "work", "origin": work_origin, "revoked": false})
    );
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(root.profiles_path())?)?;
    assert_eq!(saved["default"], "home");
    assert_eq!(saved["profiles"].as_array().map(Vec::len), Some(1));
    assert_eq!(saved["profiles"][0]["client_key"], CLIENT_KEY);
    assert!(matches!(home.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock));
    assert!(matches!(work.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock));
    Ok(())
}

#[test]
fn logout_selection_help_explains_the_environment_exception() -> io::Result<()> {
    for args in [
        ["--help"].as_slice(),
        ["auth", "logout", "--help"].as_slice(),
    ] {
        let output = cli_command(args, None)
            .env("BITGARTH_PROFILE", "inherited-private-name")
            .output()?;
        assert!(output.status.success());
        let help = stdout(&output);
        assert!(help.contains("BITGARTH_PROFILE") && help.contains("--profile"));
        assert!(help.contains("multiple saved profiles"));
        assert!(!help.contains("inherited-private-name"));
        if args.starts_with(&["auth", "logout"]) {
            assert!(
                help.contains("An unknown BITGARTH_PROFILE prevents logout"),
                "{help}"
            );
        }
    }
    Ok(())
}

#[test]
fn settings_unset_help_lists_only_unsettable_keys() {
    let root = TestRoot::new();
    let output = run_cli(&["settings", "unset", "--help"], Some(&root));
    assert!(output.status.success());
    let help = stdout(&output);
    assert!(help.contains("Only mempool-url, etherscan-url and hledger-prefix can be unset."));
    assert!(!help.contains("possible values"), "{help}");
}

#[test]
fn logout_selection_invalid_inherited_profile_stays_private() -> io::Result<()> {
    let root = TestRoot::new();
    let output = cli_command(&["auth", "logout"], Some(&root))
        .env("BITGARTH_PROFILE", " private-environment-name")
        .output()?;
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let message = stderr(&output);
    assert!(message.contains("--profile") && message.contains("forbidden whitespace"));
    assert!(!message.contains("private-environment-name"));
    Ok(())
}

#[test]
fn logout_selection_explicit_flag_overrides_malformed_environment() -> io::Result<()> {
    let (listener, origin) = unused_origin()?;
    for args in [
        ["--profile", "work", "auth", "logout", "--local-only"].as_slice(),
        ["auth", "logout", "--local-only", "--profile=work"].as_slice(),
    ] {
        for inherited in [
            OsStr::new(" invalid-env"),
            OsStr::from_bytes(b"invalid-\xFF"),
        ] {
            let root = TestRoot::new();
            root.write_store(
                &[("home", &origin, "user-h"), ("work", &origin, "user-w")],
                "full",
                Some("home"),
            );
            let output = cli_command(args, Some(&root))
                .env("BITGARTH_PROFILE", inherited)
                .output()?;
            let message = stderr(&output);
            assert!(output.status.success(), "{args:?}: {message}");
            assert!(message.contains("Removed profile work"));
            let saved: serde_json::Value =
                serde_json::from_slice(&fs::read(root.profiles_path())?)?;
            assert_eq!(saved["default"], "home");
            assert_eq!(saved["profiles"].as_array().map(Vec::len), Some(1));
            assert_eq!(saved["profiles"][0]["name"], "home");
        }
    }
    assert!(matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock));
    Ok(())
}

#[test]
fn balance_renders_values_and_sends_the_key_only_in_the_header() {
    let (origin, server) = serve(vec![(200, WALLETS.to_owned())]);
    let root = TestRoot::new();
    root.write_profiles(&[("personal", &origin, "remote-user")]);
    let output = run_cli(&["bs"], Some(&root));
    assert!(output.status.success(), "{}", stderr(&output));
    let stdout = stdout(&output);
    assert!(stdout.contains("Cold storage"));
    assert!(stdout.contains("Savings"));
    assert!(stdout.contains("1.2345 BTC"));
    assert!(stdout.contains("74,070.00 EUR"));
    assert!(stdout.contains("Total"));
    assert!(!stdout.contains(CLIENT_KEY));
    assert!(!stderr(&output).contains(CLIENT_KEY));
    let requests = server.join().unwrap_or_default();
    assert!(requests[0].starts_with("GET /api/v1/wallets "));
    assert!(requests[0].contains(&format!("authorization: Bearer {CLIENT_KEY}")));
}

#[test]
fn legacy_balance_logins_still_show_balances() {
    let body = include_str!("../../../tests/fixtures/client_api/wallet-balances.json");
    let (origin, server) = serve(vec![(200, body.to_owned())]);
    let root = TestRoot::new();
    root.write_store(&[("old", &origin, "remote-user")], "balances_read", None);
    let output = run_cli(&["balancesheet"], Some(&root));
    assert!(output.status.success(), "{}", stderr(&output));
    let stdout = stdout(&output);
    assert!(stdout.contains("Alpha"));
    assert!(
        stdout
            .contains("provisional (first successful sync pending, inactive account not syncing)")
    );
    assert!(stdout.contains("1.2345 BTC"));
    assert!(stderr(&output).contains("auth login"));
    let requests = server.join().unwrap_or_default();
    assert!(requests[0].starts_with("GET /api/v1/wallet-balances "));
}

#[test]
fn explicit_manual_asset_id_never_falls_back_to_another_network() {
    let search = r#"{"results":[{"asset_instance_id":{"asset_id":"algorand","network_id":"algorand-mainnet"},"unit_code":"ALGO","asset_name":"Algorand","network_name":"Algorand"}]}"#;
    let (origin, server) = serve(vec![(200, WALLETS.to_owned()), (200, search.to_owned())]);
    let root = TestRoot::new();
    root.write_profiles(&[("mine", &origin, "user-a")]);
    let result = run_cli(
        &["account", "add", "manual", "algorand@ethereum-mainnet"],
        Some(&root),
    );
    assert_eq!(result.status.code(), Some(2));
    assert!(stderr(&result).contains("exact ID"));
    assert_eq!(server.join().unwrap_or_default().len(), 2);
}

#[test]
fn price_history_shows_the_exact_unit_price_and_timestamp() {
    let body = r#"{"prices_enabled":false,"assets":[{"key":"token","name":"Token"}],"selected":"token","currency":"USD","resolved_from":"2026-01-01","resolved_to":"2026-01-01","entries":[{"YourPrice":{"at":"2026-01-01T09:04:53Z","price":"0.00001234","note":"first\nsecond"}}],"page":1,"total_entries":1}"#;
    let (origin, server) = serve(vec![(200, body.to_owned())]);
    let root = TestRoot::new();
    root.write_profiles(&[("mine", &origin, "user-a")]);
    let result = run_cli(&["price", "history", "token"], Some(&root));
    assert!(result.status.success(), "{}", stderr(&result));
    let text = stdout(&result);
    assert!(text.contains("0.00001234 USD"));
    assert!(text.contains("2026-01-01T09:04:53Z"));
    assert!(text.contains(r"first\nsecond"));
    assert!(server.join().is_ok());
}

#[test]
fn transaction_pages_include_later_pending_rows() {
    let body = r#"{"kind":"native","wallet_label":"Cold storage","unit_code":"BTC","address_scheme":"standard","network":"mainnet","account_mode":"transactions","pending":{"end":51,"total":51,"rows":[{"tx_hash":"pendinghash","status":"pending","direction":"incoming","occurred_at":"2026-01-01T00:00:00Z","value":{"formatted_value":"1"}}]},"confirmed":{"end":0,"total":2,"rows":[]}}"#;
    let (origin, server) = serve(vec![(200, WALLETS.to_owned()), (200, body.to_owned())]);
    let root = TestRoot::new();
    root.write_profiles(&[("mine", &origin, "user-a")]);
    let result = run_cli(
        &["account", "transactions", "Savings", "--page", "2"],
        Some(&root),
    );
    assert!(result.status.success(), "{}", stderr(&result));
    assert!(stdout(&result).contains("pendinghash"));
    assert!(!stderr(&result).contains("--page 3"));
    let requests = server.join().unwrap_or_default();
    assert!(requests[1].contains("pending_page=2"));
}

#[test]
fn xpub_with_multiple_active_schemes_never_defaults_to_an_unused_scheme() {
    let inspect = r#"{"suggested_scheme":"legacy","schemes":[{"address_scheme":"legacy","first_address":"one","has_activity":false,"already_linked":false},{"address_scheme":"nested_segwit","first_address":"two","has_activity":true,"already_linked":false},{"address_scheme":"native_segwit","first_address":"three","has_activity":true,"already_linked":false}]}"#;
    let (origin, server) = serve(vec![
        (200, WALLETS.to_owned()),
        (200, inspect.to_owned()),
        (200, "{}".to_owned()),
    ]);
    let root = TestRoot::new();
    root.write_profiles(&[("mine", &origin, "user-a")]);
    let key = format!("xpub{}", "a".repeat(107));
    let result = run_cli(&["account", "add", "bitcoin", &key, "--json"], Some(&root));
    assert!(result.status.success(), "{}", stderr(&result));
    let requests = server.join().unwrap_or_default();
    assert!(requests[2].contains(r#""address_scheme":"nested_segwit""#));
}

#[test]
fn json_output_is_the_server_response_unchanged() {
    let (origin, server) = serve(vec![(200, WALLETS.to_owned())]);
    let root = TestRoot::new();
    root.write_profiles(&[("personal", &origin, "remote-user")]);
    let output = run_cli(&["wallet", "list", "--json"], Some(&root));
    assert!(output.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
    let expected: serde_json::Value = serde_json::from_str(WALLETS).unwrap_or_default();
    assert_eq!(parsed, expected);
    assert!(server.join().is_ok());
}

#[test]
fn rejected_keys_and_missing_permissions_exit_four_with_guidance() {
    let (origin, server) = serve(vec![(
        401,
        r#"{"code":"unauthorized","message":"Invalid Client Key"}"#.to_owned(),
    )]);
    let root = TestRoot::new();
    root.write_profiles(&[("personal", &origin, "remote-user")]);
    let revoked = run_cli(&["wallet", "list"], Some(&root));
    assert_eq!(revoked.status.code(), Some(4));
    assert!(stderr(&revoked).contains("no longer accepts profile personal"));
    assert!(server.join().is_ok());

    let (origin, server) = serve(vec![
        (200, WALLETS.to_owned()),
        (
            403,
            r#"{"code":"forbidden","message":"This paired client does not have full permission."}"#
                .to_owned(),
        ),
    ]);
    let root = TestRoot::new();
    root.write_store(&[("viewer", &origin, "remote-user")], "read", None);
    let denied = run_cli(&["wallet", "rename", "Cold storage", "Vault"], Some(&root));
    assert_eq!(denied.status.code(), Some(4));
    let message = stderr(&denied);
    assert!(message.contains("does not have full permission"));
    assert!(message.contains("Profile viewer is read-only"));
    assert!(message.contains("--allow-insecure-http"));
    let requests = server.join().unwrap_or_default();
    assert!(requests[1].starts_with("PATCH /api/v1/wallets/01JC2XAAAAAAAAAAAAAAAAAAAA "));
    assert!(requests[1].ends_with(r#"{"label":"Vault"}"#));
}

#[test]
fn deletion_without_a_terminal_requires_yes() {
    let (origin, server) = serve(vec![(200, WALLETS.to_owned())]);
    let root = TestRoot::new();
    root.write_profiles(&[("personal", &origin, "remote-user")]);
    let refused = run_cli(&["wallet", "delete", "cold storage"], Some(&root));
    assert_eq!(refused.status.code(), Some(2));
    assert!(stderr(&refused).contains("pass --yes"));
    let requests = server.join().unwrap_or_default();
    assert_eq!(requests.len(), 1);
}

const ACCOUNT: &str = "01JC2XBBBBBBBBBBBBBBBBBBBB";
const STATEMENT: &str = include_str!("../../../docs/user/examples/savings-bitcoin-2025.csv");
const CSV_HEADER: &str = concat!(
    "date,description,amount,currency,balance,txid,amount_excluding_fee,fee,network_fee,",
    "transaction_status,direction,timestamp,block_height,block_hash,network,account_id,",
    "account_label,wallet_label,label,category,owned_input_total,owned_output_total,",
    "fiat_currency,fiat_rate,fiat_source,fiat_amount,fiat_amount_excluding_fee,fiat_fee,",
    "address_detail,input_addresses,output_addresses,inputs_json,outputs_json\r\n"
);

fn transaction_download(name: &str) -> serde_json::Value {
    serde_json::json!({
        "file_name":name, "csv":CSV_HEADER,
        "summary":{
            "account_id":ACCOUNT,"from":null,"to":null,"include_pending":false,
            "timezone":"Europe/Amsterdam","plaintext":true,"history_coverage":"limited",
            "rows":0,"pending_rows":0,"balance_reliability":{"final":0,"unknown":0},
            "date_order_blank_balances":0,"partial_address_rows":0,"fallback_time_rows":0,
            "warnings":["Plan limit reached.","History is syncing."]
        }
    })
}

#[test]
fn transaction_format_equivalence() -> Result<(), Box<dyn std::error::Error>> {
    let name = "savings-bitcoin-2026-11-20.csv";
    let csv = CSV_HEADER;
    for (options, relative_file) in [
        (&[][..], name),
        (&["-f", "csv", "-o", "statement"][..], "statement"),
        (
            &["--format", "csv", "--output", "statement.json"][..],
            "statement.json",
        ),
        (
            &["--format=csv", "-o", "books"][..],
            "books/savings-bitcoin-2026-11-20.csv",
        ),
    ] {
        let root = TestRoot::new();
        fs::create_dir(root.root.join("books"))?;
        let (origin, server) = serve(vec![
            (200, WALLETS.to_owned()),
            (200, transaction_download(name).to_string()),
        ]);
        root.write_profiles(&[("personal", &origin, "user")]);
        let mut args = vec!["export", "transactions", "Savings", "--json"];
        args.extend_from_slice(options);
        let output = cli_command(&args, Some(&root))
            .current_dir(&root.root)
            .output()?;
        assert!(output.status.success(), "{}", stderr(&output));
        let file = std::path::Path::new(relative_file);
        assert_eq!(fs::read(root.root.join(file))?, csv.as_bytes());
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&output.stdout)?["file"],
            file.to_string_lossy().as_ref()
        );
        assert!(stderr(&output).contains("unencrypted"));
        assert_eq!(server.join().unwrap_or_default().len(), 2);
    }

    let root = TestRoot::new();
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let origin = format!("http://{}", listener.local_addr()?);
    root.write_profiles(&[("personal", &origin, "user")]);
    let unsupported = cli_command(
        &[
            "export",
            "transactions",
            "Savings",
            "--format",
            "json",
            "-o",
            "statement",
        ],
        Some(&root),
    )
    .current_dir(&root.root)
    .output()?;
    assert_eq!(unsupported.status.code(), Some(2));
    assert!(stderr(&unsupported).contains("invalid value"));
    assert!(unsupported.stdout.is_empty());
    assert!(!root.root.join("statement").exists());
    assert!(
        matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
    );
    Ok(())
}

#[test]
fn file_feedback_collision() -> Result<(), Box<dyn std::error::Error>> {
    let root = TestRoot::new();
    let name = "savings-bitcoin-2026-11-20.csv";
    let dir = root.root.join("books");
    fs::create_dir(&dir)?;
    fs::write(dir.join(name), b"another process")?;
    let (origin, server) = serve(vec![
        (200, WALLETS.to_owned()),
        (200, transaction_download(name).to_string()),
    ]);
    root.write_profiles(&[("personal", &origin, "user")]);
    let output = cli_command(
        &[
            "export",
            "transactions",
            "Savings",
            "--output",
            "./books",
            "--json",
        ],
        Some(&root),
    )
    .current_dir(&root.root)
    .output()?;
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(output.stdout.is_empty());
    let message = stderr(&output);
    assert!(message.contains(&format!("./books/{name}")), "{message}");
    assert!(message.contains("--overwrite"));
    assert_eq!(fs::read(dir.join(name))?, b"another process");
    assert_eq!(fs::read_dir(dir)?.count(), 1);
    assert!(server.join().is_ok());
    Ok(())
}

#[test]
fn transactions_tax_period() -> Result<(), Box<dyn std::error::Error>> {
    use serde_json::json;
    let mut download = transaction_download("../ignored.csv");
    let csv = STATEMENT
        .replace("01JGFJJZ00DQJQJWQGJ8NDZSM6", ACCOUNT)
        .replace("Savings", "\"Private, \"\"label\"\"\r\nrecord\"");
    download["csv"] = json!(csv);
    let summary = &mut download["summary"];
    summary["from"] = json!("2025-04-06");
    summary["to"] = json!("2026-04-05");
    summary["include_pending"] = json!(true);
    summary["rows"] = json!(5);
    summary["pending_rows"] = json!(1);
    summary["balance_reliability"]["final"] = json!(4);
    summary["history_coverage"] = json!("complete");
    summary["warnings"] = json!([]);
    let wallets = WALLETS.replace("Savings", "Cold Storage").replace(
        &format!(r#""native_account_id": "{ACCOUNT}""#),
        r#""native_account_id": "internal-id""#,
    );
    let (origin, server) = serve(vec![(200, wallets), (200, download.to_string())]);
    let root = TestRoot::new();
    root.write_store(&[("personal", &origin, "user")], "read", None);
    let file = root.home.join("statement.csv");
    let output = run_cli(
        &[
            "export",
            "transactions",
            "cold STORAGE",
            "--from",
            "2025-04-06",
            "--to",
            "2026-04-05",
            "--include-pending",
            "--output",
            file.to_str().ok_or("path")?,
            "--json",
        ],
        Some(&root),
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let requests = server.join().map_err(|_| "test server stopped")?;
    assert!(requests[1].starts_with("POST /api/v1/exports/transactions "));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(
            requests[1].split_once("\r\n\r\n").ok_or("body")?.1
        )?,
        json!({"account_id":ACCOUNT,"from":"2025-04-06","to":"2026-04-05","include_pending":true})
    );
    assert_eq!(fs::read(&file)?, csv.as_bytes());
    assert_eq!(fs::metadata(&file)?.permissions().mode() & 0o077, 0);
    let mut expected = download["summary"].take();
    expected["file"] = json!(file);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output.stdout)?,
        expected
    );
    let feedback = stderr(&output);
    assert!(feedback.contains("unencrypted") && feedback.contains("Saved"));
    assert!(feedback.contains("2025-04-06") && feedback.contains("Europe/Amsterdam"));
    assert!(!feedback.contains("Private") && !feedback.contains("0e8380644d158af6"));
    Ok(())
}

#[test]
fn transactions_reject_import() {
    let root = TestRoot::new();
    let output = run_cli(&["import", "transactions"], Some(&root));
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("unrecognized subcommand"));
    let help = run_cli(&["export", "transactions", "--help"], Some(&root));
    assert!(help.status.success(), "{}", stderr(&help));
    for text in [
        "Export an account's transaction history to a file",
        "on-chain Bitcoin account",
        "suggested filename can reveal the account label",
        "-f, --format <FORMAT>",
        "[default: csv] [possible values: csv]",
        "--from",
        "--year",
        "--to",
        "--include-pending",
        "-o, --output <PATH>",
        "--overwrite",
        "unencrypted",
        "hledger",
    ] {
        assert!(stdout(&help).contains(text));
    }
}

#[test]
fn overwrite_preserves_prior_file_on_error() -> Result<(), Box<dyn std::error::Error>> {
    let root = TestRoot::new();
    let dir = root.root.join("books");
    fs::create_dir(&dir)?;
    let file = dir.join("savings-bitcoin-2026-11-20.csv");
    let old = b"previous\r\n\xff\0";
    fs::write(&file, old)?;
    let (origin, server) = serve(vec![
        (200, WALLETS.to_owned()),
        (200, r#"{"csv":"truncated"#.into()),
        (200, WALLETS.to_owned()),
        (
            422,
            r#"{"error":{"code":"validation","message":"Export failed"}}"#.into(),
        ),
        (200, WALLETS.to_owned()),
        (200, transaction_download("../escaped.csv").to_string()),
    ]);
    root.write_profiles(&[("personal", &origin, "user")]);
    for destination in [&file, &file, &dir] {
        let output = run_cli(
            &[
                "export",
                "transactions",
                "Savings",
                "--overwrite",
                "--output",
                destination.to_str().ok_or("path")?,
            ],
            Some(&root),
        );
        assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
        let message = stderr(&output);
        assert!(!message.contains("Saved"));
        if destination == &dir {
            assert!(message.contains("The server suggested an invalid CSV filename."));
            assert!(!message.contains("../escaped.csv"));
        }
        assert_eq!(fs::read(&file)?, old);
        assert_eq!(fs::read_dir(&dir)?.count(), 1);
        assert!(!root.root.join("escaped.csv").exists());
    }
    assert!(server.join().is_ok());
    Ok(())
}

#[test]
fn overwrite_creates_or_replaces_only_the_named_entry() -> Result<(), Box<dyn std::error::Error>> {
    let root = TestRoot::new();
    let download = transaction_download("../ignored.csv").to_string();
    let responses = [(200, WALLETS.to_owned()), (200, download)];
    let (origin, server) = serve([responses.clone(), responses].concat());
    root.write_profiles(&[("personal", &origin, "user")]);
    let file = root.home.join("savings.csv");
    let backup = root.home.join("backup.csv");
    for replace in [false, true] {
        if replace {
            fs::write(&file, b"prior")?;
            fs::hard_link(&file, &backup)?;
        }
        let output = run_cli(
            &[
                "export",
                "transactions",
                "Savings",
                "--output",
                file.to_str().ok_or("path")?,
                "--overwrite",
            ],
            Some(&root),
        );
        assert!(output.status.success(), "{}", stderr(&output));
        assert!(stderr(&output).contains("0 transactions"));
        assert!(stderr(&output).contains("Plan limit reached."));
        assert!(stderr(&output).contains("History is syncing."));
        assert_eq!(fs::read(&file)?, CSV_HEADER.as_bytes());
        assert_eq!(fs::metadata(&file)?.permissions().mode() & 0o077, 0);
    }
    assert_eq!(fs::read(backup)?, b"prior");
    assert!(server.join().is_ok());
    Ok(())
}

#[test]
fn transactions_preserve_link_chains_on_overwrite() -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::symlink;
    let root = TestRoot::new();
    let name = "savings-bitcoin-2026-11-20.csv";
    let responses = [
        (200, WALLETS.to_owned()),
        (200, transaction_download(name).to_string()),
    ];
    let dir = root.home.join("books");
    let link = root.home.join("statements");
    fs::create_dir(&dir)?;
    symlink("books", &link)?;
    let file = link.join(name);
    let target = root.home.join("year.csv");
    let backup = root.home.join("before.csv");
    symlink("../latest", &file)?;
    symlink("year.csv", root.home.join("latest"))?;
    let cases = [(&file, false), (&file, true), (&link, false), (&link, true)];
    let (origin, server) = serve(cases.iter().flat_map(|_| responses.clone()).collect());
    root.write_profiles(&[("personal", &origin, "user")]);
    for (path, overwrite) in cases {
        fs::write(&target, b"prior")?;
        fs::hard_link(&target, &backup)?;
        let mut args = vec![
            "export",
            "transactions",
            "Savings",
            "--json",
            "--output",
            path.to_str().ok_or("path")?,
        ];
        if overwrite {
            args.push("--overwrite");
        }
        let output = run_cli(&args, Some(&root));
        if overwrite {
            assert!(output.status.success(), "{}", stderr(&output));
            let summary: serde_json::Value = serde_json::from_slice(&output.stdout)?;
            assert_eq!(summary["file"], serde_json::json!(file));
            assert!(stderr(&output).contains(&format!("Saved {}", file.display())));
            assert_eq!(fs::read(&target)?, CSV_HEADER.as_bytes());
            assert_eq!(fs::metadata(&target)?.permissions().mode() & 0o077, 0);
        } else {
            assert_eq!(output.status.code(), Some(2));
            assert!(output.stdout.is_empty());
            let message = stderr(&output);
            assert!(message.contains(&file.display().to_string()), "{message}");
            assert!(message.contains("--overwrite"));
            assert!(!message.contains(&target.display().to_string()));
            assert_eq!(fs::read(&target)?, b"prior");
        }
        assert_eq!(fs::read_link(&link)?, Path::new("books"));
        assert_eq!(fs::read_link(&file)?, Path::new("../latest"));
        assert_eq!(
            fs::read_link(root.home.join("latest"))?,
            Path::new("year.csv")
        );
        assert_eq!(fs::read(&backup)?, b"prior");
        fs::remove_file(&backup)?;
    }
    assert!(server.join().is_ok());
    Ok(())
}

#[test]
fn transactions_paths() -> Result<(), Box<dyn std::error::Error>> {
    let name = format!("account-{ACCOUNT}-bitcoin-2026-11-20.csv");
    let download = transaction_download(&name);
    let (origin, server) = serve(vec![(200, WALLETS.to_owned()), (200, download.to_string())]);
    let root = TestRoot::new();
    root.write_profiles(&[("personal", &origin, "user")]);
    let output = run_cli(
        &[
            "export",
            "transactions",
            "01JC",
            "--output",
            root.root.to_str().ok_or("path")?,
        ],
        Some(&root),
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(output.stdout.is_empty());
    for text in [
        "0 transactions",
        "limited",
        "Plan limit reached.",
        "History is syncing.",
    ] {
        assert!(stderr(&output).contains(text), "{}", stderr(&output));
    }
    assert_eq!(fs::read(root.root.join(name))?, CSV_HEADER.as_bytes());
    let requests = server.join().map_err(|_| "test server stopped")?;
    assert!(requests[1].contains(r#""include_pending":false"#));
    Ok(())
}

#[test]
fn transactions_year_and_full_id() -> Result<(), Box<dyn std::error::Error>> {
    let name = "savings-bitcoin-2024.csv";
    let mut download = transaction_download(name);
    download["summary"]["from"] = "2024-01-01".into();
    download["summary"]["to"] = "2024-12-31".into();
    download["summary"]["warnings"][0] = "Warning\u{1b}[2J".into();
    let wallets = WALLETS
        .replace("single_address", "extended_pubkey")
        .replace("\"active\"", "\"inactive\"");
    let (origin, server) = serve(vec![(200, wallets), (200, download.to_string())]);
    let root = TestRoot::new();
    root.write_profiles(&[("personal", &origin, "user")]);
    let output = run_cli(
        &[
            "export",
            "transactions",
            ACCOUNT,
            "--year",
            "2024",
            "--output",
            root.root.to_str().ok_or("path")?,
        ],
        Some(&root),
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(!stderr(&output).contains('\u{1b}'));
    assert_eq!(fs::read(root.root.join(name))?, CSV_HEADER.as_bytes());
    let requests = server.join().map_err(|_| "test server stopped")?;
    assert!(requests[1].contains(r#""from":"2024-01-01""#));
    assert!(requests[1].contains(r#""to":"2024-12-31""#));
    Ok(())
}

#[test]
fn transactions_invalid_periods_and_empty_queries_fail_before_login() {
    let root = TestRoot::new();
    for args in [
        &[][..],
        &["   "],
        &["a", "--year", "25"],
        &["a", "--from", "2025-01-01"],
        &["a", "--to", "2025-01-01"],
        &[
            "a",
            "--year",
            "2025",
            "--from",
            "2025-01-01",
            "--to",
            "2025-03-01",
        ],
        &["a", "--from", "2025-02-29", "--to", "2025-03-01"],
        &["a", "--from", "2025-03-02", "--to", "2025-03-01"],
        &["a", "--from", "2025-1-01", "--to", "2025-02-01"],
    ] {
        let args = [&["export", "transactions"][..], args].concat();
        let output = run_cli(&args, Some(&root));
        assert_eq!(output.status.code(), Some(2), "{args:?}");
    }
}

#[test]
fn transactions_match_all_accounts_before_checking_asset() -> Result<(), Box<dyn std::error::Error>>
{
    let other = "01JD2XCCCCCCCCCCCCCCCCCCCC";
    let mut wallets: serde_json::Value = serde_json::from_str(WALLETS)?;
    let accounts = &mut wallets["wallets"][0]["accounts"];
    let mut eth = accounts[0].clone();
    eth["asset"] = "ethereum".into();
    eth["account_id"] = other.into();
    accounts.as_array_mut().ok_or("accounts")?.push(eth);
    let queries = ["Savings", "01J", "Missing", other];
    let (origin, server) = serve(vec![(200, wallets.to_string()); queries.len()]);
    let root = TestRoot::new();
    root.write_profiles(&[("personal", &origin, "user")]);
    for query in queries {
        let output = run_cli(&["export", "transactions", query], Some(&root));
        assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
        assert!(output.stdout.is_empty());
        assert!(stderr(&output).contains("bitgarth account list"));
        if query == "Savings" {
            let ambiguous = stderr(&output);
            assert!(ambiguous.contains("matches several accounts"));
            assert!(
                ambiguous.contains("Usage: bitgarth export transactions [OPTIONS] <ACCOUNT>"),
                "{ambiguous}"
            );
            assert!(!ambiguous.contains(ACCOUNT) && !ambiguous.contains(other));
        }
    }
    assert!(
        server
            .join()
            .map_err(|_| "test server stopped")?
            .iter()
            .all(|request| request.starts_with("GET /api/v1/wallets "))
    );
    Ok(())
}

#[test]
fn transactions_reject_invalid_records_with_matching_totals()
-> Result<(), Box<dyn std::error::Error>> {
    let root = TestRoot::new();
    let file = root.root.join("report.csv");
    let first = STATEMENT
        .lines()
        .nth(1)
        .ok_or("example")?
        .replace("01JGFJJZ00DQJQJWQGJ8NDZSM6", ACCOUNT);
    let mut download = transaction_download("savings-bitcoin-2025.csv");
    let summary = &mut download["summary"];
    summary["rows"] = 1.into();
    summary["from"] = "2025-01-01".into();
    summary["to"] = "2025-12-31".into();
    summary["balance_reliability"]["final"] = 1.into();
    summary["history_coverage"] = "complete".into();
    let records = [
        "garbage".into(),
        format!("{first},"),
        first.replace(ACCOUNT, "01JGFJJZ00DQJQJWQGJ8NDZSM6"),
        first.replace("2025-12-27", "2026-01-01"),
        first.replace(",confirmed,", ",pending,"),
        first.replace(",confirmed,", ",dropped,"),
        first.replace(",BTC,0.00310500,", ",BTC,,"),
        first.replace(",complete,", ",partial,"),
        first.replace(",Savings,", ",\"Savings\"tail,"),
        first.replace(",Savings,", ",Savings\rtail,"),
    ];
    let mut responses = Vec::new();
    for row in &records {
        download["csv"] = format!("{CSV_HEADER}{row}\r\n").into();
        responses.extend([(200, WALLETS.to_owned()), (200, download.to_string())]);
    }
    let (origin, server) = serve(responses);
    root.write_profiles(&[("personal", &origin, "user")]);
    for i in 0..records.len() {
        let output = run_cli(
            &[
                "export",
                "transactions",
                "Savings",
                "--year",
                "2025",
                "--json",
                "--output",
                file.to_str().ok_or("path")?,
            ],
            Some(&root),
        );
        assert_eq!(
            output.status.code(),
            Some(1),
            "case {i}: {}",
            stderr(&output)
        );
        assert!(output.stdout.is_empty() && !stderr(&output).contains("Saved"));
        assert!(!file.exists());
    }
    assert!(server.join().is_ok());
    Ok(())
}

#[test]
fn transactions_reject_bad_downloads_before_writing() -> Result<(), Box<dyn std::error::Error>> {
    use serde_json::json;
    let root = TestRoot::new();
    let dir = root.root.join("books");
    fs::create_dir(&dir)?;
    let good = transaction_download("savings-bitcoin-2026-11-20.csv");
    let mut responses = Vec::new();
    for (field, value) in [
        ("/csv", json!("private bytes")),
        ("/csv", json!(format!("{CSV_HEADER}private bytes\r\n"))),
        ("/summary/account_id", json!("wrong")),
        ("/summary/rows", json!(1)),
        ("/summary/from", json!("2025-01-01")),
        ("/summary/include_pending", json!(true)),
        ("/summary/plaintext", json!(false)),
        ("/summary/balance_reliability/unknown", json!(1)),
        ("/summary/partial_address_rows", json!(1)),
        ("/summary/fallback_time_rows", json!(1)),
        ("/summary/date_order_blank_balances", json!(1)),
        ("/file_name", json!("../escaped.csv")),
    ] {
        let mut bad = good.clone();
        *bad.pointer_mut(field).ok_or("response field")? = value;
        responses.extend([(200, WALLETS.to_owned()), (200, bad.to_string())]);
    }
    responses.extend([
        (200, WALLETS.to_owned()),
        (200, r#"{"csv":"private bytes"#.into()),
    ]);
    let cases = responses.len() / 2;
    let (origin, server) = serve(responses);
    root.write_profiles(&[("personal", &origin, "user")]);
    for _ in 0..cases {
        let output = run_cli(
            &[
                "export",
                "transactions",
                "Savings",
                "--json",
                "--output",
                dir.to_str().ok_or("path")?,
            ],
            Some(&root),
        );
        assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
        assert!(output.stdout.is_empty());
        let error = stderr(&output);
        assert!(error.contains("unencrypted"));
        for hidden in ["Saved", "Plan limit reached.", "private bytes"] {
            assert!(!error.contains(hidden));
        }
    }
    assert!(server.join().is_ok());
    assert_eq!(fs::read_dir(dir)?.count(), 0);
    assert!(!root.root.join("escaped.csv").exists());
    Ok(())
}

#[test]
fn path_feedback_inputs() -> Result<(), Box<dyn std::error::Error>> {
    let root = TestRoot::new();
    let request = root.home.join("request.json");
    fs::write(&request, b"{\n  \"PRIVATE_BODY\":,\n}")?;
    let bad = cli_command(&["api", "wallets", "--input"], Some(&root))
        .arg(&request)
        .output()?;
    assert!(stderr(&bad).contains("request.json"));
    assert!(!stderr(&bad).contains("PRIVATE_BODY"));
    assert!(
        stderr(&bad).contains("line 2 column 18"),
        "{}",
        stderr(&bad)
    );
    assert_path_feedback(&bad, &request.display().to_string(), 2);

    let missing = root.home.join("missing request\n\x1b.json");
    let unreadable = root.home.join("request directory");
    fs::create_dir(&unreadable)?;
    let wrong_encoding = root.home.join("invalid-encoding.json");
    fs::write(&wrong_encoding, b"PRIVATE_ENCODING\xff")?;
    for (path, name) in [
        (&missing, r"missing request\n\u{1b}.json"),
        (&unreadable, "request directory"),
        (&wrong_encoding, "invalid-encoding.json"),
    ] {
        let output = cli_command(&["api", "wallets", "--input"], Some(&root))
            .arg(path)
            .output()?;
        assert_path_feedback(&output, name, 2);
        assert!(!stderr(&output).contains("PRIVATE_ENCODING"));
    }

    fs::create_dir(root.home.join("-"))?;
    let dash_directory = cli_command(&["api", "wallets", "--input=-/"], Some(&root))
        .current_dir(&root.home)
        .output()?;
    assert_path_feedback(&dash_directory, "from -/", 2);

    let args = ["api", "wallets", "--method", "POST", "--input", "-"];
    let stdin = run_cli_with_input(&args, Some(&root), "{\"PRIVATE_STDIN\":}");
    assert_path_feedback(&stdin, "stdin", 2);
    assert!(!stderr(&stdin).contains("PRIVATE_STDIN"));
    assert!(stderr(&stdin).contains("line 1 column"));

    let (origin, server) = serve(vec![(200, r#"{"accepted":true}"#.to_owned())]);
    root.write_profiles(&[("synthetic", &origin, "private-user-id")]);
    let stdin = run_cli_with_input(&args, Some(&root), r#"{"private":"SYNTHETIC_STDIN"}"#);
    assert!(stdin.status.success(), "{}", stderr(&stdin));
    assert!(stdout(&stdin).contains("accepted"));
    assert!(stdin.stderr.is_empty());
    let requests = server.join().map_err(|_| "test server stopped")?;
    assert!(requests[0].ends_with(r#"{"private":"SYNTHETIC_STDIN"}"#));

    let store = root.profiles_path();
    let directory = store.parent().ok_or("profile directory is missing")?;
    let parent = directory
        .parent()
        .ok_or("profile parent directory is missing")?;
    let status = ["auth", "status", "--json"];
    for path in [directory, parent] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
        let output = run_cli(&status, Some(&root));
        assert_path_feedback(&output, &path.display().to_string(), 1);
        assert!(!stderr(&output).contains("profiles.json"));
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }

    fs::set_permissions(&store, fs::Permissions::from_mode(0o644))?;
    let unsafe_store = run_cli(&status, Some(&root));
    assert_path_feedback(&unsafe_store, &store.display().to_string(), 1);
    fs::set_permissions(&store, fs::Permissions::from_mode(0o600))?;

    let lock = store.with_extension("lock");
    fs::write(&lock, b"PRIVATE_LOCK")?;
    fs::set_permissions(&lock, fs::Permissions::from_mode(0o644))?;
    let bad_lock = run_cli(&["auth", "switch", "synthetic"], Some(&root));
    assert_path_feedback(&bad_lock, &lock.display().to_string(), 1);
    assert!(!stderr(&bad_lock).contains("PRIVATE_LOCK"));

    fs::write(
        &store,
        format!(r#"{{"client_key":"{CLIENT_KEY}","PRIVATE_PROFILE":}}"#),
    )?;
    let malformed = run_cli(&status, Some(&root));
    assert_path_feedback(&malformed, &store.display().to_string(), 1);
    assert!(!stderr(&malformed).contains("PRIVATE_PROFILE"));
    Ok(())
}

#[test]
fn path_feedback_archive() -> Result<(), Box<dyn std::error::Error>> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    let root = TestRoot::new();
    let (_unused, origin) = unused_origin()?;
    root.write_profiles(&[("synthetic", &origin, "private-user-id")]);
    let missing = root.home.join("missing.zip");
    let unreadable = root.home.join("zip directory");
    fs::create_dir(&unreadable)?;
    let oversized = root.home.join("oversized.zip");
    let mut large = fs::File::create(&oversized)?;
    large.write_all(b"PRIVATE_OVERSIZED_ARCHIVE")?;
    large.set_len(10 * 1024 * 1024 + 1)?;
    let invalid = root.home.join("invalid archive\n\x1b.zip");
    fs::write(&invalid, b"PRIVATE_INVALID_ARCHIVE")?;
    let plaintext = root.home.join("plaintext.zip");
    fs::write(&plaintext, wallet_archive_fixture(None)?)?;
    for (path, name, code) in [
        (&missing, "missing.zip", 1),
        (&unreadable, "zip directory", 1),
        (&oversized, "oversized.zip", 2),
        (&invalid, r"invalid archive\n\u{1b}.zip", 2),
        (&plaintext, "plaintext.zip", 2),
    ] {
        let output = cli_command(&["import", "wallet-data", "--input"], Some(&root))
            .arg(path)
            .output()?;
        assert_path_feedback(&output, name, code);
        assert!(!stderr(&output).contains("PRIVATE_"));
    }

    let pass = "SYNTHETIC_ARCHIVE_PASSWORD";
    let bytes = wallet_archive_fixture(Some(pass))?;
    let (origin, server) = serve(vec![
        (200, serde_json::json!({"zip_base64":"PRIVATE_INVALID_DOWNLOAD!","summary":{"encrypted":true}}).to_string()),
        (200, serde_json::json!({"zip_base64":STANDARD.encode(&bytes),"summary":{"encrypted":true}}).to_string()),
    ]);
    fs::remove_file(root.profiles_path())?;
    root.write_profiles(&[("synthetic", &origin, "private-user-id")]);
    let cwd = &root.home;
    let native = OsStr::from_bytes(b"my files\n\x1b\xff portfolio.zip");
    let native_path = cwd.join(native);
    let (target, relative_feedback) = match fs::File::create(&native_path) {
        Ok(probe) => {
            drop(probe);
            fs::remove_file(&native_path)?;
            (native, r"my files\n\u{1b}� portfolio.zip")
        }
        Err(error) if error.raw_os_error() == Some(libc::EILSEQ) => {
            // Some filesystems (including APFS) refuse ill-formed UTF-8 names.
            let lossy_path = cwd.join(native.to_string_lossy().as_ref());
            fs::write(&lossy_path, &bytes)?;
            let invalid_native = cli_command(&["import", "wallet-data", "--input"], Some(&root))
                .current_dir(cwd)
                .arg(native)
                .output()?;
            assert_path_feedback(&invalid_native, r"my files\n\u{1b}� portfolio.zip", 1);
            fs::remove_file(lossy_path)?;
            (
                OsStr::new("my files\n\x1b portfolio.zip"),
                r"my files\n\u{1b} portfolio.zip",
            )
        }
        Err(error) => return Err(error.into()),
    };
    let args = ["export", "wallet-data", "--json", "--output"];

    let missing_parent = cli_command(&args, Some(&root))
        .current_dir(cwd)
        .arg("missing-folder/portfolio.zip")
        .output()?;
    assert_path_feedback(&missing_parent, "missing-folder/portfolio.zip", 1);
    std::os::unix::fs::symlink("loop.zip", cwd.join("loop.zip"))?;
    let link_loop = cli_command(&args, Some(&root))
        .current_dir(cwd)
        .arg("loop.zip")
        .output()?;
    assert_path_feedback(&link_loop, "loop.zip", 1);

    let count = fs::read_dir(cwd)?.count();
    let mut command = cli_command(&args, Some(&root));
    command.current_dir(cwd).arg("failed.zip");
    let failed = command_output_with_input(command, pass);
    assert_path_feedback(&failed, "failed.zip", 1);
    assert!(stderr(&failed).contains("The downloaded wallet archive"));
    assert!(!stderr(&failed).contains("PRIVATE_INVALID_DOWNLOAD"));
    assert!(!stderr(&failed).contains(pass));
    assert_eq!(fs::read_dir(cwd)?.count(), count);

    let mut command = cli_command(&args, Some(&root));
    command.current_dir(cwd).arg(target);
    let saved = command_output_with_input(command, pass);
    assert!(saved.status.success(), "{}", stderr(&saved));
    assert!(stderr(&saved).contains("portfolio.zip"));
    assert!(
        stderr(&saved).contains(relative_feedback),
        "{}",
        stderr(&saved)
    );
    assert_eq!(stderr(&saved).lines().count(), 1);
    assert!(!stderr(&saved).contains('\x1b'));
    assert!(!stdout(&saved).contains(pass));
    assert!(!stderr(&saved).contains(pass));
    let summary: serde_json::Value = serde_json::from_slice(&saved.stdout)?;
    assert_eq!(
        summary["file"].as_str(),
        Some(target.to_string_lossy().as_ref())
    );
    assert_eq!(summary["summary"]["encrypted"], true);
    let path = cwd.join(target);
    assert_eq!(fs::read(&path)?, bytes);
    assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
    assert_eq!(fs::read_dir(cwd)?.count(), count + 1);

    let collision = cli_command(&args, Some(&root))
        .current_dir(cwd)
        .arg(target)
        .output()?;
    assert_path_feedback(&collision, relative_feedback, 2);
    assert!(!stderr(&collision).contains("--overwrite"));
    assert_eq!(fs::read(&path)?, bytes);
    let requests = server.join().map_err(|_| "test server stopped")?;
    assert_eq!(requests.len(), 2);
    Ok(())
}

fn assert_path_feedback(output: &Output, path: &str, code: i32) {
    let message = stderr(output);
    assert_eq!(output.status.code(), Some(code), "{message}");
    assert!(output.stdout.is_empty());
    assert!(message.contains(path), "{message}");
    assert!(!message.contains('\x1b'), "{message:?}");
    assert_eq!(message.lines().count(), 1, "{message:?}");
    assert!(!message.contains(CLIENT_KEY));
}

fn wallet_archive_fixture(password: Option<&str>) -> zip::result::ZipResult<Vec<u8>> {
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let mut options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    if let Some(password) = password {
        options = options.with_aes_encryption(zip::AesMode::Aes256, password);
    }
    zip.start_file("wallet-data.json", options)?;
    zip.write_all(br#"{"private":"SYNTHETIC_ARCHIVE_CONTENTS"}"#)?;
    Ok(zip.finish()?.into_inner())
}

#[test]
fn archive_options_paths() -> io::Result<()> {
    let root = TestRoot::new();
    for (command, replacement_flag) in [("export", "--output"), ("import", "--input")] {
        let named = cli_command(
            &[command, "wallet-data", replacement_flag, "wallet.zip"],
            Some(&root),
        )
        .current_dir(&root.home)
        .output()?;
        assert_eq!(named.status.code(), Some(4), "{}", stderr(&named));

        let old_syntax = cli_command(&[command, "wallet-data", "wallet.zip"], Some(&root))
            .current_dir(&root.home)
            .output()?;
        assert_eq!(old_syntax.status.code(), Some(2));
        assert!(
            stderr(&old_syntax).contains(replacement_flag),
            "{}",
            stderr(&old_syntax)
        );
        assert!(old_syntax.stdout.is_empty());
    }

    let stdin_archive = run_cli(&["import", "wallet-data", "-i", "-"], Some(&root));
    assert_eq!(stdin_archive.status.code(), Some(2));
    assert!(stderr(&stdin_archive).contains("stdin is reserved for the archive password"));
    assert!(stdin_archive.stdout.is_empty());
    assert_eq!(fs::read_dir(&root.home)?.count(), 0);
    Ok(())
}

#[test]
fn archive_options_default_and_directory() -> Result<(), Box<dyn std::error::Error>> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    let pass = "synthetic archive password";
    let bytes = wallet_archive_fixture(Some(pass))?;
    let download =
        serde_json::json!({"zip_base64":STANDARD.encode(&bytes),"summary":{"encrypted":true}});
    let (origin, server) = serve(vec![(200, download.to_string()); 2]);
    let root = TestRoot::new();
    root.write_profiles(&[("synthetic", &origin, "private-user-id")]);

    let before = jiff::Zoned::now().date();
    fs::create_dir(root.home.join("backups"))?;
    for directory in [None, Some("backups")] {
        let mut command = cli_command(&["export", "wallet-data", "--json"], Some(&root));
        command.current_dir(&root.home);
        if let Some(directory) = directory {
            command.args(["--output", directory]);
        }
        let saved = command_output_with_input(command, &format!("{pass}\n"));
        assert!(saved.status.success(), "{}", stderr(&saved));
        let summary: serde_json::Value = serde_json::from_slice(&saved.stdout)?;
        let file = Path::new(summary["file"].as_str().ok_or("missing saved path")?);
        let directory = Path::new(directory.unwrap_or(""));
        assert_eq!(file.parent(), Some(directory));
        let after = jiff::Zoned::now().date();
        assert!(
            [before, after]
                .iter()
                .any(|date| file == directory.join(format!("bitgarth-walletdata-{date}.zip")))
        );
        assert!(stderr(&saved).contains(&file.display().to_string()));
        assert_eq!(fs::read(root.home.join(file))?, bytes);
    }

    let collision_dir = root.home.join("collisions");
    fs::create_dir(&collision_dir)?;
    // Include tomorrow so the preflight assertion holds across midnight.
    let today = jiff::Zoned::now().date();
    for date in [today, today.tomorrow()?] {
        fs::write(
            collision_dir.join(format!("bitgarth-walletdata-{date}.zip")),
            b"existing archive",
        )?;
    }
    let collision = cli_command(&["export", "wallet-data"], Some(&root))
        .current_dir(&collision_dir)
        .output()?;
    assert_path_feedback(&collision, "already exists", 2);
    for file in fs::read_dir(collision_dir)? {
        assert_eq!(fs::read(file?.path())?, b"existing archive");
    }
    let requests = server.join().map_err(|_| "test server stopped")?;
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|request| request.contains(pass)));
    Ok(())
}

#[test]
fn archive_options_interactive_password_is_hidden() -> io::Result<()> {
    use std::{
        mem::MaybeUninit,
        os::fd::{AsRawFd as _, FromRawFd as _},
        ptr,
        time::{Duration, Instant},
    };

    let root = TestRoot::new();
    let (listener, origin) = unused_origin()?;
    root.write_profiles(&[("synthetic", &origin, "private-user-id")]);
    let (mut master, mut terminal) = (-1, -1);
    // SAFETY: openpty receives two writable descriptors and optional null parameters.
    if unsafe {
        libc::openpty(
            &mut master,
            &mut terminal,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openpty returned two owned descriptors.
    let (mut master, terminal) = unsafe {
        (
            fs::File::from_raw_fd(master),
            fs::File::from_raw_fd(terminal),
        )
    };
    let echo_enabled = || {
        let mut settings = MaybeUninit::<libc::termios>::uninit();
        // SAFETY: tcgetattr initializes settings on success and the terminal stays open.
        if unsafe { libc::tcgetattr(terminal.as_raw_fd(), settings.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { settings.assume_init() }.c_lflag & libc::ECHO != 0)
    };
    assert!(echo_enabled()?);
    let (mut diagnostics, stderr_writer) = io::pipe()?;
    // SAFETY: this test owns the pipe and changes only the reader's blocking mode.
    if unsafe { libc::fcntl(diagnostics.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error());
    }
    let mut child = cli_command(&["export", "wallet-data", "-o", "wallet.zip"], Some(&root))
        .current_dir(&root.home)
        .stdin(terminal.try_clone()?)
        .stderr(stderr_writer)
        .spawn()?;
    let pass = "SYNTHETIC_TTY_PASSWORD";
    let prompts = [
        ("Archive password:", format!("{pass}\n")),
        ("Confirm archive password:", format!("{pass}-mismatch\n")),
    ];
    let mut sent = 0;
    let mut message = Vec::new();
    let mut chunk = [0; 512];
    let deadline = Instant::now() + Duration::from_secs(5);
    while child.try_wait()?.is_none() {
        match diagnostics.read(&mut chunk) {
            Ok(read) => message.extend_from_slice(&chunk[..read]),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error),
        }
        if let Some((prompt, answer)) = prompts.get(sent)
            && String::from_utf8_lossy(&message).contains(prompt)
            && !echo_enabled()?
        {
            master.write_all(answer.as_bytes())?;
            sent += 1;
        }
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            return Err(io::Error::other(
                "the interactive archive command did not finish",
            ));
        }
        thread::sleep(Duration::from_millis(5));
    }
    let output = child.wait_with_output()?;
    diagnostics.read_to_end(&mut message)?;
    let message = String::from_utf8_lossy(&message);
    assert_eq!(
        sent,
        prompts.len(),
        "both prompts must disable echo: {message}"
    );
    assert_eq!(output.status.code(), Some(2), "{message}");
    assert!(message.contains("Archive password:") && message.contains("Confirm archive password:"));
    assert!(message.contains("The archive passwords differ.") && !message.contains(pass));
    assert!(output.stdout.is_empty());
    assert!(echo_enabled()?);
    assert!(!root.home.join("wallet.zip").exists());
    assert!(matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock));
    Ok(())
}

#[test]
fn wallet_archives_use_private_new_files_and_keep_passwords_out_of_output()
-> Result<(), Box<dyn std::error::Error>> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let pass = "test archive password";
    let bytes = wallet_archive_fixture(Some(pass))?;
    let encoded = STANDARD.encode(&bytes);
    let (origin, server) = serve(vec![
        (
            200,
            serde_json::json!({"zip_base64":encoded,"summary":{"encrypted":true}}).to_string(),
        ),
        (200, r#"{"assertions_created":1}"#.to_owned()),
        (
            422,
            r#"{"error":{"code":"validation","message":"Export failed"}}"#.to_owned(),
        ),
    ]);
    let root = TestRoot::new();
    root.write_profiles(&[("personal", &origin, "remote-user")]);
    let path = root.home.join("wallet.zip");
    let file = path.to_str().ok_or("invalid path")?;
    let export = run_cli_with_input(&["export", "wallet-data", "-o", file], Some(&root), pass);
    assert!(export.status.success(), "{}", stderr(&export));
    assert!(stderr(&export).contains(file), "{}", stderr(&export));
    assert_eq!(fs::read(&path)?, bytes);
    assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o077, 0);
    let again = run_cli(&["export", "wallet-data", "-o", file], Some(&root));
    assert!(stderr(&again).contains("already exists"));
    let import = run_cli_with_input(
        &["import", "wallet-data", "-i", file, "--json"],
        Some(&root),
        pass,
    );
    assert!(import.status.success(), "{}", stderr(&import));
    assert!(stdout(&import).contains("assertions_created"));
    for output in [&export, &import] {
        assert!(!stdout(output).contains(pass));
        assert!(!stderr(output).contains(pass));
    }
    let failed = root.home.join("failed.zip");
    let error = run_cli_with_input(
        &[
            "export",
            "wallet-data",
            "--output",
            failed.to_str().ok_or("invalid path")?,
        ],
        Some(&root),
        pass,
    );
    assert!(!error.status.success());
    assert!(!failed.exists());
    let requests = server.join().map_err(|_| "test server stopped")?;
    assert!(requests[0].starts_with("POST /api/v1/exports/wallet-data "));
    assert!(requests[1].starts_with("POST /api/v1/imports/wallet-data "));
    assert!(requests[1].contains(&encoded));
    assert!(requests[1].contains(pass));
    Ok(())
}

#[test]
fn secrets_are_read_from_stdin_and_never_echoed() {
    let settings = r#"{"etherscan_api_key":false,"coingecko_api_key":true}"#;
    let (origin, server) = serve(vec![(200, settings.to_owned())]);
    let root = TestRoot::new();
    root.write_profiles(&[("personal", &origin, "remote-user")]);
    let output = run_cli_with_input(
        &["secret", "set", "coingecko-api-key"],
        Some(&root),
        "  CG-secret-value\n",
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(!stdout(&output).contains("CG-secret-value"));
    assert!(!stderr(&output).contains("CG-secret-value"));
    let requests = server.join().unwrap_or_default();
    assert!(requests[0].starts_with("PUT /api/v1/secrets/coingecko-api-key "));
    assert!(requests[0].ends_with(r#"{"value":"CG-secret-value"}"#));
}

#[test]
fn sync_wait_follows_the_accepted_run_and_reports_failure_to_scripts() {
    let (origin, server) = serve(vec![
        (
            200,
            r#"{"outcome":"queued","sync_run_id":"the-accepted-run"}"#.to_owned(),
        ),
        (
            200,
            r#"{"state":"completed","result":"failure"}"#.to_owned(),
        ),
        (
            200,
            r#"{"overall":{"last_result":"success"},"accounts":[]}"#.to_owned(),
        ),
    ]);
    let root = TestRoot::new();
    root.write_profiles(&[("mine", &origin, "user")]);
    let output = run_cli(&["sync", "run", "--wait", "--json"], Some(&root));
    assert_eq!(output.status.code(), Some(1));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
    assert_eq!(json["sync_run_id"], "the-accepted-run");
    assert_eq!(json["result"], "failure");
    let requests = server.join().unwrap_or_default();
    assert!(requests[0].starts_with("POST /api/v1/sync "));
    assert!(requests[1].starts_with("GET /api/v1/sync/the-accepted-run "));
}

#[test]
fn auth_status_json_uses_effective_permission() {
    let me = serde_json::json!({
        "username": "sample-user", "client": {"name": "personal", "permission": "read", "expires_at": null}, "server_version": "1"
    });
    let (origin, server) = serve(vec![(200, me.to_string())]);
    let root = TestRoot::new();
    root.write_profiles(&[("personal", &origin, "remote-user")]);
    let output = run_cli(&["--json", "auth", "status"], Some(&root));
    assert!(output.status.success(), "{}", stderr(&output));
    let rows: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
    assert_eq!(rows[0]["permission"], "read");
    assert_eq!(server.join().unwrap_or_default().len(), 1);
}

#[test]
fn duplicate_remote_login_revokes_new_key_and_preserves_saved_login() {
    let start = serde_json::json!({
        "pairing_id": CLIENT_KEY, "code": "1111-1111",
        "approval_url": "{origin}pair?code=1111-1111",
        "expires_at": (jiff::Timestamp::now() + jiff::SignedDuration::from_mins(5)).to_string(),
    });
    let claim = serde_json::json!({"status":"active", "remote_user_id":"remote-user", "permissions":["full"]});
    let (origin, server) = serve(vec![
        (200, start.to_string()),
        (200, claim.to_string()),
        (200, r#"{"status":"revoked"}"#.into()),
    ]);
    let root = TestRoot::new();
    root.write_profiles(&[("personal", &origin, "remote-user")]);
    let before = fs::read(root.profiles_path()).unwrap_or_default();
    let output = run_cli(
        &[
            "auth",
            "login",
            &origin,
            "--profile",
            "second",
            "--allow-insecure-http",
        ],
        Some(&root),
    );
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("new key was revoked"),
        "{}",
        stderr(&output)
    );
    assert_eq!(before, fs::read(root.profiles_path()).unwrap_or_default());
    let requests = server.join().unwrap_or_default();
    assert!(requests[2].starts_with("DELETE /api/v1/clients/self "));
    assert!(!requests[2].contains(CLIENT_KEY));
}

#[test]
fn switch_sets_the_default_and_rename_keeps_it() {
    let root = TestRoot::new();
    root.write_profiles(&[
        ("personal", "https://my.bitgarth.app/", "user-a"),
        ("work", "https://work.example/", "user-b"),
    ]);
    assert!(
        run_cli(&["auth", "switch", "work"], Some(&root))
            .status
            .success()
    );
    assert!(
        run_cli(&["auth", "rename", "work", "office"], Some(&root))
            .status
            .success()
    );
    let store: serde_json::Value =
        serde_json::from_slice(&fs::read(root.profiles_path()).unwrap_or_default())
            .unwrap_or_default();
    assert_eq!(store["default"], "office");
    assert!(
        !String::from_utf8_lossy(&fs::read(root.profiles_path()).unwrap_or_default())
            .contains("\"work\"")
    );

    let unknown = run_cli(&["auth", "switch", "missing"], Some(&root));
    assert_eq!(unknown.status.code(), Some(2));
    let duplicate = run_cli(&["auth", "rename", "office", "personal"], Some(&root));
    assert_eq!(duplicate.status.code(), Some(2));
    assert!(stderr(&duplicate).contains("already exists"));
}

#[test]
fn api_query_preflight() -> io::Result<()> {
    let (listener, origin) = unused_origin()?;
    let root = TestRoot::new();
    root.write_profiles(&[("synthetic", &origin, "fixture-user")]);
    let invalid_patch = run_cli(
        &["api", "wallets", "-X", "PATCH", "-q", ".wallets[x]"],
        Some(&root),
    );
    assert!(matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock));
    assert_eq!(invalid_patch.status.code(), Some(2));
    assert!(invalid_patch.stdout.is_empty());
    assert!(stderr(&invalid_patch).contains("unsupported --query"));
    for field in ["-f", "--field", "-F", "--raw-field"] {
        let conflict = run_cli(
            &[
                "api",
                "wallets",
                "-X",
                "PATCH",
                "-i",
                "-",
                field,
                "name=value",
            ],
            Some(&root),
        );
        assert_eq!(conflict.status.code(), Some(2));
        assert!(conflict.stdout.is_empty());
        assert!(stderr(&conflict).contains("cannot be used with"));
    }
    assert!(matches!(listener.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
    Ok(())
}

#[test]
fn api_query_with_input() -> io::Result<()> {
    let response = r#"[{"price_time_utc":"first"},{"price_time_utc":"second"}]"#;
    let (origin, server) = serve(vec![(200, response.into()), (200, response.into())]);
    let root = TestRoot::new();
    root.write_profiles(&[("synthetic", &origin, "fixture-user")]);
    let path = root.home.join("request.json");
    fs::write(&path, r#"{"source":"file"}"#)?;
    let path = path.to_string_lossy();
    let stdin = run_cli_with_input(
        &[
            "api",
            "wallets",
            "-X",
            "PATCH",
            "-i",
            "-",
            "-q",
            ".[].price_time_utc",
        ],
        Some(&root),
        r#"{"source":"stdin"}"#,
    );
    let file = run_cli(
        &[
            "api",
            "wallets",
            "-X",
            "PATCH",
            "-i",
            &path,
            "-q",
            ".[].price_time_utc",
        ],
        Some(&root),
    );
    for output in [stdin, file] {
        assert!(output.status.success(), "{}", stderr(&output));
        assert_eq!(stdout(&output), "first\nsecond\n");
    }
    let requests = server.join().unwrap_or_default();
    assert_eq!(requests.len(), 2);
    for (request, source) in requests.iter().zip(["stdin", "file"]) {
        assert!(request.starts_with("PATCH /api/v1/wallets "));
        assert!(request.ends_with(&format!(r#"{{"source":"{source}"}}"#)));
    }
    Ok(())
}

#[test]
fn api_input_native_path_is_used_and_identified() -> io::Result<()> {
    let root = TestRoot::new();
    let name = OsStr::from_bytes(b"request\n\xff.json");
    let native_path = root.home.join(name);
    let lossy_path = root.home.join(name.to_string_lossy().as_ref());
    fs::write(lossy_path, r#"{"fixture":"lossy spelling"}"#)?;
    let expected_error = match fs::write(&native_path, b"{\nPRIVATE_BODY}") {
        Ok(()) => "line 2 column 1",
        // APFS rejects invalid UTF-8 filenames, but the CLI must still identify the path.
        Err(error) if error.raw_os_error() == Some(libc::EILSEQ) => {
            "Could not read the request body"
        }
        Err(error) => return Err(error),
    };
    let output = cli_command(&["api", "wallets", "-i"], Some(&root))
        .current_dir(&root.home)
        .arg(name)
        .output()?;
    assert_path_feedback(&output, r"request\n�.json", 2);
    let message = stderr(&output);
    assert!(message.contains(expected_error), "{message}");
    assert!(!message.contains("PRIVATE_BODY"), "{message}");
    Ok(())
}

#[test]
fn api_invalid_fields_do_not_disclose_body_values() {
    let root = TestRoot::new();
    for (flag, invalid) in [
        ("-f", "PRIVATE_STRING_FIELD"),
        ("-F", "=PRIVATE_TYPED_FIELD"),
    ] {
        let output = run_cli(
            &["api", "wallets", "-X", "POST", flag, invalid],
            Some(&root),
        );
        let message = stderr(&output);
        assert_eq!(output.status.code(), Some(2), "{message}");
        assert!(output.stdout.is_empty());
        assert!(message.contains("key=value"), "{message}");
        assert!(!message.contains("PRIVATE_"), "{message}");
    }
}

#[test]
fn api_output_bytes() -> io::Result<()> {
    let response =
        r#"[{"label":"first\u001b[0m","count":1},{"label":"second","count":{"nested":true}}]"#;
    let (origin, server) = serve(vec![(200, response.into()); 8]);
    let root = TestRoot::new();
    root.write_profiles(&[("synthetic", &origin, "fixture-user")]);
    fs::create_dir(root.home.join("responses"))?;
    std::os::unix::fs::symlink("responses", root.home.join("linked"))?;
    for (selector, output, file, json) in [
        (None, "./linked", "./linked/response.json", false),
        (Some(".[].label"), ".", "./response.txt", false),
        (Some(".[].count"), "./wallets.json", "./wallets.json", true),
        (Some(".missing"), "./empty", "./empty", false),
    ] {
        let mut args = vec!["api", "wallets"];
        if let Some(selector) = selector {
            args.extend(["-q", selector]);
        }
        let redirected = run_cli(&args, Some(&root));
        assert!(redirected.status.success(), "{}", stderr(&redirected));
        if json {
            args.extend(["--output", output, "--json"]);
        } else {
            args.extend(["-o", output]);
        }
        let mut command = cli_command(&args, Some(&root));
        command.current_dir(&root.home);
        let saved = command_output_with_input(command, "");
        assert!(saved.status.success(), "{}", stderr(&saved));
        assert!(stderr(&saved).contains(&format!("Saved {file}")));
        if json {
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&saved.stdout)?,
                serde_json::json!({"file": file})
            );
        } else {
            assert!(saved.stdout.is_empty());
        }
        let file = root.home.join(file);
        assert_eq!(fs::read(&file)?, redirected.stdout);
        assert_eq!(fs::metadata(&file)?.permissions().mode() & 0o077, 0);
        match selector {
            None => {
                let expected = serde_json::from_str::<serde_json::Value>(response)?;
                assert_eq!(
                    stdout(&redirected),
                    format!("{}\n", serde_json::to_string_pretty(&expected)?)
                );
            }
            Some(".[].label") => assert_eq!(redirected.stdout, b"first\x1b[0m\nsecond\n"),
            Some(".[].count") => assert_eq!(redirected.stdout, b"1\n{\"nested\":true}\n"),
            _ => assert!(redirected.stdout.is_empty()),
        }
    }
    assert_eq!(server.join().unwrap_or_default().len(), 8);
    Ok(())
}

#[test]
fn api_output_preflight() -> io::Result<()> {
    let (listener, origin) = unused_origin()?;
    let root = TestRoot::new();
    root.write_profiles(&[("synthetic", &origin, "fixture-user")]);
    let invalid = root.home.join("invalid.json");
    let invalid_query = run_cli(
        &[
            "api",
            "wallets",
            "-X",
            "PATCH",
            "-q",
            ".wallets[x]",
            "-o",
            &invalid.to_string_lossy(),
        ],
        Some(&root),
    );
    assert_eq!(invalid_query.status.code(), Some(2));
    assert!(invalid_query.stdout.is_empty());
    assert!(stderr(&invalid_query).contains("unsupported --query"));
    assert!(!invalid.exists());
    assert!(matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock));

    let exists = root.home.join("existing.json");
    fs::write(&exists, b"keep this file")?;
    let collision = run_cli(
        &[
            "api",
            "wallets",
            "-X",
            "PATCH",
            "-o",
            &exists.to_string_lossy(),
        ],
        Some(&root),
    );
    assert_eq!(collision.status.code(), Some(2));
    assert!(collision.stdout.is_empty());
    assert!(stderr(&collision).contains("already exists"));
    assert!(stderr(&collision).contains(exists.to_string_lossy().as_ref()));
    assert!(stderr(&collision).contains("Choose a new file."));
    assert!(!stderr(&collision).contains("--overwrite"));
    assert_eq!(fs::read(exists)?, b"keep this file");
    assert!(matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock));
    Ok(())
}

#[test]
fn api_output_remote_failure() -> io::Result<()> {
    let (origin, server) = serve(vec![(422, r#"{"message":"Rejected"}"#.into())]);
    let root = TestRoot::new();
    root.write_profiles(&[("synthetic", &origin, "fixture-user")]);
    let output_dir = root.home.join("responses");
    fs::create_dir(&output_dir)?;
    let mut command = cli_command(
        &[
            "api",
            "wallets",
            "-X",
            "PATCH",
            "-o",
            "./response.json",
            "--json",
        ],
        Some(&root),
    );
    command.current_dir(&output_dir);
    let output = command_output_with_input(command, "");
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(output.stdout.is_empty());
    assert!(!stderr(&output).contains("Saved"));
    assert_eq!(fs::read_dir(&output_dir)?.count(), 0);
    let requests = server.join().unwrap_or_default();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].starts_with("PATCH /api/v1/wallets "));
    Ok(())
}

#[test]
fn api_output_late_failure() -> io::Result<()> {
    use std::os::unix::fs::symlink;

    for kind in ["file", "directory", "link"] {
        let root = TestRoot::new();
        let dir = root.home.join("responses");
        fs::create_dir(&dir)?;
        symlink("responses", root.home.join("linked"))?;
        let late_file = dir.join("response.json");
        let competing_file = late_file.clone();
        let (origin, server) = serve_before_reply(
            vec![(200, r#"{"label":"private response"}"#.into())],
            move || {
                let result = match kind {
                    "file" => fs::write(&competing_file, b"another process"),
                    "directory" => fs::create_dir(&competing_file),
                    _ => symlink("target.json", &competing_file),
                };
                assert!(result.is_ok(), "{result:?}");
            },
        );
        root.write_profiles(&[("synthetic", &origin, "fixture-user")]);
        let caller_path = "./linked/response.json";
        let mut command = cli_command(
            &["api", "wallets", "-X", "PATCH", "-o", caller_path, "--json"],
            Some(&root),
        );
        command.current_dir(&root.home);
        let late = command_output_with_input(command, "");
        let message = stderr(&late);
        assert!(
            !late.status.success() && message.contains("succeeded"),
            "{message}"
        );
        assert_eq!(late.status.code(), Some(1));
        assert!(late.stdout.is_empty());
        let reason = match kind {
            "file" => "already exists",
            _ => "has an unsupported file type",
        };
        assert_eq!(
            message.trim_end(),
            format!(
                "✗ The API request succeeded. Saving its response failed. The destination {reason}: {caller_path}."
            ),
            "{kind}"
        );
        match kind {
            "file" => assert_eq!(fs::read(&late_file)?, b"another process"),
            "directory" => assert!(late_file.is_dir()),
            _ => assert_eq!(fs::read_link(&late_file)?, Path::new("target.json")),
        }
        assert_eq!(fs::read_dir(dir)?.count(), 1);
        let requests = server.join().unwrap_or_default();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].starts_with("PATCH /api/v1/wallets "));
    }
    Ok(())
}

fn run_cli(args: &[&str], root: Option<&TestRoot>) -> Output {
    run_cli_with_input(args, root, "")
}

fn run_cli_with_input(args: &[&str], root: Option<&TestRoot>, input: &str) -> Output {
    command_output_with_input(cli_command(args, root), input)
}

fn command_output_with_input(mut command: Command, input: &str) -> Output {
    let Ok(mut child) = command.spawn() else {
        std::process::abort();
    };
    if let Some(mut stdin) = child.stdin.take() {
        assert!(stdin.write_all(input.as_bytes()).is_ok());
    }
    match child.wait_with_output() {
        Ok(output) => output,
        Err(_) => std::process::abort(),
    }
}

fn cli_command(args: &[&str], root: Option<&TestRoot>) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_bitgarth"));
    command
        .args(args)
        .env_remove("BITGARTH_PROFILE")
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(root) = root {
        command.env("HOME", &root.home);
        command.env("XDG_CONFIG_HOME", &root.config);
    }
    command
}

fn unused_origin() -> io::Result<(TcpListener, String)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let origin = format!("http://{}/", listener.local_addr()?);
    Ok((listener, origin))
}

/// Serve canned HTTP responses in order and hand back the raw requests.
fn serve(responses: Vec<(u16, String)>) -> (String, thread::JoinHandle<Vec<String>>) {
    serve_before_reply(responses, || {})
}

fn serve_before_reply(
    responses: Vec<(u16, String)>,
    mut before_reply: impl FnMut() + Send + 'static,
) -> (String, thread::JoinHandle<Vec<String>>) {
    let Ok(listener) = TcpListener::bind("127.0.0.1:0") else {
        std::process::abort();
    };
    let Ok(address) = listener.local_addr() else {
        std::process::abort();
    };
    let handle = thread::spawn(move || {
        let mut requests = Vec::new();
        for (status, body) in responses {
            let body = body.replace("{origin}", &format!("http://{address}/"));
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buffer = vec![0_u8; 65536];
            let mut request = Vec::new();
            while let Ok(read) = stream.read(&mut buffer) {
                request.extend_from_slice(&buffer[..read]);
                let text = String::from_utf8_lossy(&request);
                if let Some(end) = text.find("\r\n\r\n") {
                    let length = text
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|value| value.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if request.len() >= end + 4 + length {
                        break;
                    }
                }
                if read == 0 {
                    break;
                }
            }
            requests.push(String::from_utf8_lossy(&request).into_owned());
            before_reply();
            let response = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            assert!(stream.write_all(response.as_bytes()).is_ok());
        }
        requests
    });
    (format!("http://{address}/"), handle)
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

struct TestRoot {
    root: PathBuf,
    home: PathBuf,
    config: PathBuf,
}

impl TestRoot {
    fn new() -> Self {
        let sequence = NEXT_TEST_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "bitgarth-cli-process-test-{}-{sequence}",
            std::process::id()
        ));
        let home = root.join("home");
        let config = root.join("config");
        assert!(create_secure_directory(&root).is_ok());
        assert!(create_secure_directory(&home).is_ok());
        assert!(create_secure_directory(&config).is_ok());
        Self { root, home, config }
    }

    fn write_profiles(&self, profiles: &[(&str, &str, &str)]) {
        self.write_store(profiles, "full", None);
    }

    fn write_store(
        &self,
        profiles: &[(&str, &str, &str)],
        permission: &str,
        default: Option<&str>,
    ) {
        let profiles: Vec<_> = profiles
            .iter()
            .map(|&(name, origin, user)| (name, origin, user, CLIENT_KEY))
            .collect();
        self.write_keyed_store(&profiles, permission, default);
    }

    fn write_keyed_store(
        &self,
        profiles: &[(&str, &str, &str, &str)],
        permission: &str,
        default: Option<&str>,
    ) {
        let path = self.profiles_path();
        let Some(directory) = path.parent() else {
            std::process::abort();
        };
        assert!(create_secure_tree(directory).is_ok());
        let entries = profiles
            .iter()
            .map(|(name, origin, remote_user_id, key)| {
                serde_json::json!({
                    "name": name,
                    "canonical_origin": origin,
                    "remote_user_id": remote_user_id,
                    "client_key": key,
                    "granted_permissions": [permission],
                    "allow_insecure_http": origin.starts_with("http://")
                })
            })
            .collect::<Vec<_>>();
        let mut store = serde_json::json!({
            "version": 1,
            "profiles": entries
        });
        if let Some(default) = default {
            store["default"] = serde_json::json!(default);
        }
        let bytes = serde_json::to_vec(&store);
        assert!(bytes.is_ok());
        let Ok(bytes) = bytes else { return };
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path);
        assert!(file.is_ok());
        if let Ok(mut file) = file {
            assert!(file.write_all(&bytes).is_ok());
        }
    }

    fn profiles_path(&self) -> PathBuf {
        let directory = if cfg!(target_os = "macos") {
            self.home
                .join("Library")
                .join("Application Support")
                .join("BitGarth")
                .join("cli")
        } else {
            self.config.join("BitGarth").join("cli")
        };
        directory.join("profiles.json")
    }
}

impl Drop for TestRoot {
    fn drop(&mut self) {
        if self.root.starts_with(std::env::temp_dir())
            && self.root.file_name().is_some_and(|name| {
                name.to_string_lossy()
                    .starts_with("bitgarth-cli-process-test-")
            })
        {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

fn create_secure_tree(path: &Path) -> std::io::Result<()> {
    fs::create_dir_all(path)?;
    let mut current = Some(path);
    while let Some(directory) = current {
        if directory.ends_with("BitGarth") || directory.ends_with("cli") {
            fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
        }
        current = directory.parent();
        if current.is_some_and(|parent| parent == std::env::temp_dir()) {
            break;
        }
    }
    Ok(())
}

fn create_secure_directory(path: &Path) -> std::io::Result<()> {
    fs::DirBuilder::new().mode(0o700).create(path)
}
