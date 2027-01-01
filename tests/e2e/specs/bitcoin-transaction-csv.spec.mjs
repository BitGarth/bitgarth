import { readFile } from "node:fs/promises";
import { expect, test } from "../helpers/mock-fixture.mjs";
import {
  TEST_BTC_ADDRESS,
  TEST_ETH_ADDRESS,
  TEST_UNKNOWN_BTC_ADDRESS,
  activatePaidHistoryWithCap,
  addAndSyncLimitedBitcoinAccount,
  configureMockServers,
  mempoolFixture,
  registerViaUiAndExpectAuthenticated,
} from "../helpers/auth.mjs";

const endpoint = "/_app/user/exports/transactions";
const receipt = mempoolFixture.transactions[1];
const receipts = Array.from({ length: 51 }, (_, i) => ({
  ...receipt,
  txid: (51 - i).toString(16).padStart(64, "0"),
  vout: [{ ...receipt.vout[0], scriptpubkey_address: TEST_UNKNOWN_BTC_ADDRESS }],
  status: {
    confirmed: true,
    block_height: 880100 - i,
    block_hash: (880100 - i).toString(16).padStart(64, "0"),
    block_time: Date.parse("2025-01-08T23:30:00Z") / 1000 - i,
  },
}));

test.use({
  actionTimeout: 5000,
  mempoolAddressData: {
    [TEST_BTC_ADDRESS]: {
      stats: { ...mempoolFixture.knownAddressStats, tx_count: 30 },
      txs: mempoolFixture.transactions,
    },
    [TEST_UNKNOWN_BTC_ADDRESS]: {
      stats: { funded_txo_sum: 51 * 95000, spent_txo_sum: 0, tx_count: 51 },
      txs: receipts,
    },
  },
});

function controls(page) {
  const dialog = page.getByRole("dialog", { name: "Export Bitcoin transactions" });
  return {
    open: page.getByRole("button", { name: "Export CSV" }),
    dialog,
    pending: dialog.getByRole("checkbox", { name: "Include pending transactions" }),
    download: dialog.getByRole("button", { name: "Download CSV" }),
    result: page.getByRole("status").filter({ hasText: "Download started" }),
  };
}

async function downloadCsv(page) {
  const [file] = await Promise.all([
    page.waitForEvent("download"),
    controls(page).download.click(),
  ]);
  return { name: file.suggestedFilename(), bytes: await readFile(await file.path()) };
}

async function limitedAccount(page, mockServers) {
  await registerViaUiAndExpectAuthenticated(page);
  const { account_id } = await addAndSyncLimitedBitcoinAccount(page, mockServers, "Cold storage");
  return `/wallets/account/${account_id}/transactions`;
}

test("confirmed account download covers every page in the saved zone", async ({ page, mockServers }) => {
  await registerViaUiAndExpectAuthenticated(page);
  await configureMockServers(page.request, mockServers);
  await activatePaidHistoryWithCap(page.request, 100);
  const zone = await page.request.post("/_app/user/settings/timezone", {
    data: { timezone: "Europe/Amsterdam" },
  });
  expect(zone.ok()).toBeTruthy();
  const added = await page.request.post("/_app/user/wallets/bitcoin/add", {
    data: { request: {
      address: TEST_UNKNOWN_BTC_ADDRESS,
      network: "mainnet",
      wallet_label: "Café",
      account_label: "Savings",
    } },
  });
  expect(added.ok()).toBeTruthy();
  const { account_id } = await added.json();
  const sync = await page.request.post("/_app/user/transactions/sync", {
    data: { request: { source: "manual" } },
  });
  expect(sync.ok()).toBeTruthy();
  await expect.poll(async () => {
    const response = await page.request.get(`/_app/user/account/${account_id}/transactions`);
    return (await response.json()).confirmed?.total;
  }).toBe(51);
  await page.goto(`/wallets/account/${account_id}/transactions?start=2024-04-06&end=2025-04-05`);
  await expect(page.getByText("1 - 50 of 51", { exact: true }).first()).toBeVisible();
  await page.getByRole("button", { name: "Failed", exact: true }).click();
  await expect(page.getByText("No transactions found").first()).toBeVisible();
  const { open, dialog, pending, result } = controls(page);
  await open.click();
  await expect(dialog).toContainText("Savings");
  await expect(dialog).toContainText("Café");
  await expect(dialog).toContainText("2024-04-06 – 2025-04-05 · Europe/Amsterdam");
  await expect(dialog).toContainText("This CSV is unencrypted and contains private financial data.");
  await expect(pending).not.toBeChecked();
  const { name, bytes } = await downloadCsv(page);
  expect(name).toBe("savings-bitcoin-2024-04-06_2025-04-05.csv");
  const csv = bytes.toString("utf8");
  expect(csv).toMatch(/^date,description,amount,currency,balance,txid,/);
  expect(csv).toContain("Café");
  expect(csv).toContain(receipts.at(-1).txid);
  expect(csv.split("\r\n")).toHaveLength(53);
  expect(csv.match(/^2025-01-09,/gm)).toHaveLength(51);
  await expect(result).toContainText("51 transactions");
  await expect(result).toContainText("History complete at last sync.");
  await expect(result).toContainText("51 available, 0 unknown");
  await expect(result).toContainText("0 pending");
  await expect(open).toBeFocused();
});

