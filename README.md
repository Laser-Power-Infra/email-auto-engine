# Email Auto Engine

Reads one or more mailboxes, keeps the mails from chosen senders (with their attachments and thread id) in PostgreSQL, and works out by fixed rules the sales register row each enquiry would become. An LLM is optional and is only asked for the fields the rules could not fill.

```
mailbox A ─┐
           ├─► fetch (Inbox, + Trash if switched on) ─► sender filter ─► save ─► register row (rules) ─► [optional] missing fields (LLM) ─► [later] actions
mailbox B ─┘
```

Everything runs in Docker. Windows Smart App Control on the development machine blocks locally built programs, so `cargo run` does not work directly on Windows.

## 1. Give the engine access to a mailbox

The engine logs in with an **App Password**: a separate 16-letter password made only for it. The real mail password is never given to the engine, and the App Password can be cancelled at any time.

For each mailbox:

1. Sign in to the mailbox in a browser.
2. Google Account → Security → turn on **2-Step Verification**.
3. Open <https://myaccount.google.com/apppasswords>, create a password named `email engine`, and copy the 16 letters.

For a company (Google Workspace) mailbox the admin must allow IMAP and app passwords.

## 2. Fill in the two settings files

1. Copy `.env.example` to `.env` and paste the app passwords (`MAILBOX_A_PASSWORD`, `MAILBOX_B_PASSWORD`) and, for the sales register, a Smartsheet token as `SMARTSHEET_API_TOKEN`. Only if you switch the LLM step on, also paste a Claude API key from <https://platform.claude.com> as `ANTHROPIC_API_KEY`. `.env` is never committed.
2. Copy `config.example.toml` to `config.toml`. For each mailbox set the address, `host = "imap.gmail.com"`, the senders to keep, and whether to read Trash. A Laser Power mailbox, whose sent mails go to a POST API and whose Inbox mails are saved by category, gets `flow = "laserpower"`, `sent_to`, `since` and `categories` instead (see section 9). Fill in `[smartsheet]`, or delete that block to only collect mails. Leave `[analysis]` commented out to run without any LLM.

## 3. Test the access

On a developer PC the engine is built and run from source inside the Rust image. Every command starts the same way (PowerShell, in the project folder):

```
$run = "docker run --rm -v ""${PWD}:/app"" -v email_auto_engine_target:/app/target -v email_auto_engine_cargo:/usr/local/cargo/registry -w /app"
iex "$run rust:1 cargo run -- --check"
```

Prints one line per mailbox, for example `login OK, Gmail thread ids: yes, Trash folder: [Gmail]/Bin`. It reads and saves nothing.

## 4. Run

| What | Command |
|---|---|
| One cycle, then stop | `iex "$run rust:1 cargo run -- --once"` |
| With `[analysis]` on: see what the waiting mails would cost, without calling the LLM | `iex "$run rust:1 cargo run -- --estimate"` |
| Tests | `iex "$run rust:1 cargo test"` |

