# Bitcoin transaction CSV

Download a statement for one on-chain Bitcoin address or HD account on any
supported network. Every plan includes access to the history you can still
read, even when sync is paused. Export uses the last saved data and makes no
requests to blockchain or price providers.

**The file is unencrypted.** It connects your labels, amounts and transaction
IDs to public addresses, including counterparties. Even the filename can
reveal the account label. Use a private folder and protect any backups.
See [Security & Privacy](security.md#exports-are-yours).

## Download in the browser

1. Open the account's transactions page. Choose a year or a custom range, or
   reset to **All time**. Check the actual end date for a year in progress.
2. Select **Export CSV** and check the account, wallet, dates and time zone.
   The file covers every page regardless of table sort or visible status.
   **Include pending transactions** starts unchecked each time.
3. Select **Download CSV**. Review the counts and warnings beside the button.
   **Download started** means the browser received the file. Check your
   downloads to confirm where it was saved.

## Download with the CLI

Use a [paired CLI](../../README.md#command-line-client) with read-only or
full access. These examples are separate choices. Create the destination
directories first.

```sh
bitgarth account list
bitgarth export transactions Savings
bitgarth export transactions Savings -f csv -o ./books/
bitgarth export transactions "Cold Storage" --year 2025 --output ~/Downloads/
bitgarth export transactions 01JC2X --from 2025-04-06 --to 2026-04-05 --output ./books/savings.csv
bitgarth export transactions Savings --include-pending
```

Use the full account ID, an exact label (case-insensitive) or a unique ID
prefix of at least four characters, in that order of precedence. Quote names
with spaces. If several accounts match, use an ID from `bitgarth account list`.
Use the stable full ID in scripts because names change and prefixes can become
ambiguous.

The file format defaults to CSV. Use `-f csv` or `--format csv` to choose it
explicitly. An explicit filename can have any extension.

The CLI saves to the current directory by default. An existing directory
passed to `-o/--output` uses the suggested filename. An explicit file path
uses the name you provide. Its parent must exist. The CLI follows symbolic
links in the path. If `--output` links to a directory, the CLI saves the
suggested filename inside it. The CLI refuses broken links, link loops and
special files such as devices, sockets and named pipes.

By default, the CLI refuses to replace an existing file, including one
reached through a symlink. Choose another path or use `--overwrite`.

| Selection | Suggested filename for Savings |
|---|---|
| Calendar year | `savings-bitcoin-2025.csv` |
| Custom tax year | `savings-bitcoin-2025-04-06_2026-04-05.csv` |
| All history downloaded on 20 November 2026 | `savings-bitcoin-2026-11-20.csv` |

Both clients use the lowercase ASCII letters and digits in the account label,
joining groups with hyphens, up to 64 characters. An empty result becomes
`account-<account_id>`. Different labels can produce the same name. The name
doesn't change when you include pending rows.

### Refresh a year

For a repeatable annual refresh, use the same full account ID and an explicit
path. For example, to replace a tax-year statement for Savings by label, run

```sh
bitgarth export transactions Savings --from 2025-04-06 --to 2026-04-05 --output ./books/savings-2025-26.csv --overwrite
```

`--overwrite` creates a missing file or atomically replaces a regular file
without prompting. **A partial history or even an empty period is a successful
download.** If no rows match, only the header replaces the old contents. To
review changes first, save under another name and check the counts and
warnings before replacing your records.

If `latest.csv` links to `archive/2025.csv`, overwriting `latest.csv`
replaces `archive/2025.csv` and keeps the link intact. This also applies
when the suggested filename is a symlink. The CLI reports the path you
used. **Use directories and links you trust.** A link can point outside
the chosen directory.

The CLI validates the download and writes a private temporary file beside
the resolved target. A failure before replacement leaves the old file and
any links intact. Forced termination can leave a temporary plaintext file
behind. Check the target directory before sharing or syncing it.

For a large statement, try a shorter period. The complete response including
JSON encoding and feedback must fit within 64 MiB. The CLI allows five minutes
for this download.

## Dates and corrections

CSV dates use your BitGarth time zone. hledger journal exports currently use UTC, so a transaction near midnight can have a different date, or fall in a different year. Use one of the two for each account.

The browser and CLI both use the saved zone, falling back to UTC. Without
dates, you get all available history. Use `--year YYYY` for January through
December or supply both `--from` and `--to` as YYYY-MM-DD. Both endpoints
count, even for a single day.

Confirmed transactions use block time when available and consistent.
Pending transactions use the first time BitGarth saw them and appear after
the confirmed rows only if requested. A payment first seen on 31 December
and confirmed on 1 January moves into January. Refresh both periods. Dropped,
replaced and failed transactions are excluded.

Regenerate the whole period to catch corrections. A reorganization, newly
discovered addresses or history, corrected timestamps, price changes for an
earlier date, new settings and account or wallet renames can change earlier
rows. Pending transactions can change or disappear.

## Read the download summary

The CLI prints the saved path, counts and warnings to stderr, including when
redirected. A path can reveal the account label or an OS username. Add `--json`
for a summary on stdout with the saved path in `file`. Only the destination
file gets the CSV. The command
`bitgarth export transactions Savings --year 2025 --include-pending --json`
could report the following for this [fictional statement](examples/savings-bitcoin-2025.csv).

```json
{
  "file": "savings-bitcoin-2025.csv",
  "account_id": "01JGFJJZ00DQJQJWQGJ8NDZSM6",
  "from": "2025-01-01",
  "to": "2025-12-31",
  "timezone": "Europe/Amsterdam",
  "plaintext": true,
  "include_pending": true,
  "rows": 5,
  "pending_rows": 1,
  "history_coverage": "complete",
  "balance_reliability": {"final": 4, "unknown": 0},
  "date_order_blank_balances": 0,
  "partial_address_rows": 0,
  "fallback_time_rows": 0,
  "warnings": []
}
```

- `history_coverage` describes the account at last sync. With `limited`
  (plan limit), `unscanned` or `syncing`, transactions may be missing.
  Read all warnings even for zero rows. A limited account can also be syncing.
- `final` and `unknown` count confirmed rows with and without a balance.
  Add both counts and `pending_rows` to get `rows`. Pending balances are
  always blank.
- `date_order_blank_balances` counts a subset of `unknown`. When block
  times cross midnight backwards, affected rows keep their dates and amounts
  but lose balance assertions that would be checked in a different order.
- `partial_address_rows` counts rows missing some input or output evidence.
  This can happen even with complete transaction history.
- `fallback_time_rows` counts confirmed rows using a saved ledger time when
  block timing is missing or inconsistent. Check those accounting dates.
  Pending first-seen times never count as fallbacks.

## Read the 33 fields

CSV v1 has one header, UTF-8 without a BOM, comma separators, standard
double-quote escaping and CRLF record endings. There is one row per transaction
ID for this account, even when several of its addresses are involved. A
transfer between accounts appears in each file from that account's perspective.

Import IDs and amounts as text or use exact decimal arithmetic. Spreadsheets
can round large numbers. BTC always has eight decimal places, regardless of
display settings. One satoshi is `0.00000001`. A blank means unavailable or
inapplicable. A known zero is `0.00000000`.

Free text that could start a spreadsheet formula gets a visible leading
apostrophe. This includes `=`, `+`, `-`, `@` and their full-width forms
after whitespace or controls, and leading tabs or line breaks. Negative
amounts stay numeric. Import text as text and keep the original file.
Re-saving in a spreadsheet can remove escapes or change values.

| Position | Fields, in order | Meaning |
|---|---|---|
| 1–2 | `date`, `description` | Local accounting day and wording such as “Received Bitcoin”. |
| 3–5 | `amount`, `currency`, `balance` | Signed net change, BTC and account balance immediately afterwards. |
| 6 | `txid` | Full transaction hash. |
| 7–9 | `amount_excluding_fee`, `fee`, `network_fee` | Signed change before the account fee, the account's share and the whole transaction fee. |
| 10–11 | `transaction_status`, `direction` | `confirmed` or `pending`, then `send`, `receive` or `self_transfer`. |
| 12–14 | `timestamp`, `block_height`, `block_hash` | Local RFC 3339 time with UTC offset, then block details when known. Pending rows have neither block field. |
| 15–18 | `network`, `account_id`, `account_label`, `wallet_label` | Network, public account ID and current names. Use network, account ID and txid to match rows across exports. |
| 19–20 | `label`, `category` | Reserved and blank in v1. |
| 21–22 | `owned_input_total`, `owned_output_total` | Gross BTC spent and received by this account, including change. |
| 23–25 | `fiat_currency`, `fiat_rate`, `fiat_source` | Reporting currency, price per BTC and price source. |
| 26–28 | `fiat_amount`, `fiat_amount_excluding_fee`, `fiat_fee` | Converted net change, change before fees and account fee. |
| 29–31 | `address_detail`, `input_addresses`, `output_addresses` | `complete` or `partial`, then space-separated known addresses in index order, including repeats. |
| 32–33 | `inputs_json`, `outputs_json` | JSON arrays of individual inputs and outputs. |

**Fees.** Reconcile using `amount`. It already includes the account's fee.
Sending 0.00100000 BTC with a 0.00000500 BTC fee reduces the balance by
0.00100500 BTC. A receiver with no inputs pays zero. A sender pays the
whole fee when all inputs are proven to belong to it. Shared or uncertain
inputs can leave both `fee` and `amount_excluding_fee` blank. A known zero
network fee normally means a zero account fee. Count `network_fee` only
once per network and txid across files. While address ownership changes
are being applied, BitGarth can keep the saved movement and leave both
owned totals and the fee split blank.

**Historical fiat.** Mainnet uses your latest price override on that local
day at or before the transaction (`user`), then an eligible stored daily
price if enabled (`coingecko_daily`). There is no spot price substitution.
Each value rounds independently to currency precision, with ties away from
zero. Components can differ from the net by one minor unit. Pending rows
and rows without a price keep only the reporting currency. Test networks
have no fiat fields populated.

**Address details.** Parse the CSV first, then decode each JSON cell. Entries
have a zero-based `index`, `address`, exact BTC string `value` and `owned`
for this account when the ledger was published. Inputs also have
`prev_txid` and `prev_vout`. Unknowns, addressless scripts and inapplicable
coinbase details use JSON `null`. Unknown ownership differs from `false`.
An empty array means no entries were available for that side.

## Check balances with hledger

BitGarth checks balances from zero across the account's whole confirmed
history before filtering the period. If history is incomplete, the ledger
lags behind synced transactions or a stored balance is missing, all balances
are blank. A routine sync alone can leave verified balances intact.

Save these rules as `savings.rules` for a **confirmed-only** file. Pending
rows may predate confirmed rows and require separate handling.

```text
skip 1
fields date, description, amount, currency, balance, txid
code %txid
account1 assets:bitcoin:savings
account2 equity:unclassified
```

```sh
bitgarth export transactions Savings --year 2025
hledger --rules=savings.rules -f savings-bitcoin-2025.csv check assertions
```

The example rules put the transaction ID in the journal code. Each populated
balance asserts the account total after the posting. A blank adds no check.
If you start with funds, include earlier history or an opening balance in
your journal before checking. Keep the original order within each date and
avoid importing the same account from both CSV and journal exports.