test("retry retains selection and invalid responses never start a download", async ({ page, mockServers }) => {
  await page.goto(await limitedAccount(page, mockServers));
  const { open, dialog, pending, download, result } = controls(page);
  const downloads = [];
  page.on("download", (file) => downloads.push(file));
  await open.click();
  await pending.check();
  await page.keyboard.press("Escape");
  await expect(open).toBeFocused();
  await open.click();
  await expect(pending).not.toBeChecked();
  await pending.check();
  await page.route(endpoint, route => route.fulfill({
    status: 422, json: { message: "Export too large. Choose a shorter period." },
  }), { times: 1 });
  await download.click();
  await expect(dialog.getByRole("alert")).toContainText("Choose a shorter period");
  await page.route(endpoint, route => route.fulfill({
    json: { file_name: "test.csv", csv: "partial", summary: {} },
  }), { times: 1 });
  await download.click();
  await expect(dialog.getByRole("alert")).toContainText("Could not download");
  await expect(pending).toBeChecked();
  expect(downloads).toHaveLength(0);
  const { bytes } = await downloadCsv(page);
  expect(bytes.toString("utf8")).toContain(mempoolFixture.transactions[2].txid);
  await expect(result).toContainText("1 pending");
  expect(downloads).toHaveLength(1);
  await open.click();
  await expect(pending).not.toBeChecked();
  const confirmed = await downloadCsv(page);
  expect(confirmed.bytes.toString("utf8")).not.toContain(mempoolFixture.transactions[2].txid);
  await expect(result).toContainText("2 transactions");
  await expect(result).toContainText("0 pending");
});

for (const [problem, changeCsv] of [
  ["wrong header", csv => csv.replace(/txid,.*\r\n/, "txid,junk\r\n")],
  ["missing rows", csv => csv.slice(0, csv.indexOf("\r\n") + 2)],
]) {
  test(`rejects CSV with ${problem} despite valid summary`, async ({ page, mockServers }) => {
    await page.goto(await limitedAccount(page, mockServers));
    const { open, dialog, download } = controls(page);
    const downloads = [];
    page.on("download", file => downloads.push(file));
    await open.click();
    await page.route(endpoint, async route => {
      const response = await route.fetch();
      const data = await response.json();
      expect(data.summary.rows).toBe(2);
      await route.fulfill({ response, json: { ...data, csv: changeCsv(data.csv) } });
    });
    await download.click();
    await expect(dialog.getByRole("alert")).toContainText("Could not download");
    expect(downloads).toHaveLength(0);
  });
}

test("quoted line breaks and escaped quotes stay in one CSV record", async ({ page, mockServers }) => {
  await page.goto(await limitedAccount(page, mockServers));
  await controls(page).open.click();
  await page.route(endpoint, async route => {
    const response = await route.fetch();
    const data = await response.json();
    const csv = data.csv.replace(",Received Bitcoin,", ',"Received ""Bitcoin"",\r\nfrom savings",');
    await route.fulfill({ response, json: { ...data, csv } });
  });
  const { bytes } = await downloadCsv(page);
  expect(bytes.toString("utf8")).toContain('"Received ""Bitcoin"",\r\nfrom savings"');
});

test("partial keyboard dates cannot export all history", async ({ page, mockServers }) => {
  await page.goto(await limitedAccount(page, mockServers));
  const { open, dialog } = controls(page);
  await page.getByRole("button", { name: "Custom range…" }).click();
  for (const id of ["start", "end"]) {
    const date = page.locator(`#account-transactions-${id}`);
    await expect(date).toHaveValue("");
    await date.press("1");
    await expect(date).toHaveValue("");
    expect(await date.evaluate(input => input.validity.badInput)).toBe(true);
    await expect(open).toBeDisabled();
    await date.press("Backspace");
    expect(await date.evaluate(input => input.validity.valid)).toBe(true);
    await expect(open).toBeEnabled();
  }
  await page.locator("#account-transactions-start").press("1");
  await expect(open).toBeDisabled();
  await page.getByRole("button", { name: "Hide custom dates" }).click();
  await expect(open).toBeEnabled();
  await page.getByRole("button", { name: "Custom range…" }).click();
  await page.locator("#account-transactions-end").press("1");
  await expect(open).toBeDisabled();
  await page.getByRole("button", { name: "This Year", exact: true }).click();
  await expect(open).toBeEnabled();
  await page.getByRole("button", { name: "All time", exact: true }).click();
  await open.click();
  await expect(dialog).toContainText("All history");
});