**The database.** The engine saves in the database that `DATABASE_URL` in `.env` names, and in no other. No database is started on the PC. The address must be one Docker can reach (the server's address, not `localhost`). This is the same database the server engine works on: a run from a PC saves real data there.

**The tests that need real services** are left out of `cargo test`: two write test rows in a database, one reads the real sheet. They take their settings from the environment, not from `.env`. Give the database tests a Postgres of their own, never the real one: `iex "$run --network <its network> -e DATABASE_URL=postgres://<user>:<password>@<test host>/email_engine -e SMARTSHEET_API_TOKEN=<token> rust:1 cargo test -- --include-ignored"`.

**Keep running.** That is the server's job (section 7). `docker-compose.yml` is the server's file, in the same shape as the other ET_Dashboard projects: it runs the image GitHub builds, with `.env.production` and `config.toml` next to it.

## 5. Look at the data

Open the database of `DATABASE_URL` with any Postgres program. On the server:

```
docker exec -it postgres psql -U <user> -d email_engine
```

```sql
-- every saved mail
SELECT id, mailbox, folder, sender, subject, status, category FROM emails ORDER BY sent_at;

-- one conversation, oldest first
SELECT sent_at, sender, subject, category FROM emails
WHERE mailbox = '…' AND thread_id = '…' ORDER BY sent_at;

-- the register row of a mail, and what stops it from being entered as it is
SELECT entry_proposed->'enquiry', entry_proposed->'items', entry_proposed->'problems' FROM emails WHERE id = 1;

-- rows that need a person, by reason
SELECT regexp_replace(p, ':.*', '') AS reason, count(*) FROM emails, jsonb_array_elements_text(entry_proposed->'problems') p GROUP BY 1 ORDER BY 2 DESC;

-- attachments of a mail
SELECT filename, content_type, size_bytes FROM attachments WHERE email_id = 1;

-- what the LLM calls used, per day (tokens as the API reports them)
SELECT analysed_at::date AS day, model, count(*) AS calls,
       sum((usage->>'input_tokens')::int) AS tokens_in,
       sum((usage->>'cache_read_input_tokens')::int) AS cache_read,
       sum((usage->>'output_tokens')::int) AS tokens_out
FROM emails WHERE usage IS NOT NULL GROUP BY 1, 2 ORDER BY 1;
```

## 6. Compare with the sales register

With a `[smartsheet]` block in `config.toml`, the engine saves the register row and item rows each enquiry would become (`emails.entry_proposed`). Nothing is written to Smartsheet.

On the server, in `D:/email-auto-engine` (the script reads the database through its container there):

```
.\compare.ps1 -Since 2026-12-02 -DbUser <user>
```

This reads the rows people made in the two sheets since that date, matches them with the saved mails (by Reference No, then by subject and customer email), prints how many values are the same, and writes every row to `compare.csv`. The file holds customer data and is not committed.

## 7. Run on the server (dry run)

The server runs the same engine from an image that GitHub Actions builds (`.github/workflows/deploy.yml`): every push to `main` runs the unit tests, builds `ghcr.io/laser-power-infra/email-auto-engine`, and the server's self-hosted runner pulls it into `D:/email-auto-engine` (`docker-compose.yml`). The heavy build never runs on a developer PC.

It is a **dry run**: nothing is written to Smartsheet. For every mail that becomes a row, the console shows what the entry form would send: its fields, one per line, with the files it carries, and the item rows as a table (the item name last, so the columns stay in line). A field the engine does not fill (the Docket No is Smartsheet's own number, the UIC box stays unchecked) is left empty.

```
[mail 231] Sales Enquiry 3: WRITE
    Docket No                   :
    Enquiry Date(MM-DD-YY)      : 12-07-26
    Party Name                  : VISHWANATH PROJECTS LIMITED
    Enquiry from Email id       : purchase@example.in
    Email Subject Line          : Requirement of LT cable
    Reference No                : VIS071220261228
    Enquiry From Contact Person : U. Meena
    Enquiry From Contact No.    : 9830012345
    Enquiry Forwarded To UIC    :
    Attachments                 : Gmail - Fwd_ Requirement of LT cable.pdf
                                  BOQ.xlsx
[mail 231] SALES ENQUIRY ITEM LIST ERP 11: 2 row(s)
    DOCKET NO. |       QTY | Unit | PARTY ITEM NAME
               |     2.500 | KMS  | 3C x 300 sqmm XLPE
               |     4.000 |      | Joint kit   <- HOLD (quantity or unit not clear)
[mail 231] NOTE: type by rules: Purchase (Tender/ Purchase is not a form field; marketing fills it later)
[mail 231] NOTE: same thread as mail 198, which already has a row
```

The files are what people attach with the form today: the mail itself as Gmail prints it to PDF (`Gmail - <subject>.pdf`, with `:` and `/` turned into `_`), then the mail's own attachments (pictures placed inside the body are left out). Only the names are shown and saved (`entry_proposed->'files'`); the PDF print itself is not made yet.

`WRITE` is a row that could go in as it is. `HOLD (reason)` is a row that could not: no party for a new customer, no reference number, an item without a clear quantity or unit, or an item list nobody read. The same rows are in `emails.entry_proposed`.

Once, by hand, on the server:

1. Make the database in the shared postgres container: `docker exec postgres psql -U <user> -c "CREATE DATABASE email_engine"`. The engine makes its own tables on the first start.
2. Make the folder `D:/email-auto-engine/` with two files (neither is in git):
   - `.env.production`:
     ```
     DATABASE_URL=postgres://<user>:<password>@postgres:5432/email_engine
     LASER_ONE_PASSWORD=<app password of the mailbox>
     SMARTSHEET_API_TOKEN=<token>
     CLAUDE_API_KEY=<key, only if [analysis] is on in config.toml>
     ```
   - `config.toml`: as on the development PC, but without the `since` line, so it reads only mails that arrive after its first start.
3. Push to `main` (or re-run the workflow). The deploy job stops with a message while one of the two files is missing.

| What | Command (in `D:/email-auto-engine`) |
|---|---|
| Watch it | `docker compose logs -f email-auto-engine` |
| Only the row headers, with WRITE or HOLD | `docker compose logs email-auto-engine \| Select-String "\[mail "` |
| Match with what people entered | `.\compare.ps1 -Since 2026-12-15 -DbUser <user>` |
| Stop / start | `docker compose stop email-auto-engine` / `docker compose up -d` |

## 8. GTP feed

AUTO GTP asks the engine for the mails and files of one docket. The feed only reads. It is on only when `GTP_FEED_API_KEY` is set (and `config.toml` has `[smartsheet]`); without the key no port is opened. Every call must send the key in the header `x-api-key`, else the answer is `401`.

| Call | Answer |
|---|---|
| `GET /api/gtp/docket-emails?docket_no=ENQ-22389-25-26` | JSON: `threads` (one entry per mail, oldest first, with the mail's text) and `files` |
| `GET /api/gtp/file/<id>` | One attachment. `<id>` comes from `files[].path`. Only files of enquiry mails are served. |

```json
{
  "success": true,
  "docket_no": "ENQ-22389-25-26",
  "threads": [
    { "thread_id": "19a…", "subject": "Fwd: …", "date": "2026-12-15 11:42:00", "from": "sales.person@example.com",
      "direction": "in", "body": "plain text of the mail", "match_confidence": "high" }
  ],
  "files": [
    { "name": "Technical Spec.pdf", "path": "/api/gtp/file/12", "thread_id": "19a…", "subject": "Fwd: …",
      "date": "2026-12-15 11:42:00", "size": 482113 }
  ]
}
```

- **How a docket finds its mail.** The engine does not know docket numbers: people make the row and Smartsheet numbers it. For each call the engine reads the docket's row from the register and looks for the mail it was made from, best rule first: same Reference No (`high`), same subject and customer address (`high`), same subject only (`medium`), same customer address and enquiry date (`low`). Then every saved mail of that Gmail thread is returned, so a later reminder or change comes last.
- **`body`** is the mail's plain text without reply marks (`>`), cut at 20,000 characters. The forwarded customer message stays in: it is the client's requirement.
- **`files`** leaves out pictures placed inside the body (logos). A file that a reminder forwards again (same name and size) is listed once.
- **Limits.** Only mails the engine saved are known, so a docket made before the engine started gives empty lists. A row made in the last few minutes may not be found yet (Smartsheet's search is a little behind): ask again later. A `medium` match on a common subject can bring more than one enquiry.

On the server: add `GTP_FEED_API_KEY=<long random key>` to `.env.production`. The feed listens on port `4185` of the server (`docker-compose.yml`). To try it:

```
curl -H "x-api-key: <key>" "http://localhost:4185/api/gtp/docket-emails?docket_no=ENQ-22389-25-26"
```

## 9. Laser Power: categories, and sent mails to a POST API

For a mailbox with `flow = "laserpower"` the engine saves three kinds of mail, each under a category:

| Category | Which mails | Saved | Sent to the API |
|---|---|---|---|
| a name from `categories`, for example `reverse_auction` | **Inbox** mails whose subject holds one of the category's words | yes | no |
| `send_armouring` | **Sent** mails that went to one of the `sent_to` addresses (To, Cc or Bcc) | yes | yes, with their files |

Only mails on or after the `since` date are read. Both folders are opened read-only.

Settings in `config.toml`:

```toml
[[mailbox]]
address      = "someone@laserpowerinfra.com"
flow         = "laserpower"
host         = "imap.gmail.com"
password_env = "MAILBOX_B_PASSWORD"
sent_to      = ["entry.mailbox@gmail.com", "enquiry@laserpowerinfra.com"]
since        = "2026-12-15"     # start date, needed
categories = [
    { name = "reverse_auction",      words = ["RA", "Reverse Auction", "Auction"], not_from = ["superprocure"] },
    { name = "tender_clarification", words = ["Clarification", "Required document"] },
]

[laserpower]
post_url    = "https://your-server/api/laserpower/sent-mail"
api_key_env = "LASERPOWER_POST_KEY"   # name of the line in .env that holds the key
```

Without the `[laserpower]` block the Sent folder is not read. Without `categories` the Inbox is not read.

**The Inbox categories.** Every cycle the engine reads the headers of the mails that arrived since its last look, and saves the mails whose **subject** fits a category. The body is not looked at: words like "clarification" stand in too many signatures and newsletters.

- A word fits as a whole word, and capitals do not matter: `RA` fits "RA Notification" and "Fwd: RA-2", not "Rate". `Auction` does not fit "Auctions"; add that word if it is wanted.
- `not_from` (optional) leaves senders out: a mail whose sender address holds one of these texts never gets the category. `superprocure` keeps SuperProcure's "Auction Start Notification" mails (transport) out of `reverse_auction`. Such a mail is not saved.
- A subject that fits two categories gets the first one of the list.
- A mail of this mailbox is saved only with a category. The category is never empty and never `other`: a mail that fits no rule is not saved.
- To change a category, change its words in `config.toml` and restart. The new words count for mails that arrive from then on. To read the Inbox again from the `since` date: `DELETE FROM folder_state WHERE mailbox = '<address>' AND folder = 'INBOX';` (a mail already saved is not saved twice).

**Where the mails are.** In the same tables as the sales mails, `emails` and `attachments`, with `category` filled and `status = 'saved'`. They get no register row and no LLM call, and the GTP feed never gives them out.

```sql
SELECT category, count(*) FROM emails WHERE status = 'saved' GROUP BY 1;
SELECT sent_at, category, sender, subject FROM emails WHERE status = 'saved' ORDER BY sent_at DESC;
```

**The Sent mails.** Every cycle the matching mails are found, the ones already noted in the table `relayed` are left out, and the rest are sent **newest first**, at most 25 per cycle, one POST per mail. Each mail is saved (category `send_armouring`) just before it is sent, so it is in the database whatever the API answers. `--check` shows the Sent folder, how many mails match and the Inbox categories, without reading or sending one.

**What the API gets.** `POST <post_url>` with the headers `x-api-key: <key>` and `Content-Type: application/json`:

```json
{
  "mailbox": "someone@laserpowerinfra.com",
  "folder": "[Gmail]/Sent Mail",
  "message_id": "CAKx...@mail.gmail.com",
  "thread_id": "19b2c3d4e5f60718",
  "in_reply_to": null,
  "from": "someone@laserpowerinfra.com",
  "to": ["entry.mailbox@gmail.com"],
  "cc": [],
  "bcc": [],
  "subject": "Fwd: Enquiry for cable",
  "date": "2026-12-16 15:20:00",
  "body_text": "...",
  "body_html": "...",
  "files": [
    { "name": "enquiry.pdf", "content_type": "application/pdf", "size": 104857, "inline": false, "content_base64": "JVBERi0xLjQK..." }
  ]
}
```

`date` is India time. `thread_id` is Gmail's thread id, the same one the GTP feed gives. `inline: true` marks a picture placed inside the body (mostly logos). `size` is the file's size in bytes before base64. Any text field can be `null`.

**What the API must do:**

- Answer **200 or 201** once the mail is stored. Then the engine notes the mail as sent and never sends it again.
- Allow a request body of **50 MB**: a mail with large files is big, and base64 makes it a third bigger.
- Take the same `message_id` twice without making two records. If the engine cannot save its note after a good answer, it sends that mail again in the next cycle.

**What the engine does with other answers:**

| Answer | Meaning | What happens |
|---|---|---|
| 400, 413, 422 | The API will not take this mail | Noted with the reason, named in the log, not tried again |
| anything else, or no answer | Wrong key, wrong address, API down | Nothing is noted; the mail waits and is tried again next cycle |

A mail that makes the engine crash is tried 3 times, then set aside and named in the log.

To send a mail again (a refused one, or all of them to a new API), delete its note; the next cycle sends it:

```sql
SELECT uid, subject, result, at FROM relayed ORDER BY at DESC;   -- the notes
DELETE FROM relayed WHERE uid = 12345;                           -- send this one again
```

Google blocks an account's IMAP for about a day after 2,500 MB of downloads in a day. The engine stops for the day at 1,500 MB per mailbox. With a recent `since` date this is never reached; it matters only when `since` is set years back.

## Architecture

What talks to what. The engine is one small program in one container. It changes nothing in a mailbox and writes nothing to Smartsheet. The only thing it sends out is the Laser Power mails to their POST API (section 9).

```mermaid
flowchart LR
    subgraph Outside["Outside services"]
        G["Gmail mailbox<br/>IMAP, read-only"]
        S["Smartsheet<br/>read-only: party names and past rows"]
        C["Claude API<br/>optional"]
    end
    subgraph Server["Server: Docker, network infra"]
        E["email-auto-engine<br/>one Rust program"]
        P[("PostgreSQL<br/>database email_engine")]
    end
    G -->|"new mails"| E
    G2["Laser Power mailbox<br/>Inbox and Sent folder, read-only"] -->|"category mails, sent mails"| E
    E -->|"POST, with the key"| X["POST API<br/>(section 9)"]
    S -->|"sales register"| E
    E <-->|"mails, attachments, rows"| P
    E -.->|"only the fields the rules left empty"| C
    E -->|"dry run"| L["Console log"]
    P --> K["compare.ps1"]
    S --> K
    K --> V["compare.csv"]
    A["AUTO GTP"] -->|"docket number, with the key"| E
```

| Part | What it does |
|---|---|
| **Shared by every mailbox** | |
| `src/main.rs` | The loop: one cycle every `poll_seconds`. |
| `src/config.rs` | Reads `config.toml`: mailboxes with their `flow`, senders, sheet ids, LLM settings. |
| `src/fetch.rs` | Opens each folder read-only, finds the mails that arrived since the last check, saves the ones from listed senders. |
| `src/db.rs`, `schema.sql` | The tables: `emails` (one row per saved mail, with its proposed register row), `attachments`, `folder_state` (how far each folder was read), `relayed` (one note per Laser Power mail given to the POST API). |
| `src/text.rs` | Takes the text out of PDF and Excel attachments and cuts it into parts. |
| **`src/gmail/`: sales enquiries** | The work on the mails of the `flow = "gmail"` mailboxes. |
| `src/gmail/rules.rs` | Reads the mail by fixed rules: customer, date, subject, party, type, contact, item table. |
| `src/gmail/analyse.rs` | Runs the rules for every waiting mail and asks the LLM only for what is still missing. |
| `src/gmail/sheet.rs` | Reads the register from Smartsheet, builds the row as the entry form would send it, prints it. |
| `src/gmail/feed.rs` | The GTP feed: a small read-only web API, behind a key. |
| **`src/laserpower/`: the Laser Power mailbox** | The work on the `flow = "laserpower"` mailboxes: saves the Inbox mails whose subject fits a category, and saves the mails in Sent that went to the `sent_to` addresses and gives each to the POST API (section 9). |
| `compare.ps1` | Run by hand: matches the proposed rows with the rows people made. |

### Two mailboxes, two folders

Every `[[mailbox]]` block in `config.toml` belongs to one flow, and each flow has its own code folder.

- `flow = "gmail"` (also when the line is missing): the mails are sales enquiries. Each gets its register row, and the GTP feed can give it out.
- `flow = "laserpower"`: the mails this mailbox sent to the `sent_to` addresses go to a POST API, and its Inbox mails that fit a category are saved (section 9). Its mails are only kept: none gets a register row or an LLM call, and the GTP feed never gives them out.

All mailboxes are checked in every cycle, one after the other, and a failure in one does not stop the others. Each keeps its own record of what was already read or sent.

How a change reaches the server:

```mermaid
flowchart LR
    A["Push to main"] --> B["GitHub Actions:<br/>unit tests"]
    B --> C["Build the image,<br/>push to GHCR"]
    C --> D["Runner on the server:<br/>pull the image,<br/>docker compose up"]
    D --> E["Container email-auto-engine<br/>in D:/email-auto-engine"]
```

If the tests or the build fail, the server keeps the version it has.

## Process flow

What happens to one mail, from the mailbox to the console. The cycle repeats every `poll_seconds`.

```mermaid
flowchart TD
    A["Every poll_seconds:<br/>open each folder read-only"] --> B{"First check of this folder<br/>and no since date?"}
    B -->|"yes"| B1["Note where the folder ends.<br/>Read nothing: only later mails count"]
    B -->|"no"| C["Find the mails that arrived<br/>since the last check"]
    C --> D{"Sender on the<br/>senders list?"}
    D -->|"no"| D1["Log: not saved,<br/>sender is not on the list"]
    D -->|"yes"| E["Save the mail and its attachments<br/>status: pending"]
    E --> F["Rules read the mail"]
    F --> G{"What is it?"}
    G -->|"not an enquiry"| G1["Category other.<br/>Log: no register row"]
    G -->|"GeM docket mail"| G2["Tender docket row,<br/>no item list"]
    G -->|"enquiry"| H{"Is a field<br/>still missing?"}
    H -->|"no"| M["Build the register row,<br/>the item rows and the file names"]
    H -->|"yes, LLM off"| M
    H -->|"yes, LLM on"| I["LLM step 1: the mail body only,<br/>for the missing fields"]
    I --> J{"Item list<br/>still missing?"}
    J -->|"no"| M
    J -->|"yes"| K["LLM step 2: attachment text in parts.<br/>Stop when the list is complete,<br/>or at the size or money limit"]
    K --> M
    G2 --> N
    M --> N{"Any problem<br/>on the row?"}
    N -->|"none"| W["WRITE"]
    N -->|"some"| X["HOLD with the reason"]
    W --> Z["Save the row in emails.entry_proposed,<br/>status: analysed.<br/>Print it to the console"]
    X --> Z
```

Each check prints one line per folder with the time, and one line per mail with the reason:

```
[12-15 10:35] laserentry.one@gmail.com [Gmail]/Trash: no mail arrived since the last check (newest saved mail: 12-14 18:10)
[12-15 10:53] laserentry.one@gmail.com [Gmail]/Trash: 2 mail(s) arrived since the last check, 1 saved
    12-15 10:51  saved: sales.person@example.com | Fwd: Enquiry of cable
    12-15 10:52  not saved, the sender is not on the `senders` list: news@example.com | Weekly offers
```

The times are on the India clock. A mail's time is when it reached the mailbox.

## How it works

- **Nothing in the mailbox is changed.** Mails are not marked as read, moved or deleted.
- **One row per mail.** A reply is a new row with the same `thread_id` (Gmail's own thread id, in the same form the Gmail API uses). `in_reply_to` is empty for a new conversation.
- **Only listed senders are saved.** Our own replies are not.
- **Status:** `pending` (saved, waiting) → `analysed` (its row is worked out, or it is no enquiry). To work a mail out again: `UPDATE emails SET status = 'pending' WHERE id = …`. A mail the engine failed on 3 times (for example a file that crashes the reader) becomes `failed` and the log names it, so it cannot hold up the mails behind it; to try it again: `UPDATE emails SET status = 'pending', attempts = 0 WHERE id = …`.
- **The register row is made by rules, without an LLM:**
  - *Customer, date, subject:* from Gmail's "Forwarded message" lines (From, Date, Subject) of the first forwarded message that is not from our own people. Our own people are the mail domains of the senders listed by full address. A mail a customer sent directly is its own enquiry. A mail with neither is category `other` and gets no row.
  - *Party:* the party people entered most often for that customer address in the register itself. For a new address the program makes a short list of dropdown names that share a word with the customer's mail domain, display name or signature. The row then has the problem `party not in the list: <address>; closest: A, B, C` and waits for a person (or for the LLM, see below).
  - *Type:* `Laser Tender` for a GeM bid number; `Tender` when the mail has a tender word (tender, NIT, bid, BOQ, EMD, or a number like EMSL00379); else `Purchase`.
  - *Contact person and number:* the name and the first Indian mobile number under the first "Regards" of the customer's message; without a signature, the sender's display name and the first mobile number in the message.
  - *Tender dockets:* a "Create the docket | number | buyer" mail from `gem_sender` gets its row without an item list.
  - *Reminders:* a later mail in a thread that already has a row still gets one, with the problem `same thread as mail N`.
- **Item list by rules:** from a table that has a quantity column and a description column, first in an Excel attachment, else in the mail's HTML body. Free text and PDF tables are not read by rules.
- **The LLM fills only what the rules left empty** (`[analysis]` on): the item list, the party of a new address (picked from the short list, never from the whole dropdown), the contact person and number. For a mail without a forwarded message it is also asked who the customer is; if it finds one, the rules carry on from there. A field the rules filled is never asked for and never overwritten. `analysis->'by'` says for each field who filled it: `rules`, `llm` or `nobody`.
- **It reads in steps and stops when it has the fields:**
  1. First the mail body alone, for every missing field. Attachments are not sent.
  2. Only if the item list is still missing: the attachment text in parts of about 20,000 characters (6 to 7 pages), the parts that look most like an item list first, asking for the item list alone. Reading stops as soon as the list is found and is complete; the rest of the files is never sent. It also stops at `max_chars_per_mail` (120,000 characters) or at the money limit.
  - The text of PDF and Excel files is taken out on this machine. A scanned PDF, Word and zip files are not read. What was not read, or only in part, is listed in `files_not_read`.
  - Without the LLM, or when a call fails, the row gets the problem `item list not read: …` and waits for a person.
- **Cost:** only LLM calls cost money. The token numbers of all calls for one mail are added up in `emails.usage` (with `calls`), and the run prints the cost. With `daily_budget_usd` no call is made once the last 24 hours reached that amount. Set a spend limit in the Claude Console as well.
- **Adding a sender later** (a new line in `senders`) only picks up mails that arrive after it. To also get older ones: set `since` to the date wanted, then `DELETE FROM folder_state WHERE mailbox = '…'`.
- **`include_inbox = false`** on a mailbox reads only its Trash.
- **Real time by default:** without `since`, the first start only notes where each folder ends; mails that were already there are never read, only the ones that arrive afterwards. **`since`** on a mailbox makes the first read start at that date instead.
- **Reference No** of a proposed row: first 3 letters or digits of the party, the enquiry date as DDMMYYYY, the customer's mail time on a 12-hour clock (`VIK111220261024`). A portal tender uses its bid number.
