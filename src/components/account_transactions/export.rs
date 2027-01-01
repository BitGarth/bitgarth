use super::super::date_range_filter::DateRangeSelection;
use super::super::form_helpers::{begin_submit, finish_submit};
use crate::backend::{
    HistoryCoverage, TRANSACTION_CSV_HEADER, TransactionExportRequest, TransactionSummary,
};
use crate::balance_reliability::BitcoinHistoryCoverageView;
use crate::hooks::handle_session_expired;
use crate::models::UserTimezone;
use crate::wallets::WalletAccountId;
use crate::{AuthState, BannerState};
use dioxus::document::eval;
use dioxus::prelude::*;

const FAILED: &str = "Could not download the CSV. Please try again.";
const UNAUTHORIZED: &str = "__unauthorized__";

async fn download_statement(
    request: TransactionExportRequest,
) -> Result<TransactionSummary, String> {
    // Keep the CSV on the browser side. Only authorize the click after decoding
    // the typed summary, while the originating dialog is still mounted.
    let mut bridge = eval(
        r#"
        const dialog = document.getElementById("transaction-export");
        const path = location.pathname;
        const active = () => dialog?.isConnected && dialog.open && path === location.pathname;
        try {
            const [request, header] = await dioxus.recv();
            const response = await fetch("/_app/user/exports/transactions", {
                method: "POST",
                credentials: "same-origin",
                headers: { "Content-Type": "application/json", "Accept": "application/json" },
                body: JSON.stringify(request),
            });
            if (!response.ok) {
                const error = await response.json().catch(() => null);
                dioxus.send({ status: response.status, message: error?.message });
                return false;
            }
            const { file_name, csv, summary } = await response.json();
            function validCsv() {
                if (typeof csv !== "string" || !csv.startsWith(header) || !csv.endsWith("\r\n"))
                    return false;
                const width = header.split(",").length;
                let rows = 0, fields = 1, quoted = false;
                for (let i = header.length; i < csv.length; ++i) {
                    if (csv[i] === '"') {
                        if (quoted && csv[i+1] === '"') ++i;
                        else if (quoted && (csv[i+1] === ',' || csv[i+1] === '\r')) quoted = false;
                        else if (!quoted && (csv[i-1] === ',' || csv[i-1] === '\n')) quoted = true;
                        else return false;
                    } else if (!quoted) {
                        if (csv[i] === ',') ++fields;
                        if (csv[i] === '\n') return false;
                        if (csv[i] === '\r') {
                            if (fields !== width || csv[++i] !== '\n') return false;
                            ++rows;
                            fields = 1;
                        }
                    }
                }
                return !quoted && rows === summary.rows;
            }
            if (!active() || typeof file_name !== "string" || !/^[a-zA-Z0-9_-]+\.csv$/.test(file_name) ||
                !summary || !validCsv()) {
                dioxus.send(null);
                return false;
            }
            dioxus.send({ summary });
            if (!await dioxus.recv() || !active())
                return false;
            const url = URL.createObjectURL(new Blob([csv], { type: "text/csv;charset=utf-8" }));
            try {
                const link = document.createElement("a");
                link.href = url;
                link.download = file_name;
                link.click();
                return true;
            } finally {
                URL.revokeObjectURL(url);
            }
        } catch {
            dioxus.send(null);
            return false;
        }
    "#,
    );
    #[derive(serde::Deserialize)]
    struct Reply {
        status: Option<u16>,
        message: Option<String>,
        summary: Option<TransactionSummary>,
    }
    bridge
        .send((&request, TRANSACTION_CSV_HEADER))
        .map_err(|_| FAILED)?;
    let reply = bridge.recv::<Reply>().await;
    if let Ok(Reply {
        status: Some(status),
        message,
        ..
    }) = reply
    {
        return Err(if status == 401 {
            UNAUTHORIZED.into()
        } else {
            message.unwrap_or_else(|| FAILED.into())
        });
    }
    let summary = reply.ok().and_then(|reply| reply.summary).filter(|s| {
        s.account_id == request.account_id
            && s.from == request.from
            && s.to == request.to
            && s.plaintext
            && s.include_pending == request.include_pending
            && (request.include_pending || s.pending_rows == 0)
            && s.balance_reliability
                .final_count
                .checked_add(s.balance_reliability.unknown)
                .and_then(|n| n.checked_add(s.pending_rows))
                == Some(s.rows)
    });
    bridge.send(summary.is_some()).map_err(|_| FAILED)?;
    let summary = summary.ok_or(FAILED)?;
    if bridge.join::<bool>().await.unwrap_or(false) {
        Ok(summary)
    } else {
        Err(FAILED.into())
    }
}

fn period(from: Option<&str>, to: Option<&str>) -> String {
    match (from, to) {
        (Some(from), Some(to)) => format!("{from} – {to}"),
        _ => "All history".into(),
    }
}