test("empty limited period preserves coverage feedback until dismissal", async ({ page, mockServers }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  const path = await limitedAccount(page, mockServers);
  await page.goto(`${path}?start=2020-04-06&end=2021-04-05`);
  const { open, dialog, result } = controls(page);
  await page.locator("#account-transactions-end").fill("");
  await expect(open).toBeDisabled();
  await page.locator("#account-transactions-end").fill("2019-04-05");
  await expect(open).toBeDisabled();
  await page.locator("#account-transactions-end").fill("2021-04-05");
  await open.click();
  await expect(dialog).toContainText("Some transactions may be missing");
  expect(await dialog.evaluate(el => el.scrollWidth <= el.clientWidth)).toBe(true);
  const { bytes } = await downloadCsv(page);
  expect(bytes.toString("utf8")).toMatch(/^date,[^\r\n]+\r\n$/);
  await expect(result).toContainText("0 transactions");
  await expect(result).toContainText("history limit");
  await page.getByRole("button", { name: "All time", exact: true }).click();
  await open.click();
  await expect(dialog).toContainText("All history");
  await dialog.getByRole("button", { name: "Cancel" }).click();
  await expect(result).toContainText("history limit");
  await result.getByRole("button", { name: "Dismiss" }).click();
  await expect(result).toHaveCount(0);
});

test("year to date uses the applied end and reports the exported snapshot", async ({ page, mockServers }) => {
  await page.goto(await limitedAccount(page, mockServers));
  const { open, dialog, result, download } = controls(page);
  await page.getByRole("button", { name: "This Year", exact: true }).click();
  await open.click();
  const today = new Date().toISOString().slice(0, 10);
  const dates = `${today.slice(0, 4)}-01-01 – ${today} · UTC`;
  await expect(dialog).toContainText(dates);
  // The account can change between the page load and the export snapshot.
  for (const [history_coverage, warnings] of [
    ["limited", ["Your plan’s history limit was reached.", "History is still syncing."]],
    ["syncing", ["History is still syncing."]],
    ["unscanned", ["This account has not been fully scanned."]],
  ]) {
    await page.route(endpoint, async route => {
      const response = await route.fetch();
      const body = await response.json();
      await route.fulfill({ json: {
        ...body, summary: { ...body.summary, history_coverage, warnings },
      } });
    }, { times: 1 });
    await downloadCsv(page);
    await expect(result).toContainText(dates);
    for (const warning of warnings) await expect(result).toContainText(warning);
    await result.getByRole("button", { name: "Dismiss" }).click();
    await open.click();
  }
  await page.route(endpoint, route => route.fulfill({ status: 401 }));
  await download.click();
  await expect(page.getByText("Your session has expired. Please log in again.")).toBeVisible();
});

test("leaving the account cancels a download still in progress", async ({ page, mockServers }) => {
  const path = await limitedAccount(page, mockServers);
  const ethereum = await page.request.post("/_app/user/wallets/ethereum/add", {
    data: { request: { address: TEST_ETH_ADDRESS, network: "mainnet", wallet_label: "Other" } },
  });
  expect(ethereum.ok()).toBeTruthy();
  const { account_id } = await ethereum.json();
  await page.goto("/wallets");
  await page.locator(`a.account-name-link[href^="${path}"]`).click();

  const { open, dialog, download, result } = controls(page);
  const downloads = [];
  page.on("download", (file) => downloads.push(file));
  const intercepted = page.waitForRequest(endpoint);
  let release;
  const response = new Promise(resolve => { release = resolve; });
  await page.route(endpoint, async route => {
    const data = await route.fetch();
    await response;
    await route.fulfill({ response: data });
  });
  await open.click();
  await download.click();
  await intercepted;
  await expect(download).toBeDisabled();
  await expect(dialog.getByRole("status")).toContainText("Preparing");
  await page.goBack();
  await page.locator(`a.account-name-link[href^="/wallets/account/${account_id}/transactions"]`).click();
  await expect(page.locator(".tx-header-wallet-label")).toHaveText("Other");
  const completed = page.waitForResponse(endpoint);
  release();
  await (await completed).finished();
  await expect(open).toHaveCount(0);
  await expect(result).toHaveCount(0);
  expect(downloads).toHaveLength(0);
});
