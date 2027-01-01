use std::fs::File;
use std::io::{Cursor, Read, Write};
use std::path::Path;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::files::{self, Policy};
use crate::context::{CliError, Context};
use crate::ui;

const MAX_ARCHIVE_BYTES: usize = 10 * 1024 * 1024;

fn password(confirm: bool) -> Result<Zeroizing<String>, CliError> {
    let value = if ui::stdin_is_interactive() {
        let first =
            Zeroizing::new(ui::prompt_secret("Archive password: ")?.ok_or(CliError::Cancelled)?);
        if confirm {
            let second = Zeroizing::new(
                ui::prompt_secret("Confirm archive password: ")?.ok_or(CliError::Cancelled)?,
            );
            if first != second {
                return Err(CliError::Usage("The archive passwords differ.".to_owned()));
            }
        }
        first
    } else {
        let mut line = Zeroizing::new(String::new());
        std::io::stdin()
            .take(65537)
            .read_to_string(&mut line)
            .map_err(|error| {
                CliError::Failed(format!(
                    "Could not read the archive password from stdin: {}",
                    files::io_reason(&error)
                ))
            })?;
        if line.len() > 65536 {
            return Err(CliError::Usage(
                "Archive password on stdin is too long.".to_owned(),
            ));
        }
        if line.ends_with('\n') {
            line.pop();
            if line.ends_with('\r') {
                line.pop();
            }
        }
        line
    };
    if value.is_empty() || value.contains(['\n', '\r']) {
        return Err(CliError::Usage(
            "Supply one non-empty archive password on stdin or at the prompt.".to_owned(),
        ));
    }
    Ok(value)
}

#[derive(Deserialize)]
struct Download {
    zip_base64: String,
    summary: Value,
}

fn is_encrypted_wallet_archive(bytes: &[u8]) -> bool {
    let Ok(mut zip) = zip::ZipArchive::new(Cursor::new(bytes)) else {
        return false;
    };
    zip.len() == 1
        && zip.by_index_raw(0).is_ok_and(|file| {
            file.encrypted()
                && file.is_file()
                && file.name().is_ok_and(|name| name == "wallet-data.json")
        })
}

fn archive_name(date: jiff::civil::Date) -> String {
    format!("bitgarth-walletdata-{date}.zip")
}

pub(super) fn export(context: &Context, output: Option<&Path>) -> Result<(), CliError> {
    let session = context.session()?;
    let destination = files::destination(
        output,
        || Ok(archive_name(jiff::Zoned::now().date())),
        Policy::New,
    )?;
    let password = password(true)?;
    let raw = session.send(
        Method::POST,
        &["exports", "wallet-data"],
        &json!({"password":password.as_str()}),
    )?;
    let invalid_archive = || {
        CliError::Failed(format!(
            "The downloaded wallet archive for {} is invalid or unencrypted.",
            destination.file.display()
        ))
    };
    let download: Download = serde_json::from_value(raw).map_err(|_| invalid_archive())?;
    let bytes = STANDARD
        .decode(download.zip_base64)
        .map_err(|_| invalid_archive())?;
    if download.summary["encrypted"] != true
        || bytes.len() > MAX_ARCHIVE_BYTES
        || !is_encrypted_wallet_archive(&bytes)
    {
        return Err(invalid_archive());
    }
    destination.save(|staged| staged.write_all(&bytes))?;
    ui::success(&format!(
        "Saved {} · Encrypted wallet-data archive",
        destination.file.display()
    ));
    if context.json() {
        return context.print_json(&json!({
            "file": destination.file.to_string_lossy(), "summary": download.summary
        }));
    }
    Ok(())
}

pub(super) fn import(context: &Context, file: &Path) -> Result<(), CliError> {
    if file == Path::new("-") {
        return Err(CliError::Usage(
            "Choose an archive file with --input because stdin is reserved for the archive password."
                .to_owned(),
        ));
    }
    let session = context.session()?;
    let mut bytes = Vec::new();
    File::open(file)
        .map_err(|error| files::file_error("open the wallet archive", file, error))?
        .take((MAX_ARCHIVE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| files::file_error("read the wallet archive", file, error))?;
    if bytes.len() > MAX_ARCHIVE_BYTES {
        return Err(CliError::Usage(format!(
            "The wallet archive {} exceeds 10 MiB.",
            file.display()
        )));
    }
    if !is_encrypted_wallet_archive(&bytes) {
        return Err(CliError::Usage(format!(
            "Choose an encrypted wallet-data ZIP. The wallet archive {} is invalid or unencrypted.",
            file.display()
        )));
    }
    let password = password(false)?;
    let result = session.send(
        Method::POST,
        &["imports", "wallet-data"],
        &json!({"password":password.as_str(), "payload_base64":STANDARD.encode(bytes)}),
    )?;
    if context.json() {
        return context.print_json(&result);
    }
    ui::success("Imported wallet records.");
    for warning in result["validation_warnings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        ui::warn(warning);
    }
    if result["sync_triggered"] == true {
        ui::hint("Blockchain sync was queued for the imported accounts.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::archive_name;

    #[test]
    fn archive_options_name_has_date_without_username() {
        assert_eq!(
            archive_name(jiff::civil::date(2027, 1, 1)),
            "bitgarth-walletdata-2027-01-01.zip"
        );
    }
}
