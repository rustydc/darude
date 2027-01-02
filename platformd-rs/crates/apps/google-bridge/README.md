# Google Bridge

Connect one Google account to Darude. The owner can pin one Google calendar,
one Drive folder and one spreadsheet. Each has an independent API that agents,
CapsScript and other grains can discover through ordinary capability grants.
This is a third-party integration. It does not run a background synchronization
job or replace Darude Calendar.

## Connect

1. Deploy the matching platformd build with [OAuth callbacks](../../../../docs/oauth-callbacks.md).
   Check the public Darude scheme and hostname. Open **Google Bridge** from
   the App library. Allow its declared network access.
2. In [Google Cloud Console](https://console.cloud.google.com/), enable the
   APIs you need (Google Calendar API, Google Drive API and Google Sheets API).
   Configure the OAuth consent screen, including your account under test
   users if the app is in testing. Create a **Web application** OAuth client
   and register the exact authorized redirect URI displayed by the grain,
   typically `https://darude.example.org/oauth/callback`. Use HTTPS outside
   localhost. Do not register a grain subdomain or a wildcard.
3. Enter the client ID and secret in the owner UI. Select read or read/write
   for each service you need, leaving others off. Calendar read is the
   initial selection. Follow the Google link, review consent and return to
   the open grain within ten minutes in the same browser. The grain requests
   offline access. External apps in Google's testing mode may need fresh
   consent after seven days.
4. Select an existing calendar from the list. To bind Drive or Sheets, paste
   the folder or spreadsheet URL or ID. The bridge checks access with Google.
   Resource IDs and the account subject are pinned permanently. Create
   another grain for a different account, calendar, folder or spreadsheet.
5. Open **Access → Connect grains**. Choose a receiving grain and one of
   this grain's services. Deselect any unneeded rights. Grant each service
   separately. A grant made before binding starts working once you bind
   that service. Make sure you trust existing grant holders before doing so.

## Delegation

| Service | Right | Methods |
| --- | --- | --- |
| `google.calendar.v1` | `calendar-read` | `listEvents`, `getEvent`, `changes` |
| | `calendar-create` | `createEvent` only |
| | `calendar-edit` | Read and create, plus `updateEvent` and `deleteEvent` |
| `google.drive.v1` | `drive-read` | `listFiles`, `readFile` |
| | `drive-create` | `createFile` only |
| `google.sheets.v1` | `sheets-read` | `readRange` |
| | `sheets-edit` | Read, `writeRange` and `appendRows` |

The bridge fills in the bound resource ID. Credentials and owner setup are
private to the grain. Calls on Google are attributed to the connected
account. The provider checks the Darude right and enabled service on every
call. Google enforces the account's access to the specific resource too.

For example, label grants `family`, `documents` and `budget` in CapsScript.

```python
page = await family.listEvents(
    timeMin="2027-02-01T00:00:00Z", timeMax="2027-02-08T00:00:00Z"
)
files = await documents.listFiles(pageSize=20)
await budget.appendRows(range="Ledger!A:B", rows=[{"cells": ["Groceries", "42.50"]}])
```

- Calendar events accept a pair of `{"date":"2027-02-01"}` objects with an
  exclusive end date, or `dateTime` values with RFC 3339 offsets and optional
  IANA `timeZone`. Edits require the current etag. Update replaces summary,
  location, description, start and end. Editing or deleting recurring events
  or events with guests is blocked. `changes` returns paged deltas with
  deleted IDs. Start with empty tokens. Save the new sync token after the
  last page and rescan if Google expires it.
- Drive lists immediate children. Read regular files up to 8 MiB. The
  bridge checks parent and version around each download. Shortcuts,
  descendants and native Docs exports are excluded. Upload creates a new
  file. There is no overwrite, delete or share operation.
- Sheets covers the selected spreadsheet, including its tabs. Reads return
  formatted strings. Supply literal strings in `rows[].cells`. Writes use
  RAW mode with a maximum of 10,000 cells and 2 MiB per call. A string
  starting with `=` stays text. Responses are capped at 8 MiB.
- Inspect Google before retrying a create or append after a network error.
  The bridge retries only after an explicit HTTP 401 and token refresh.

## Account security

Google scopes are broader than individual Darude grants. All connections
request `openid` and `email` to pin the account. Calendar requests
`calendar.calendarlist.readonly` and `calendar.events.readonly` or
`calendar.events`. Drive uses `drive.readonly` or full `drive` for upload
into pre-existing folders. Sheets uses `spreadsheets.readonly` or
`spreadsheets`. These are Google auth scope suffixes. Google may require
verification or a security assessment for public apps, especially Drive.
Use a dedicated account or project to limit upstream access.

**Change access** repeats consent with incremental authorization. Google
can retain previously approved scopes. The bridge gates operations by
the latest selected modes. **Disconnect** clears local credentials and
leaves grants and resource selections intact. To stop a particular
recipient, sever its Darude grant. To revoke Google's authorization,
remove the connection in [Google Account](https://myaccount.google.com/connections).
The client secret and refresh token live in private grain state in
`google.json`, mode 0600, without additional encryption. Protect the
host, exports and backups. Access tokens and PKCE verifiers stay in memory.

## Implementation and checks

[Discovery projections](discovery/) derive from the
[Google API Python client Discovery cache](https://github.com/googleapis/google-api-python-client/tree/main/googleapiclient/discovery_cache/documents)
under Apache 2.0. Only reviewed methods, paths and properties are retained.
Run `discovery/refresh.py` with the upstream documents directory and review
the diff. The bridge never downloads schemas at runtime. The operation
table in [schema.rs](src/schema.rs) fixes ordinals, documentation and
rights. The [shared generator](../../schema-gen/src/lib.rs) and Darude
runtime publish and dispatch native, introspectable Cap’n Proto schemas.

From `platformd-rs` run the following checks.

```sh
cargo test --locked -p darude-schema-gen -p darude-google-bridge -p darude-capscript -p darude-platformd-http
RUST_LOG=info python3 crates/apps/google-bridge/tests/packaged.py
RUST_LOG=info python3 crates/apps/google-bridge/tests/ui.py
```

The Python tests need local platformd, static egress bridge and packaged
Google Bridge, CapsScript, Basic Chat and fake model images. The UI test
also needs Playwright and Chromium. These tests use localhost, a Google
simulator and browser fixtures. Before production use, check actual consent,
token refresh and reads and writes on disposable Google resources.