#[component]
pub(super) fn TransactionExportDialog(
    account_id: WalletAccountId,
    account: String,
    wallet: String,
    selection: DateRangeSelection,
    timezone: UserTimezone,
    coverage: Option<BitcoinHistoryCoverageView>,
    paused: bool,
    disabled: bool,
) -> Element {
    let mut opened = use_signal(|| false);
    let mut result = use_signal(|| None::<TransactionSummary>);
    let warning = match coverage {
        Some(BitcoinHistoryCoverageView::Limited) => Some("Your plan’s history limit was reached."),
        Some(BitcoinHistoryCoverageView::Syncing) => Some("History is still syncing."),
        Some(BitcoinHistoryCoverageView::Unscanned) => {
            Some("This account has not been fully scanned.")
        }
        _ if paused => Some("Transaction syncing is paused."),
        _ => None,
    };
    rsx! {
        button {
            class: "btn btn-outline",
            r#type: "button",
            disabled,
            "aria-haspopup": "dialog",
            onclick: move |_| opened.set(true),
            "Export CSV"
        }
        if opened() {
            ExportForm {
                account_id, account, wallet, selection, timezone, warning, disabled,
                on_close: move |outcome| {
                    let _ = eval("document.getElementById('transaction-export')?.close();");
                    opened.set(false);
                    if let Some(summary) = outcome {
                        result.set(Some(summary));
                    }
                },
            }
        }
        if let Some(summary) = result() {
            {
                let noun = if summary.rows == 1 { "transaction" } else { "transactions" };
                let dates = period(summary.from.as_deref(), summary.to.as_deref());
                rsx! {
                    div {
                        class: if summary.warnings.is_empty() { "alert alert-info" } else { "alert alert-warning" },
                        role: "status",
                        max_width: "32rem",
                        p { strong { "Download started" } " · {summary.rows} {noun} · {summary.pending_rows} pending" }
                        p { "{dates} · {summary.timezone}" }
                        if summary.history_coverage == HistoryCoverage::Complete {
                            p { "History complete at last sync." }
                        }
                        p { "Confirmed balances: {summary.balance_reliability.final_count} available, {summary.balance_reliability.unknown} unknown." }
                        for warning in &summary.warnings {
                            p { "{warning}" }
                        }
                        button {
                            class: "btn btn-outline",
                            r#type: "button",
                            margin_top: "var(--app-space-2)",
                            onclick: move |_| result.set(None),
                            "Dismiss"
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn ExportForm(
    account_id: WalletAccountId,
    account: String,
    wallet: String,
    selection: DateRangeSelection,
    timezone: UserTimezone,
    warning: Option<&'static str>,
    disabled: bool,
    on_close: EventHandler<Option<TransactionSummary>>,
) -> Element {
    let auth = use_context::<AuthState>();
    let banner = use_context::<BannerState>();
    let mut pending = use_signal(|| false);
    let mut error = use_signal(|| None::<String>);
    let submitting = use_signal(|| false);
    let dates = period(
        selection.start_query_value().as_deref(),
        selection.end_query_value().as_deref(),
    );
    rsx! {
        dialog {
            id: "transaction-export",
            class: "modal manual-assertion-dialog",
            "aria-labelledby": "transaction-export-title",
            "aria-describedby": "transaction-export-privacy",
            onmounted: move |_| {
                let _ = eval("document.getElementById('transaction-export')?.showModal();");
            },
            oncancel: move |_| on_close.call(None),
            div { class: "modal-header",
                h2 { id: "transaction-export-title", tabindex: "-1", autofocus: true, "Export Bitcoin transactions" }
            }
            div { class: "modal-body", overflow_wrap: "anywhere",
                p { strong { "{account}" } " · {wallet}" }
                p { "{dates} · {timezone}" }
                if let Some(message) = warning {
                    p { class: "alert alert-warning", "{message} Some transactions may be missing." }
                }
                label { class: "checkbox", margin_top: "var(--app-space-4)",
                    input {
                        r#type: "checkbox",
                        disabled: submitting(),
                        checked: pending(),
                        onchange: move |event| pending.set(event.checked()),
                    }
                    "Include pending transactions"
                }
                p { class: "alert alert-info", id: "transaction-export-privacy",
                    "This CSV is unencrypted and contains private financial data. The filename may reveal the account label."
                }
                if let Some(message) = error() {
                    p { class: "alert alert-error", role: "alert", "{message}" }
                }
                p { role: "status", if submitting() { "Preparing download…" } }
                div { class: "modal-actions", flex_wrap: "wrap",
                    button {
                        class: "btn btn-outline",
                        r#type: "button",
                        onclick: move |_| on_close.call(None),
                        "Cancel"
                    }
                    button {
                        class: "btn btn-primary",
                        r#type: "button",
                        disabled: disabled || submitting(),
                        "aria-busy": "{submitting}",
                        onclick: move |_| {
                            if disabled || !begin_submit(submitting) {
                                return;
                            }
                            error.set(None);
                            let request = TransactionExportRequest {
                                account_id,
                                from: selection.start_query_value(),
                                to: selection.end_query_value(),
                                include_pending: pending(),
                            };
                            spawn(async move {
                                let outcome = download_statement(request).await;
                                finish_submit(submitting);
                                match outcome {
                                    Ok(summary) => on_close.call(Some(summary)),
                                    Err(message) if message == UNAUTHORIZED => {
                                        handle_session_expired(auth, banner, "transaction export");
                                    }
                                    Err(message) => error.set(Some(message)),
                                }
                            });
                        },
                        "Download CSV"
                    }
                }
            }
        }
    }
}
